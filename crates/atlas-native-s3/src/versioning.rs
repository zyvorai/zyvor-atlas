// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Bucket versioning (`docs/NATIVE_S3.md`, "Versioning").
//!
//! The current version of an object is the file at its key, so mounts and NFS see it as they
//! always did. Noncurrent versions and delete markers are files in
//! `.atlas_s3_versions/<SHA-256 of the key>/`, named `<seq>.<version id>[.<flag>]`, where `seq`
//! orders the versions of a key and `flag` is `m` for a delete marker.
//!
//! - A write hard-links the current file into that directory, then renames its temporary file
//!   over the key only if the key still names the linked file.
//! - A delete moves the current file there with the same compare-and-swap, then adds a marker.
//! - A version is destroyed by renaming an empty tombstone over it, which the cluster refuses if
//!   the file is retention-locked or its legal hold changed since it was read.

use std::{
    collections::BTreeMap,
    time::{SystemTime, UNIX_EPOCH},
};

use atlas_native::{
    engine::Attr, ConditionalRename, ConditionalUnlink, NodeType, RenameExpect, ROOT_INO,
};
use atlas_native_fuse::ops::{Errno, Renamed};
use s3s::crypto::{Checksum, Sha256};

use crate::{
    object_lock::{HOLD_XATTR, RETAIN_XATTR},
    store::{
        directory, hex, io, parse_key, Bucket, Condition, DeleteCondition, KeyPath, Listed, Object,
        StoreError, META_XATTR, PUBLISH_ATTEMPTS, TEMP_PREFIX,
    },
};

/// On the root: `Enabled` or `Suspended`; unset on a bucket that was never versioned.
const VERSIONING_XATTR: &str = "user.atlas.s3.versioning";
/// On an object written or kept by a versioned bucket: `<seq>.<version id>`.
pub(crate) const VERSION_XATTR: &str = "user.atlas.s3.version";
/// On a key's directory in the version store: the key.
pub(crate) const KEY_XATTR: &str = "user.atlas.s3.versions.key";
/// On the file that replaces a version as it is destroyed.
const TOMBSTONE_XATTR: &str = "user.atlas.s3.tombstone";
pub(crate) const VERSIONS_DIR: &str = ".atlas_s3_versions";
/// The id of a version written while the bucket was not versioned, or suspended.
pub const NULL_VERSION: &str = "null";
/// Attempts of one write, delete or version removal whose key keeps changing.
const ATTEMPTS: usize = 4 * PUBLISH_ATTEMPTS;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Versioning {
    /// Never enabled: there is no version store to maintain.
    Never,
    Enabled,
    Suspended,
}

/// A version in a key's store directory.
#[derive(Debug, Clone)]
pub(crate) struct Stored {
    pub(crate) name: String,
    pub(crate) seq: u64,
    pub(crate) id: String,
    pub(crate) marker: bool,
    pub(crate) attr: Attr,
}

/// A version, or delete marker, of a key.
#[derive(Debug, Clone)]
pub struct Version {
    pub id: String,
    pub seq: u64,
    pub marker: bool,
    pub latest: bool,
    pub mtime_ns: i64,
    ino: u64,
}

/// What a delete did.
#[derive(Debug, Clone, Default)]
pub struct Deleted {
    /// The marker created, or the version removed.
    pub version_id: Option<String>,
    /// A delete marker was created, or removed.
    pub delete_marker: bool,
    /// Removing a version by id: whether there was one. `None` for any other delete.
    pub found: Option<bool>,
}

/// One entry of a ListObjectVersions page.
#[derive(Debug)]
// A page is mostly the large variant: boxing it would only add allocations.
#[allow(clippy::large_enum_variant)]
pub enum ListedVersion {
    Version {
        key: String,
        version: Version,
        /// `None` for a delete marker.
        object: Option<Object>,
    },
    Prefix(String),
}

#[derive(Debug, Default)]
pub struct VersionPage {
    pub entries: Vec<ListedVersion>,
    pub truncated: bool,
}

fn now_ns() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

/// A new version id ordered after `after`, and its place in the order.
fn new_version(after: u64) -> (u64, String) {
    let seq = now_ns().max(after.saturating_add(1));
    let random = uuid::Uuid::new_v4().simple().to_string();
    (seq, format!("{seq:016x}{}", &random[..16]))
}

pub(crate) fn parse_label(s: &str) -> Option<(u64, &str)> {
    let (seq, id) = s.split_once('.')?;
    Some((u64::from_str_radix(seq, 16).ok()?, id))
}

/// `<seq>.<id>[.<flag>]`, as `(seq, id, is a delete marker)`.
fn parse_name(name: &str) -> Option<(u64, &str, bool)> {
    let mut parts = name.split('.');
    let seq = u64::from_str_radix(parts.next()?, 16).ok()?;
    let id = parts.next()?;
    Some((seq, id, parts.next() == Some("m")))
}

pub(crate) fn store_name(key: &str) -> String {
    hex(&Sha256::checksum(key.as_bytes()))
}

/// The errno of a conditional rename the cluster did not apply.
fn unavailable(e: Errno) -> StoreError {
    match e {
        libc::ENOSYS => StoreError::ConditionalUnsupported,
        libc::EOPNOTSUPP => StoreError::ConditionalUnavailable,
        e => io(e),
    }
}

