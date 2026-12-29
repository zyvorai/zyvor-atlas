// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! The part of a lifecycle pass that destroys what a versioned bucket keeps: noncurrent
//! versions, and delete markers.
//!
//! What is destroyed is one of a version's names in the key's store directory, by the same
//! compare-and-delete as expiry. Each version's attributes are read before the current object
//! is looked up. A version that becomes current again afterwards is linked to its key, which
//! moves its change time, so the cluster refuses the removal; one that was current already is
//! seen to be, and left.

use std::sync::atomic::Ordering;

use atlas_native::{engine::Attr, ConditionalUnlink, NodeType};

use super::{errno, unix_now, Pass, Report, HOLD_XATTR};
use crate::{
    object_lock::RETAIN_XATTR,
    store::{parse_key, Bucket, ObjectMeta, StoreError, META_XATTR},
    versioning::{
        parse_label, store_name, Stored, Versioning, KEY_XATTR, NULL_VERSION, VERSIONS_DIR,
        VERSION_XATTR,
    },
};

/// A stored version or delete marker, with every name it has in the store.
struct Kept {
    id: String,
    seq: u64,
    marker: bool,
    names: Vec<Stored>,
    /// Its names disagree about what it is: it is left alone.
    mixed: bool,
}

/// One key's versions as judged.
struct History {
    /// The inode of the current object.
    current: Option<u64>,
    /// When the latest version was made (nanoseconds): the current object, or else `latest`.
    latest_ns: i64,
    /// The delete marker that is the latest version, when there is no current object.
    latest: Option<Kept>,
    /// Newest first.
    noncurrent: Vec<Kept>,
}

/// Whether a key's pass may go on.
enum Next {
    Continue,
    LeaveKey,
}

fn unreadable() -> StoreError {
    StoreError::Invalid("the version metadata cannot be read".into())
}

fn seconds(ns: i64) -> i64 {
    ns.div_euclid(1_000_000_000)
}

fn signed(seq: u64) -> i64 {
    i64::try_from(seq).unwrap_or(i64::MAX)
}

impl Bucket {
    /// The keys with anything in the version store, and how many of its directories could not
    /// be tied to a key.
    fn versioned_keys(&self) -> Result<(Vec<String>, u64), StoreError> {
        let Some(root) = self.find_dir(&[VERSIONS_DIR])? else {
            return Ok((Vec::new(), 0));
        };
        let (mut keys, mut bad) = (Vec::new(), 0);
        for e in self.ops.readdir(root).map_err(errno)? {
            if e.kind != NodeType::Dir {
                continue;
            }
            let key = match self.xattr(e.ino, KEY_XATTR) {
                Ok(Some(k)) => String::from_utf8(k).ok(),
                // Being created, or removed.
                Ok(None) | Err(StoreError::NoSuchKey) => continue,
                Err(err) => {
                    tracing::warn!(bucket = %self.name, directory = e.name, error = %err, "lifecycle could not read a version directory");
                    None
                }
            };
            match key {
                Some(k) if store_name(&k) == e.name && parse_key(&k).is_ok() => keys.push(k),
                _ => bad += 1,
            }
        }
        keys.sort();
        Ok((keys, bad))
    }

    /// The key's versions, or `None` if they are in a state nothing should be removed from.
    fn history(&self, key: &str) -> Result<Option<History>, StoreError> {
        // Attributes first: see the module's documentation.
        let stored = self.stored(key)?;
        let current = self.current_file(key)?.map(|(_, a)| a);
        let (current_id, current_ns) = match &current {
            Some(a) => {
                let label = self
                    .xattr(a.ino, VERSION_XATTR)?
                    .map(|v| {
                        std::str::from_utf8(&v)
                            .ok()
                            .and_then(parse_label)
                            .map(|(seq, id)| (signed(seq), id.to_string()))
                            .ok_or_else(unreadable)
                    })
                    .transpose()?;
                let (seq, id) = label.unwrap_or_else(|| (a.mtime_ns, NULL_VERSION.into()));
                // A file the gateway did not write may carry any modification time.
                let made = if self.recorded(a)? {
                    seq
                } else {
                    seq.max(a.mtime_ns).max(a.ctime_ns)
                };
                (Some(id), made)
            }
            None => (None, 0),
        };
        let mut kept: Vec<Kept> = Vec::new();
        for s in stored {
            self.check_stored(&s)?;
            // Another name of the current object, or one that listing hides behind it.
            if current_id.as_deref() == Some(s.id.as_str())
                || current.as_ref().is_some_and(|a| a.ino == s.attr.ino)
            {
                continue;
            }
            match kept.iter_mut().find(|k| k.id == s.id) {
                Some(k) => {
                    k.mixed |= k.marker != s.marker || k.names[0].attr.ino != s.attr.ino;
                    k.names.push(s);
                }
                None => kept.push(Kept {
                    id: s.id.clone(),
                    seq: s.seq,
                    marker: s.marker,
                    names: vec![s],
                    mixed: false,
                }),
            }
        }
        let mut latest = None;
        let mut latest_ns = current_ns;
        if current.is_none() && !kept.is_empty() {
            // No object, yet the newest version is not a marker: a delete or a restore is half
            // way, or the file was removed through a mount.
            if !kept[0].marker || kept[0].mixed {
                return Ok(None);
            }
            let marker = kept.remove(0);
            latest_ns = signed(marker.seq).max(marker.names[0].attr.ctime_ns);
            latest = Some(marker);
        }
        Ok(Some(History {
            current: current.map(|a| a.ino),
            latest_ns,
            latest,
            noncurrent: kept,
        }))
    }