fn busy() -> StoreError {
    StoreError::ConditionalConflict("the object kept changing".into())
}

impl Bucket {
    pub fn versioning(&self) -> Result<Versioning, StoreError> {
        let state = match self.ops.getxattr(ROOT_INO, VERSIONING_XATTR) {
            Ok(v) if v == b"Enabled" => Versioning::Enabled,
            Ok(v) if v == b"Suspended" => Versioning::Suspended,
            Ok(_) => return Err(StoreError::Io(libc::EINVAL)),
            Err(libc::ENODATA) => Versioning::Never,
            Err(e) => return Err(io(e)),
        };
        // Object Lock needs versioning. A suspension that raced its configuration does not
        // take effect.
        if state == Versioning::Suspended && self.object_lock()?.is_some() {
            return Ok(Versioning::Enabled);
        }
        Ok(state)
    }

    pub fn set_versioning(&self, enabled: bool) -> Result<(), StoreError> {
        self.writable()?;
        if !enabled && self.object_lock()?.is_some() {
            return Err(StoreError::BucketState(
                "versioning cannot be suspended on a bucket with Object Lock".into(),
            ));
        }
        let value: &[u8] = if enabled { b"Enabled" } else { b"Suspended" };
        self.ops
            .setxattr(ROOT_INO, VERSIONING_XATTR, value, false, false)
            .map_err(io)
    }

    /// The `(seq, version id)` recorded on file `ino`.
    fn label(&self, ino: u64) -> Result<Option<(u64, String)>, StoreError> {
        match self.ops.getxattr(ino, VERSION_XATTR) {
            Ok(v) => Ok(std::str::from_utf8(&v)
                .ok()
                .and_then(parse_label)
                .map(|(seq, id)| (seq, id.to_string()))),
            Err(libc::ENODATA) => Ok(None),
            Err(libc::ENOENT) => Err(StoreError::NoSuchKey),
            Err(e) => Err(io(e)),
        }
    }

    /// The version id of the object in file or marker directory `ino`.
    pub fn version_id_of(&self, ino: u64) -> Result<String, StoreError> {
        Ok(self
            .label(ino)?
            .map_or_else(|| NULL_VERSION.into(), |l| l.1))
    }

    /// The `(seq, id)` of current file `a`, recording it on a file that has none (written before
    /// versioning, or through a mount) so that it keeps it once it is noncurrent.
    fn ensure_label(&self, a: &Attr) -> Result<(u64, String), StoreError> {
        if let Some(l) = self.label(a.ino)? {
            return Ok(l);
        }
        // A mount can write a file with an old date (`cp -p`), which would rank it as the oldest
        // version. `a` was read before the label changes the change time.
        let at = if self.recorded(a)? {
            a.mtime_ns
        } else {
            a.mtime_ns.max(a.ctime_ns)
        };
        let seq = at.max(0) as u64;
        let value = format!("{seq:016x}.{NULL_VERSION}");
        match self
            .ops
            .setxattr(a.ino, VERSION_XATTR, value.as_bytes(), true, false)
        {
            Ok(()) => Ok((seq, NULL_VERSION.into())),
            Err(libc::EEXIST) => self.label(a.ino)?.ok_or(StoreError::Io(libc::EINVAL)),
            Err(libc::ENOENT) => Err(StoreError::NoSuchKey),
            Err(e) => Err(io(e)),
        }
    }

    /// The key's directory in the version store, if there is one.
    pub(crate) fn find_store(&self, key: &str) -> Result<Option<u64>, StoreError> {
        self.find_dir(&[VERSIONS_DIR, &store_name(key)])
    }

    /// The key's directory in the version store, created if needed.
    fn open_store(&self, key: &str) -> Result<u64, StoreError> {
        let mut ino = ROOT_INO;
        for d in [VERSIONS_DIR, &store_name(key)] {
            ino = match self.lookup(ino, d)? {
                Some(a) => a.ino,
                None => {
                    match self
                        .ops
                        .mknode(ino, d, NodeType::Dir, None, 0o700, self.uid, self.gid)
                    {
                        Ok(a) => a.ino,
                        Err(libc::EEXIST) => {
                            self.lookup(ino, d)?
                                .ok_or(StoreError::Io(libc::ENOENT))?
                                .ino
                        }
                        Err(e) => return Err(io(e)),
                    }
                }
            };
        }
        match self
            .ops
            .setxattr(ino, KEY_XATTR, key.as_bytes(), true, false)
        {
            Ok(()) | Err(libc::EEXIST) => Ok(ino),
            // Removed as empty since it was looked up; the caller tries again.
            Err(libc::ENOENT) => {
                self.forget_store(key);
                Err(StoreError::NoSuchKey)
            }
            Err(e) => Err(io(e)),
        }
    }

    fn forget_store(&self, key: &str) {
        if let Ok(Some(root)) = self.find_dir(&[VERSIONS_DIR]) {
            self.ops.forget_entry(root, &store_name(key));
        }
    }