    /// Refuses a stored name whose file is not what the name says.
    fn check_stored(&self, s: &Stored) -> Result<(), StoreError> {
        let flag = s.name.split('.').nth(2);
        if !flag.is_none_or(|f| f == "m" || f.starts_with('d')) {
            return Err(unreadable());
        }
        if s.marker {
            return (s.attr.size == 0).then_some(()).ok_or_else(unreadable);
        }
        let label = self.xattr(s.attr.ino, VERSION_XATTR)?;
        label
            .as_deref()
            .and_then(|v| std::str::from_utf8(v).ok())
            .and_then(parse_label)
            .filter(|(_, id)| *id == s.id)
            .map(drop)
            .ok_or_else(unreadable)
    }

    /// Whether the file is under legal hold or retention-locked. A hold placed after this read
    /// moves the change time, and the cluster judges retention again as it removes.
    fn kept_by_lock(&self, ino: u64) -> Result<bool, StoreError> {
        if self.xattr(ino, HOLD_XATTR)?.is_some_and(|v| v != b"OFF") {
            return Ok(true);
        }
        let Some(until) = self.xattr(ino, RETAIN_XATTR)? else {
            return Ok(false);
        };
        let until: u64 = std::str::from_utf8(&until)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .ok_or_else(unreadable)?;
        Ok(until > u64::try_from(unix_now()).unwrap_or(0))
    }
}