    /// Removes the key's store directory if it is empty.
    pub(crate) fn prune_store(&self, key: &str) {
        if let Ok(Some(root)) = self.find_dir(&[VERSIONS_DIR]) {
            // Refused while it holds anything.
            let _ = self.ops.rmdir(root, &store_name(key));
        }
    }

    /// The versions in the key's store directory, newest first.
    pub(crate) fn stored(&self, key: &str) -> Result<Vec<Stored>, StoreError> {
        let Some(dir) = self.find_store(key)? else {
            return Ok(Vec::new());
        };
        let entries = match self.ops.readdir(dir) {
            Ok(e) => e,
            Err(libc::ENOENT) => return Ok(Vec::new()),
            Err(e) => return Err(io(e)),
        };
        let mut out = Vec::new();
        for e in entries {
            let Some((seq, id, marker)) = parse_name(&e.name) else {
                continue;
            };
            let attr = match self.ops.getattr(e.ino) {
                Ok(a) => a,
                Err(libc::ENOENT) => continue,
                Err(e) => return Err(io(e)),
            };
            if attr.size == 0 && self.xattr(attr.ino, TOMBSTONE_XATTR)?.is_some() {
                continue;
            }
            out.push(Stored {
                seq,
                id: id.to_string(),
                marker,
                attr,
                name: e.name,
            });
        }
        out.sort_by(|a, b| (b.seq, &b.name).cmp(&(a.seq, &a.name)));
        Ok(out)
    }

    pub(crate) fn xattr(&self, ino: u64, name: &str) -> Result<Option<Vec<u8>>, StoreError> {
        match self.ops.getxattr(ino, name) {
            Ok(v) => Ok(Some(v)),
            Err(libc::ENODATA) => Ok(None),
            Err(libc::ENOENT) => Err(StoreError::NoSuchKey),
            Err(e) => Err(io(e)),
        }
    }