impl Pass<'_> {
    pub(super) fn versions(&self, report: &mut Report) -> Result<(), StoreError> {
        let acts = self.rules.rules.iter().any(|r| {
            r.enabled
                && (r.noncurrent_days.is_some()
                    || r.expired_marker
                    || r.expire_days.is_some()
                    || r.expire_date.is_some())
        });
        if !acts || self.bucket.versioning()? == Versioning::Never {
            return Ok(());
        }
        let (keys, bad) = self.bucket.versioned_keys()?;
        report.failed += bad;
        for key in keys {
            if self.stop.load(Ordering::Relaxed) {
                break;
            }
            if !self
                .rules
                .rules
                .iter()
                .any(|r| r.enabled && r.prefix.as_deref().is_none_or(|p| key.starts_with(p)))
            {
                continue;
            }
            match self.key_versions(&key, report) {
                Ok(()) => {}
                Err(StoreError::NoSuchKey) => report.changed += 1,
                Err(e @ (StoreError::ConditionalUnsupported | StoreError::ReadOnly)) => {
                    return Err(e)
                }
                Err(e) => {
                    tracing::warn!(bucket = %self.bucket.name, key, error = %e, "lifecycle could not expire a version");
                    report.failed += 1;
                }
            }
        }
        Ok(())
    }

    fn key_versions(&self, key: &str, report: &mut Report) -> Result<(), StoreError> {
        // Directory markers are not versioned.
        if key.ends_with('/') {
            return Ok(());
        }
        let b = self.bucket;
        let Some(history) = b.history(key)? else {
            return Ok(());
        };
        if let Some(marker) = history.latest.as_ref() {
            if history.noncurrent.is_empty() {
                let born = seconds(history.latest_ns);
                let Some(rule) = self.rules.removing_marker(key, born, self.now) else {
                    return Ok(());
                };
                if !self.current()? {
                    return Ok(());
                }
                if self.dry_run {
                    tracing::info!(bucket = %b.name, key, rule = %rule.id, "lifecycle dry run: would remove an expired delete marker");
                    report.expired_delete_markers += 1;
                } else if self.destroy_version(key, &history, marker, report)?.0 {
                    tracing::info!(bucket = %b.name, key, rule = %rule.id, "lifecycle removed an expired delete marker");
                    report.expired_delete_markers += 1;
                    b.prune_store(key);
                }
                return Ok(());
            }
        }
        // Each version with when it became noncurrent (no earlier than its successor was made,
        // or than its file last changed) and how many noncurrent versions are newer.
        let mut successor_ns = history.latest_ns;
        let mut newer = 0u32;
        let mut due = Vec::new();
        for v in &history.noncurrent {
            let since = v
                .names
                .iter()
                .fold(successor_ns, |t, n| t.max(n.attr.ctime_ns));
            successor_ns = signed(v.seq);
            let count = newer;
            newer = newer.saturating_add(u32::from(!v.marker));
            if v.mixed {
                continue;
            }
            let attr = &v.names[0].attr;
            let object = if v.marker {
                None
            } else {
                // A record that cannot be read would misjudge the size.
                if b.xattr(attr.ino, META_XATTR)?
                    .is_some_and(|m| serde_json::from_slice::<ObjectMeta>(&m).is_err())
                {
                    return Err(unreadable());
                }
                Some((b.object(attr)?.content_len(), b.tags_of(attr.ino)?))
            };
            let judged = object.as_ref().map(|(size, tags)| (*size, tags));
            if let Some(rule) =
                self.rules
                    .expiring_noncurrent(key, judged, seconds(since), count, self.now)
            {
                due.push((v, rule));
            }
        }
        let mut removed = false;
        // Oldest first: a pass cut short keeps the newer ones.
        for (v, rule) in due.into_iter().rev() {
            if !self.current()? {
                break;
            }
            let bytes = v.names[0].attr.size;
            let (done, next) = if self.dry_run {
                let locked = b.kept_by_lock(v.names[0].attr.ino)?;
                report.locked += u64::from(locked);
                (!locked, Next::Continue)
            } else {
                self.destroy_version(key, &history, v, report)?
            };
            if done {
                removed = true;
                report.noncurrent_expired += 1;
                report.noncurrent_bytes += bytes;
                tracing::info!(bucket = %b.name, key, version = v.id, rule = %rule.id, bytes, dry_run = self.dry_run, "lifecycle expired a noncurrent version");
            }
            if matches!(next, Next::LeaveKey) {
                break;
            }
        }
        if removed && !self.dry_run {
            b.prune_store(key);
        }
        Ok(())
    }

    /// Removes every store name of `v`, unless it is locked or the key has changed since it was
    /// judged. Returns whether all of them went.
    fn destroy_version(
        &self,
        key: &str,
        history: &History,
        v: &Kept,
        report: &mut Report,
    ) -> Result<(bool, Next), StoreError> {
        let b = self.bucket;
        let dir = b
            .find_dir(&[VERSIONS_DIR, &store_name(key)])?
            .ok_or(StoreError::NoSuchKey)?;
        for (n, name) in v.names.iter().enumerate() {
            // Removing one name moves the file's change time, so the next is read again, and
            // judged again before the current object is.
            let attr: Attr = if n == 0 {
                name.attr.clone()
            } else {
                b.ops.getattr(name.attr.ino).map_err(errno)?
            };
            if b.current_file(key)?.map(|(_, a)| a.ino) != history.current {
                report.changed += 1;
                return Ok((false, Next::LeaveKey));
            }
            if b.kept_by_lock(attr.ino)? {
                report.locked += 1;
                return Ok((false, Next::Continue));
            }
            let unlink = ConditionalUnlink {
                fs: String::new(),
                parent: dir,
                name: name.name.clone(),
                ino: attr.ino,
                size: attr.size,
                mtime_ns: attr.mtime_ns,
                ctime_ns: attr.ctime_ns,
                retain_xattr: Some(RETAIN_XATTR.into()),
                now_ns: 0,
            };
            match b.ops.unlink_if(&unlink) {
                Ok(()) => {}
                Err(libc::ECANCELED | libc::ENOENT) => {
                    report.changed += 1;
                    return Ok((false, Next::Continue));
                }
                Err(libc::EAGAIN) => {
                    report.locked += 1;
                    return Ok((false, Next::Continue));
                }
                // Never fall back to a plain delete.
                Err(libc::ENOSYS | libc::EOPNOTSUPP) => {
                    return Err(StoreError::ConditionalUnsupported)
                }
                Err(e) => return Err(errno(e)),
            }
        }
        Ok((true, Next::Continue))
    }
}