    /// The directory and name of the file at `key` (not for directory markers), if its
    /// directory exists.
    fn place<'k>(&self, key: &'k str) -> Result<Option<(u64, &'k str)>, StoreError> {
        let KeyPath {
            dirs,
            name: Some(name),
        } = parse_key(key)?
        else {
            return Ok(None);
        };
        Ok(self.find_dir(&dirs)?.map(|d| (d, name)))
    }

    /// The file at `key`, asked from the cluster.
    pub(crate) fn current_file(&self, key: &str) -> Result<Option<(u64, Attr)>, StoreError> {
        let Some((dir, name)) = self.place(key)? else {
            return Ok(None);
        };
        self.ops.forget_entry(dir, name);
        Ok(self
            .lookup(dir, name)?
            .filter(|a| a.kind == NodeType::File)
            .map(|a| (dir, a)))
    }

    /// Every version and delete marker of `key`, newest first. The current object, when there
    /// is one, is the latest.
    pub fn versions(&self, key: &str) -> Result<Vec<Version>, StoreError> {
        let mut out: Vec<Version> = Vec::new();
        match self.head(key) {
            Ok(o) => {
                let (seq, id) = self
                    .label(o.ino)?
                    .unwrap_or_else(|| (o.mtime_ns.max(0) as u64, NULL_VERSION.into()));
                out.push(Version {
                    id,
                    seq,
                    marker: false,
                    latest: true,
                    mtime_ns: o.mtime_ns,
                    ino: o.ino,
                });
            }
            Err(StoreError::NoSuchKey) => {}
            Err(e) => return Err(e),
        }
        // Directory markers are not versioned.
        if key.ends_with('/') {
            return Ok(out);
        }
        let current = out.len();
        for s in self.stored(key)? {
            // A second name of a version: left by a write that did not publish, or by a
            // version that became current again.
            if out.iter().any(|v| v.id == s.id || v.ino == s.attr.ino) {
                continue;
            }
            out.push(Version {
                id: s.id,
                seq: s.seq,
                marker: s.marker,
                latest: false,
                mtime_ns: s.attr.mtime_ns,
                ino: s.attr.ino,
            });
        }
        if current == 0 {
            if let Some(v) = out.first_mut() {
                v.latest = true;
            }
        }
        Ok(out)
    }

    /// The object that is version `id` of `key`.
    pub fn version(&self, key: &str, id: &str) -> Result<Object, StoreError> {
        match self.head(key) {
            Ok(mut o) => {
                if self.version_id_of(o.ino)? == id {
                    o.version_id = Some(id.to_string());
                    return Ok(o);
                }
            }
            Err(StoreError::NoSuchKey) => {}
            Err(e) => return Err(e),
        }
        let v = self
            .versions(key)
            .map_err(|e| match e {
                StoreError::InvalidKey(_) => StoreError::NoSuchVersion,
                e => e,
            })?
            .into_iter()
            .find(|v| v.id == id)
            .ok_or(StoreError::NoSuchVersion)?;
        if v.marker {
            return Err(StoreError::DeleteMarker(v.id));
        }
        let a = self.ops.getattr(v.ino).map_err(|e| match e {
            libc::ENOENT => StoreError::NoSuchVersion,
            e => io(e),
        })?;
        let mut o = self.object(&a)?;
        o.version_id = Some(v.id);
        Ok(o)
    }

    /// The version id of the delete marker that hides `key`, if one does.
    pub fn delete_marker(&self, key: &str) -> Result<Option<String>, StoreError> {
        if self.versioning()? == Versioning::Never || parse_key(key).is_err() {
            return Ok(None);
        }
        Ok(self
            .versions(key)?
            .into_iter()
            .next()
            .filter(|v| v.marker)
            .map(|v| v.id))
    }

    /// Gives the current file `a` a name in the key's store directory.
    fn preserve(&self, key: &str, a: &Attr, label: &(u64, String)) -> Result<(), StoreError> {
        let store = self.open_store(key)?;
        let name = format!("{:016x}.{}", label.0, label.1);
        match self.ops.link(a.ino, store, &name) {
            Ok(_) => Ok(()),
            Err(libc::EEXIST) => {
                self.ops.forget_entry(store, &name);
                match self.lookup(store, &name)? {
                    Some(there) if there.ino == a.ino => Ok(()),
                    _ => Err(StoreError::NoSuchKey),
                }
            }
            Err(libc::ENOENT) => {
                self.forget_store(key);
                Err(StoreError::NoSuchKey)
            }
            Err(e) => Err(io(e)),
        }
    }

    /// A suspended bucket replaces the null version, so a locked one refuses the write or
    /// delete before anything changes.
    fn refuse_if_null_locked(&self, key: &str) -> Result<(), StoreError> {
        for s in self.stored(key)? {
            if s.id == NULL_VERSION && !s.marker {
                self.refuse_if_locked(s.attr.ino)?;
            }
        }
        Ok(())
    }

    /// Renames the temporary file `tmp` (inode `ino`) over `name` in a versioned bucket, keeping
    /// the version it replaces, and returns the new version's id.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_versioned(
        &self,
        state: Versioning,
        key: &str,
        parent: u64,
        tmp: &str,
        ino: u64,
        name: &str,
        condition: &Condition,
    ) -> Result<String, StoreError> {
        if state == Versioning::Suspended {
            self.refuse_if_null_locked(key)?;
        }
        for _ in 0..ATTEMPTS {
            self.ops.forget_entry(parent, name);
            // What the key must still hold, whether it may be destroyed by replacing it, and
            // the version the new one comes after.
            let (expect, destroys, after) = match self.lookup(parent, name)? {
                None => {
                    condition.judge(None)?;
                    let after = self.stored(key)?.first().map_or(0, |s| s.seq);
                    (RenameExpect::Absent, false, after)
                }
                Some(t) => {
                    if t.kind == NodeType::Dir {
                        return Err(directory(name));
                    }
                    let kept = (|| {
                        let value = self.xattr(t.ino, META_XATTR)?;
                        if *condition != Condition::Always {
                            let meta = value
                                .as_deref()
                                .and_then(|v| serde_json::from_slice(v).ok());
                            condition.judge(Some(&crate::store::object_from(&t, meta).etag))?;
                        }
                        let label = self.ensure_label(&t)?;
                        // A suspended write replaces the null version and keeps every other.
                        let destroys = state == Versioning::Suspended && label.1 == NULL_VERSION;
                        if destroys {
                            self.refuse_if_locked(t.ino)?;
                        } else {
                            self.preserve(key, &t, &label)?;
                        }
                        Ok((value, label.0, destroys))
                    })();
                    let (value, seq, destroys) = match kept {
                        Ok(k) => k,
                        // Removed or replaced since it was looked up.
                        Err(StoreError::NoSuchKey) => continue,
                        Err(e) => return Err(e),
                    };
                    let expect = RenameExpect::Unchanged {
                        ino: t.ino,
                        size: t.size,
                        mtime_ns: t.mtime_ns,
                        xattr: META_XATTR.into(),
                        value,
                    };
                    (expect, destroys, seq)
                }
            };
            let (seq, mut id) = new_version(after);
            if state == Versioning::Suspended {
                id = NULL_VERSION.into();
            }
            self.ops
                .setxattr(
                    ino,
                    VERSION_XATTR,
                    format!("{seq:016x}.{id}").as_bytes(),
                    false,
                    false,
                )
                .map_err(io)?;
            let rename = ConditionalRename {
                fs: String::new(),
                parent,
                name: tmp.into(),
                ino,
                new_parent: parent,
                new_name: name.into(),
                expect: Some(expect),
                // A version that has been kept stays locked where it is.
                retain_xattr: destroys.then(|| RETAIN_XATTR.into()),
                now_ns: 0,
            };
            match self.ops.rename_if(&rename) {
                Ok(Renamed::Done) => {}
                Ok(Renamed::SourceGone) => {
                    if !self.ops.is_gone(parent, tmp).map_err(io)? {
                        continue;
                    }
                }
                Err(libc::ECANCELED) => continue,
                Err(libc::EAGAIN) => {
                    return Err(StoreError::Locked("the object is retention-locked".into()))
                }
                Err(libc::EISDIR | libc::ENOTEMPTY | libc::EEXIST) => return Err(directory(name)),
                Err(e) => return Err(unavailable(e)),
            }
            if state == Versioning::Suspended {
                // Published: a null version locked meanwhile stays, and the write stands.
                match self.destroy_stored(key, NULL_VERSION) {
                    Ok(_) | Err(StoreError::Locked(_)) => {}
                    Err(e) => return Err(e),
                }
            }
            return Ok(id);
        }
        Err(busy())
    }

    /// Moves the file at `key`, if it is still `a`, into the key's store directory.
    fn set_aside(
        &self,
        key: &str,
        parent: u64,
        name: &str,
        a: &Attr,
        label: &(u64, String),
    ) -> Result<bool, StoreError> {
        let store = self.open_store(key)?;
        let random = uuid::Uuid::new_v4().simple().to_string();
        let rename = ConditionalRename {
            fs: String::new(),
            parent,
            name: name.into(),
            ino: a.ino,
            new_parent: store,
            // A name of its own: renaming onto another link of the same file does nothing.
            new_name: format!("{:016x}.{}.d{}", label.0, label.1, &random[..8]),
            expect: None,
            retain_xattr: None,
            now_ns: 0,
        };
        match self.ops.rename_if(&rename) {
            Ok(Renamed::Done | Renamed::SourceGone) => Ok(true),
            Err(libc::ENOENT) => {
                self.forget_store(key);
                Ok(false)
            }
            Err(e) => Err(unavailable(e)),
        }
    }

    /// Removes `name` (inode `ino`) from directory `dir` unless the file is retention-locked or
    /// on legal hold, judged in the same step as the removal.
    fn destroy(&self, dir: u64, name: &str, ino: u64) -> Result<(), StoreError> {
        for _ in 0..ATTEMPTS {
            self.ops.forget_entry(dir, name);
            let Some(a) = self.lookup(dir, name)?.filter(|a| a.ino == ino) else {
                return Ok(());
            };
            let hold = match self.refuse_if_locked(a.ino) {
                Ok(hold) => hold,
                Err(StoreError::NoSuchKey) => continue,
                Err(e) => return Err(e),
            };
            let tomb = format!("{TEMP_PREFIX}{}", uuid::Uuid::new_v4().simple());
            let t = self
                .ops
                .mknode(dir, &tomb, NodeType::File, None, 0o600, self.uid, self.gid)
                .map_err(io)?;
            let renamed = self
                .ops
                .setxattr(t.ino, TOMBSTONE_XATTR, b"1", false, false)
                .and_then(|()| {
                    self.ops.rename_if(&ConditionalRename {
                        fs: String::new(),
                        parent: dir,
                        name: tomb.clone(),
                        ino: t.ino,
                        new_parent: dir,
                        new_name: name.into(),
                        expect: Some(RenameExpect::Unchanged {
                            ino: a.ino,
                            size: a.size,
                            mtime_ns: a.mtime_ns,
                            xattr: HOLD_XATTR.into(),
                            value: hold,
                        }),
                        retain_xattr: Some(RETAIN_XATTR.into()),
                        now_ns: 0,
                    })
                });
            match renamed {
                Ok(_) => {
                    return match self.ops.unlink(dir, name) {
                        Ok(()) | Err(libc::ENOENT) => Ok(()),
                        Err(e) => Err(io(e)),
                    }
                }
                Err(e) => {
                    let _ = self.ops.unlink(dir, &tomb);
                    match e {
                        libc::ECANCELED => continue,
                        libc::EAGAIN => {
                            return Err(StoreError::Locked(
                                "the object version is retention-locked".into(),
                            ))
                        }
                        e => return Err(unavailable(e)),
                    }
                }
            }
        }
        Err(busy())
    }

    /// Destroys every stored name of version `id`. Returns whether it was a delete marker, or
    /// `None` if there was none.
    fn destroy_stored(&self, key: &str, id: &str) -> Result<Option<bool>, StoreError> {
        let mut marker = None;
        let Some(dir) = self.find_store(key)? else {
            return Ok(None);
        };
        for s in self.stored(key)?.into_iter().filter(|s| s.id == id) {
            // The current file's other name goes when the current name does.
            if self
                .current_file(key)?
                .is_some_and(|(_, a)| a.ino == s.attr.ino)
            {
                continue;
            }
            self.destroy(dir, &s.name, s.attr.ino)?;
            marker = Some(s.marker);
        }
        Ok(marker)
    }

    /// Removes the directories of `key` that hold nothing, as a delete does.
    fn prune_dirs(&self, key: &str) -> Result<(), StoreError> {
        let p = parse_key(key)?;
        let mut chain = vec![ROOT_INO];
        for d in &p.dirs {
            match self.lookup(*chain.last().unwrap_or(&ROOT_INO), d)? {
                Some(a) if a.kind == NodeType::Dir => chain.push(a.ino),
                _ => break,
            }
        }
        for i in (0..chain.len() - 1).rev() {
            if self.is_marker(chain[i + 1]).unwrap_or(true)
                || self.ops.rmdir(chain[i], p.dirs[i]).is_err()
            {
                break;
            }
        }
        Ok(())
    }

    /// DeleteObject: without a version id, deletes the current object (keeping it as a version
    /// in a versioned bucket); with one, removes that version for good.
    pub fn delete_object(
        &self,
        key: &str,
        version_id: Option<&str>,
    ) -> Result<Deleted, StoreError> {
        self.writable()?;
        let state = self.versioning()?;
        if state == Versioning::Never {
            if version_id.is_some_and(|v| v != NULL_VERSION) {
                return Err(StoreError::NoSuchVersion);
            }
            self.remove_object(key)?;
            return Ok(Deleted::default());
        }
        match parse_key(key) {
            // A key with no file path has no object or versions.
            Err(StoreError::InvalidKey(_)) => return Ok(Deleted::default()),
            Err(e) => return Err(e),
            Ok(p) if p.name.is_none() => {
                if version_id.is_none_or(|v| v == NULL_VERSION) {
                    self.remove_object(key)?;
                }
                return Ok(Deleted {
                    version_id: version_id.map(str::to_string),
                    delete_marker: false,
                    found: None,
                });
            }
            Ok(_) => {}
        }
        for _ in 0..ATTEMPTS {
            let r = match version_id {
                Some(id) => self.remove_version(key, id),
                None => self.mark_deleted(key, state),
            };
            match r {
                // The key or its store changed underneath.
                Err(StoreError::NoSuchKey) => continue,
                r => return r,
            }
        }
        Err(busy())
    }

    /// DeleteObject with `If-Match`: as [`Self::delete_object`] without a version id, if the
    /// current object satisfies `condition`. The object is judged, then removed by the cluster's
    /// compare-and-delete only if its file is still the one judged and unchanged, so no write
    /// can slip in between. A cluster without that command refuses; there is no fallback.
    pub fn delete_object_if(
        &self,
        key: &str,
        condition: &DeleteCondition,
    ) -> Result<Deleted, StoreError> {
        self.writable()?;
        let state = self.versioning()?;
        let path = match parse_key(key) {
            // A key with no file path has no object.
            Err(StoreError::InvalidKey(_)) => return Err(StoreError::NoSuchKey),
            r => r?,
        };
        let Some(name) = path.name else {
            return Err(StoreError::Unsupported(
                "a directory marker cannot be deleted conditionally",
            ));
        };
        for _ in 0..ATTEMPTS {
            match self.try_delete_if(key, name, state, condition) {
                Ok(Some(d)) => return Ok(d),
                // Changed since it was judged: judge what is there now.
                Ok(None) | Err(StoreError::NoSuchKey) => {
                    if self.current_file(key)?.is_none() {
                        if state != Versioning::Never && self.delete_marker(key)?.is_some() {
                            return Err(StoreError::PreconditionFailed(
                                "the latest version is a delete marker".into(),
                            ));
                        }
                        return Err(StoreError::NoSuchKey);
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Err(busy())
    }

    /// The file at `key` and its attributes, if it satisfies `condition`. The attributes are
    /// read first, so any change made after them moves the change time.
    fn judged(
        &self,
        key: &str,
        condition: &DeleteCondition,
    ) -> Result<Option<(u64, Attr)>, StoreError> {
        let Some((parent, a)) = self.current_file(key)? else {
            return Ok(None);
        };
        condition.judge(&self.object(&a)?.etag)?;
        Ok(Some((parent, a)))
    }

    /// One attempt of [`Self::delete_object_if`]. `None`: the key no longer holds what was
    /// judged, and it was not removed.
    fn try_delete_if(
        &self,
        key: &str,
        name: &str,
        state: Versioning,
        condition: &DeleteCondition,
    ) -> Result<Option<Deleted>, StoreError> {
        // In a versioned bucket the file first gets a name in the version store (unless this
        // delete destroys it), so removing it from the key loses nothing.
        let mut after = 0;
        let mut destroys = state == Versioning::Never;
        let mut kept = None;
        if state != Versioning::Never {
            let Some((_, a)) = self.judged(key, condition)? else {
                return Ok(None);
            };
            if state == Versioning::Suspended {
                self.refuse_if_null_locked(key)?;
            }
            let label = self.ensure_label(&a)?;
            after = label.0;
            destroys = state == Versioning::Suspended && label.1 == NULL_VERSION;
            if !destroys {
                self.preserve(key, &a, &label)?;
            }
            kept = Some(a.ino);
        }
        // Judged again: labelling and linking the file moved its change time.
        let Some((parent, a)) = self.judged(key, condition)? else {
            return Ok(None);
        };
        if kept.is_some_and(|ino| ino != a.ino) {
            return Ok(None);
        }
        if destroys {
            self.refuse_if_locked(a.ino)?;
        }
        let unlink = ConditionalUnlink {
            fs: String::new(),
            parent,
            name: name.into(),
            ino: a.ino,
            size: a.size,
            mtime_ns: a.mtime_ns,
            ctime_ns: a.ctime_ns,
            // A version that is kept stays locked where it is.
            retain_xattr: destroys.then(|| RETAIN_XATTR.into()),
            now_ns: 0,
        };
        match self.ops.unlink_if(&unlink) {
            Ok(()) => {}
            Err(libc::ECANCELED | libc::ENOENT) => return Ok(None),
            Err(libc::EAGAIN) => {
                return Err(StoreError::Locked("the object is retention-locked".into()))
            }
            Err(e) => return Err(unavailable(e)),
        }
        if state == Versioning::Never {
            self.prune_dirs(key)?;
            return Ok(Some(Deleted::default()));
        }
        if state == Versioning::Suspended {
            // Removed: a null version locked meanwhile stays, and the delete stands.
            match self.destroy_stored(key, NULL_VERSION) {
                Ok(_) | Err(StoreError::Locked(_)) => {}
                Err(e) => return Err(e),
            }
        }
        let mut marked = Err(busy());
        for _ in 0..ATTEMPTS {
            marked = self.add_marker(key, after, state);
            if !matches!(marked, Err(StoreError::NoSuchKey)) {
                break;
            }
        }
        let id = match marked {
            Ok(id) => id,
            Err(e) => {
                // Without its marker the object would only look lost: put it back.
                self.promote(key)?;
                return Err(match e {
                    StoreError::NoSuchKey => busy(),
                    e => e,
                });
            }
        };
        self.prune_dirs(key)?;
        Ok(Some(Deleted {
            version_id: Some(id),
            delete_marker: true,
            found: None,
        }))
    }

    fn mark_deleted(&self, key: &str, state: Versioning) -> Result<Deleted, StoreError> {
        let mut after = 0;
        if state == Versioning::Suspended {
            self.refuse_if_null_locked(key)?;
        }
        if let Some((parent, a)) = self.current_file(key)? {
            let name = parse_key(key)?.name.ok_or(StoreError::NoSuchKey)?;
            let label = self.ensure_label(&a)?;
            after = label.0;
            let destroys = state == Versioning::Suspended && label.1 == NULL_VERSION;
            if destroys {
                self.refuse_if_locked(a.ino)?;
            }
            if !self.set_aside(key, parent, name, &a, &label)? {
                return Err(StoreError::NoSuchKey);
            }
        }
        if state == Versioning::Suspended {
            self.destroy_stored(key, NULL_VERSION)?;
        }
        let id = self.add_marker(key, after, state)?;
        self.prune_dirs(key)?;
        Ok(Deleted {
            version_id: Some(id),
            delete_marker: true,
            found: None,
        })
    }

    /// Adds a delete marker ordered after `after` and every stored version, and returns its id.
    fn add_marker(&self, key: &str, after: u64, state: Versioning) -> Result<String, StoreError> {
        let store = self.open_store(key)?;
        let after = after.max(self.stored(key)?.first().map_or(0, |s| s.seq));
        let (seq, mut id) = new_version(after);
        if state == Versioning::Suspended {
            id = NULL_VERSION.into();
        }
        match self.ops.mknode(
            store,
            &format!("{seq:016x}.{id}.m"),
            NodeType::File,
            None,
            0o600,
            self.uid,
            self.gid,
        ) {
            Ok(_) => Ok(id),
            Err(libc::ENOENT) => {
                self.forget_store(key);
                Err(StoreError::NoSuchKey)
            }
            Err(e) => Err(io(e)),
        }
    }

    /// Lifecycle expiry of the current object of a bucket with versioning enabled: keeps the
    /// file `a` (named `name` in `parent`) as a noncurrent version and adds a delete marker.
    /// Nothing is destroyed, so a retention lock or legal hold stays on the version. `false`:
    /// the key no longer names that file, and nothing changed.
    pub(crate) fn mark_expired(
        &self,
        key: &str,
        parent: u64,
        name: &str,
        a: &Attr,
    ) -> Result<bool, StoreError> {
        let label = self.ensure_label(a)?;
        if !self.set_aside(key, parent, name, a, &label)? {
            return Ok(false);
        }
        if let Err(e) = self.add_marker(key, label.0, Versioning::Enabled) {
            // Without its marker the object would only look lost: put it back.
            self.promote(key)?;
            return Err(e);
        }
        self.prune_dirs(key)?;
        Ok(true)
    }

    fn remove_version(&self, key: &str, id: &str) -> Result<Deleted, StoreError> {
        let mut set_aside = false;
        let current = self.current_file(key)?;
        // Only removing the latest version brings an older one back.
        let was_latest = current.is_none() && self.stored(key)?.first().is_some_and(|s| s.id == id);
        if let Some((parent, a)) = current {
            let label = self.ensure_label(&a)?;
            if label.1 == id {
                self.refuse_if_locked(a.ino)?;
                let name = parse_key(key)?.name.ok_or(StoreError::NoSuchKey)?;
                if !self.set_aside(key, parent, name, &a, &label)? {
                    return Err(StoreError::NoSuchKey);
                }
                set_aside = true;
            }
        }
        let marker = match self.destroy_stored(key, id) {
            Ok(m) => m,
            Err(e) => {
                // Locked since it was judged: it is still there, so put it back.
                if set_aside {
                    self.promote(key)?;
                }
                return Err(e);
            }
        };
        if set_aside || was_latest {
            self.promote(key)?;
        }
        self.prune_store(key);
        if self.current_file(key)?.is_none() {
            self.prune_dirs(key)?;
        }
        Ok(Deleted {
            version_id: Some(id.to_string()),
            delete_marker: marker == Some(true),
            found: Some(set_aside || marker.is_some()),
        })
    }

    /// Makes the newest stored version the object at `key` again, if the key has no object and
    /// that version is not a delete marker.
    fn promote(&self, key: &str) -> Result<(), StoreError> {
        let Some(newest) = self.stored(key)?.into_iter().next() else {
            return Ok(());
        };
        if newest.marker {
            return Ok(());
        }
        let p = parse_key(key)?;
        let Some(name) = p.name else {
            return Ok(());
        };
        let dir = match self.make_dirs(&p.dirs) {
            Ok(d) => d,
            // A file now holds one of the directories: the version stays noncurrent.
            Err(StoreError::Conflict(_)) => return Ok(()),
            Err(e) => return Err(e),
        };
        match self.ops.link(newest.attr.ino, dir, name) {
            // Something else was published at the key.
            Ok(_) | Err(libc::EEXIST) => Ok(()),
            Err(e) => Err(io(e)),
        }
    }

    /// The keys with anything in the version store.
    fn stored_keys(&self) -> Result<Vec<String>, StoreError> {
        let Some(root) = self.find_dir(&[VERSIONS_DIR])? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for e in self.ops.readdir(root).map_err(io)? {
            if e.kind != NodeType::Dir {
                continue;
            }
            match self.xattr(e.ino, KEY_XATTR) {
                Ok(Some(k)) => {
                    let k = String::from_utf8_lossy(&k).into_owned();
                    if parse_key(&k).is_ok() {
                        out.push(k);
                    }
                }
                Ok(None) | Err(StoreError::NoSuchKey) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    fn listed(&self, key: &str, version: Version) -> Result<Option<ListedVersion>, StoreError> {
        let object = if version.marker {
            None
        } else {
            match self.ops.getattr(version.ino) {
                Ok(a) => Some(self.object(&a)?),
                Err(libc::ENOENT) => return Ok(None),
                Err(e) => return Err(io(e)),
            }
        };
        Ok(Some(ListedVersion::Version {
            key: key.to_string(),
            version,
            object,
        }))
    }

    /// Up to `max` versions, delete markers and common prefixes, by key and then newest first,
    /// after `key_marker` (and `version_marker` within it).
    pub fn list_versions(
        &self,
        prefix: &str,
        delimiter: Option<&str>,
        key_marker: Option<&str>,
        version_marker: Option<&str>,
        max: usize,
    ) -> Result<VersionPage, StoreError> {
        let mut page = VersionPage::default();
        if max == 0 {
            return Ok(page);
        }
        let delimiter = delimiter.filter(|d| !d.is_empty());
        // One more than asked tells whether the listing is truncated.
        let want = max + 1;
        if let (Some(k), Some(v)) = (key_marker, version_marker) {
            if k.starts_with(prefix) && parse_key(k).is_ok() {
                let versions = self.versions(k)?;
                let rest = versions
                    .iter()
                    .position(|x| x.id == v)
                    .map_or(versions.len(), |i| i + 1);
                for version in versions.into_iter().skip(rest) {
                    page.entries.extend(self.listed(k, version)?);
                }
            }
        }
        // Keys and prefixes past the marker: `true` for a common prefix.
        let mut keys: BTreeMap<String, bool> = BTreeMap::new();
        let (current, more) = self.list(prefix, delimiter, key_marker, want)?;
        let mut horizon = None;
        for item in current {
            let (k, is_prefix) = match item {
                Listed::Object { key, .. } => (key, false),
                Listed::Prefix(p) => (p, true),
            };
            horizon = Some(k.clone());
            keys.insert(k, is_prefix);
        }
        // Past the last current key read, the order is not known yet.
        let horizon = horizon.filter(|_| more);
        for k in self.stored_keys()? {
            if !k.starts_with(prefix) {
                continue;
            }
            let common = delimiter.and_then(|d| {
                k[prefix.len()..]
                    .find(d)
                    .map(|i| k[..prefix.len() + i + d.len()].to_string())
            });
            let is_prefix = common.is_some();
            let k = common.unwrap_or(k);
            if key_marker.is_none_or(|m| k.as_str() > m) && horizon.as_ref().is_none_or(|h| k <= *h)
            {
                keys.insert(k, is_prefix);
            }
        }
        for (k, is_prefix) in keys {
            if page.entries.len() >= want {
                break;
            }
            if is_prefix {
                page.entries.push(ListedVersion::Prefix(k));
                continue;
            }
            for version in self.versions(&k)? {
                page.entries.extend(self.listed(&k, version)?);
            }
        }
        page.truncated = page.entries.len() > max;
        page.entries.truncate(max);
        Ok(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_names_order_and_parse() {
        let (a, first) = new_version(0);
        let (b, second) = new_version(u64::MAX - 1);
        assert_eq!(b, u64::MAX);
        assert_eq!(first.len(), 32);
        assert!(first < second && a < b);
        let name = format!("{a:016x}.{first}.m");
        assert_eq!(parse_name(&name), Some((a, first.as_str(), true)));
        assert_eq!(
            parse_name("000000000000000a.null.d1234abcd"),
            Some((10, "null", false))
        );
        assert_eq!(parse_name(".atlas_s3_tmp_x"), None);
        assert_eq!(parse_label("000000000000000a.null"), Some((10, "null")));
    }
}
