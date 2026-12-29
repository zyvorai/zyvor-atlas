// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Bucket lifecycle (`docs/NATIVE_S3.md`, "Lifecycle"): the rules, stored on the filesystem's
//! root so every gateway reads the same ones, and the pass that applies them.
//!
//! Expiry destroys data, so everything here errs towards keeping it: a rule this build does not
//! fully understand is refused, a stored configuration it cannot read is not applied, and an
//! object is removed only by the cluster's compare-and-delete ([`Ops::unlink_if`]), which
//! refuses one that changed since it was judged or is retention-locked. That also makes any
//! number of gateways running passes at once safe.

use std::{
    collections::BTreeSet,
    sync::atomic::{AtomicBool, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use atlas_native::{ConditionalUnlink, NodeType, ROOT_INO};
use s3s::{dto, s3_error, S3Error, S3ErrorCode, S3Result};
use serde::{Deserialize, Serialize};

use crate::{
    object_lock::RETAIN_XATTR,
    store::{parse_key, Bucket, Listed, StoreError, Upload},
    tagging::{self, Tags},
};

/// On the root: the bucket's lifecycle configuration (JSON of [`Lifecycle`]).
const LIFECYCLE_XATTR: &str = "user.atlas.s3.lifecycle";
/// Set by object versioning, which is not part of lifecycle yet: on the root of a bucket that has
/// it configured, and on an object under legal hold (`OFF` once lifted). Both are honoured here
/// so that expiry never destroys what they keep.
const VERSIONING_XATTR: &str = "user.atlas.s3.versioning";
const HOLD_XATTR: &str = "user.atlas.s3.hold";
/// The largest extended attribute the cluster stores.
const MAX_STORED_BYTES: usize = 64 << 10;
const MAX_RULES: usize = 1000;
const MAX_ID_CHARS: usize = 255;
const DAY_SECS: i64 = 86_400;
/// Times a listing page is retried when directories disappear under it.
const LIST_ATTEMPTS: usize = 4;

/// A bucket's rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lifecycle {
    pub rules: Vec<Rule>,
}

/// One rule. An object must meet every one of `prefix`, `tags` and the sizes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub id: String,
    pub enabled: bool,
    #[serde(default)]
    pub prefix: Option<String>,
    #[serde(default)]
    pub tags: Tags,
    #[serde(default)]
    pub larger_than: Option<u64>,
    #[serde(default)]
    pub smaller_than: Option<u64>,
    /// `prefix` was given as the rule's own `<Prefix>`, not in a `<Filter>`.
    #[serde(default)]
    pub rule_prefix: bool,
    /// The filter was given as `<And>`.
    #[serde(default)]
    pub and: bool,
    #[serde(default)]
    pub expire_days: Option<u32>,
    /// Unix seconds, a midnight UTC.
    #[serde(default)]
    pub expire_date: Option<i64>,
    #[serde(default)]
    pub abort_upload_days: Option<u32>,
}

/// Whether something `born` (Unix seconds) is `days` old at `now`. As S3 counts it: the age is
/// added to the time of birth and rounded up to the next midnight UTC.
fn aged(born: i64, days: u32, now: i64) -> bool {
    let at = born.saturating_add(i64::from(days).saturating_mul(DAY_SECS));
    let due = at
        .div_euclid(DAY_SECS)
        .saturating_add(1)
        .saturating_mul(DAY_SECS);
    now >= due
}

impl Rule {
    fn key_and_size(&self, key: &str, size: u64) -> bool {
        self.prefix.as_deref().is_none_or(|p| key.starts_with(p))
            && self.larger_than.is_none_or(|n| size > n)
            && self.smaller_than.is_none_or(|n| size < n)
    }

    fn tagged(&self, tags: &Tags) -> bool {
        self.tags.iter().all(|t| tags.contains(t))
    }

    /// Whether this rule's expiration is due for an object born at `born`.
    fn expires(&self, born: i64, now: i64) -> bool {
        self.expire_days.is_some_and(|d| aged(born, d, now))
            || self.expire_date.is_some_and(|d| now >= d)
    }
}

impl Lifecycle {
    /// The first enabled rule that expires the object, judging everything but its tags when
    /// `tags` is `None`.
    pub fn expiring(
        &self,
        key: &str,
        size: u64,
        born: i64,
        tags: Option<&Tags>,
        now: i64,
    ) -> Option<&Rule> {
        self.rules.iter().find(|r| {
            r.enabled
                && r.key_and_size(key, size)
                && tags.is_none_or(|t| r.tagged(t))
                && r.expires(born, now)
        })
    }

    /// The first enabled rule that aborts an upload of `key` initiated at `initiated`.
    pub fn aborting(&self, key: &str, initiated: i64, now: i64) -> Option<&Rule> {
        self.rules.iter().find(|r| {
            r.enabled
                && r.prefix.as_deref().is_none_or(|p| key.starts_with(p))
                && r.abort_upload_days.is_some_and(|d| aged(initiated, d, now))
        })
    }

    /// Validates a `PutBucketLifecycleConfiguration` body.
    pub fn from_s3(config: dto::BucketLifecycleConfiguration) -> S3Result<Self> {
        if config.rules.is_empty() || config.rules.len() > MAX_RULES {
            return Err(s3_error!(
                MalformedXML,
                "a configuration has 1 to 1000 rules"
            ));
        }
        let mut ids = BTreeSet::new();
        let mut rules = Vec::with_capacity(config.rules.len());
        for (n, r) in config.rules.into_iter().enumerate() {
            let rule = rule_from_s3(n, r)?;
            if !ids.insert(rule.id.clone()) {
                return Err(invalid("rule IDs must be unique"));
            }
            rules.push(rule);
        }
        Ok(Self { rules })
    }

    pub fn to_s3(&self) -> S3Result<dto::LifecycleRules> {
        self.rules.iter().map(rule_to_s3).collect()
    }
}

fn invalid(message: &str) -> S3Error {
    S3Error::with_message(S3ErrorCode::InvalidArgument, message.to_string())
}

fn unsupported(message: &str) -> S3Error {
    S3Error::with_message(S3ErrorCode::NotImplemented, message.to_string())
}

fn positive(days: i32) -> S3Result<u32> {
    u32::try_from(days)
        .ok()
        .filter(|d| *d > 0)
        .ok_or_else(|| invalid("days must be a positive integer"))
}

fn size(bytes: Option<i64>) -> S3Result<Option<u64>> {
    bytes
        .map(|b| u64::try_from(b).map_err(|_| invalid("object sizes cannot be negative")))
        .transpose()
}

fn tag(t: dto::Tag) -> S3Result<(String, String)> {
    t.key
        .zip(t.value)
        .ok_or_else(|| s3_error!(InvalidTag, "a tag needs a Key and a Value"))
}

fn rule_from_s3(n: usize, r: dto::LifecycleRule) -> S3Result<Rule> {
    if r.transitions.is_some() || r.noncurrent_version_transitions.is_some() {
        return Err(unsupported(
            "transitions are not supported: atlas-native tiers cold data by cluster policy, not per object",
        ));
    }
    if r.noncurrent_version_expiration.is_some() {
        return Err(unsupported(
            "rules for noncurrent versions are not supported",
        ));
    }
    let id = match r.id {
        Some(id) if id.chars().count() > MAX_ID_CHARS => {
            return Err(invalid("a rule ID is at most 255 characters"))
        }
        Some(id) if !id.is_empty() => id,
        _ => format!("rule-{}", n + 1),
    };
    let mut rule = Rule {
        id,
        enabled: match r.status.as_str() {
            dto::ExpirationStatus::ENABLED => true,
            dto::ExpirationStatus::DISABLED => false,
            _ => return Err(s3_error!(MalformedXML, "Status is Enabled or Disabled")),
        },
        ..Rule::default()
    };
    match (r.filter, r.prefix) {
        (None, Some(p)) => {
            rule.prefix = Some(p);
            rule.rule_prefix = true;
        }
        (Some(f), None) => apply_filter(&mut rule, f)?,
        // Without either, a slip would expire the whole bucket.
        _ => {
            return Err(s3_error!(
                MalformedXML,
                "a rule needs exactly one of Filter and Prefix"
            ))
        }
    }
    if let Some(e) = r.expiration {
        if e.expired_object_delete_marker.is_some() {
            return Err(unsupported("delete markers are not supported"));
        }
        match (e.days, e.date) {
            (Some(days), None) => rule.expire_days = Some(positive(days)?),
            (None, Some(date)) => {
                let t = time::OffsetDateTime::from(date);
                if t.unix_timestamp().rem_euclid(DAY_SECS) != 0 || t.nanosecond() != 0 {
                    return Err(invalid("an expiration Date must be a midnight UTC"));
                }
                rule.expire_date = Some(t.unix_timestamp());
            }
            _ => {
                return Err(s3_error!(
                    MalformedXML,
                    "Expiration needs exactly one of Days and Date"
                ))
            }
        }
    }
    if let Some(a) = r.abort_incomplete_multipart_upload {
        let days = a
            .days_after_initiation
            .ok_or_else(|| s3_error!(MalformedXML, "DaysAfterInitiation is required"))?;
        rule.abort_upload_days = Some(positive(days)?);
        if !rule.tags.is_empty() || rule.larger_than.is_some() || rule.smaller_than.is_some() {
            return Err(invalid(
                "AbortIncompleteMultipartUpload takes a prefix filter only",
            ));
        }
    }
    if rule.expire_days.is_none() && rule.expire_date.is_none() && rule.abort_upload_days.is_none()
    {
        return Err(invalid("a rule needs an action"));
    }
    Ok(rule)
}

fn apply_filter(rule: &mut Rule, f: dto::LifecycleRuleFilter) -> S3Result<()> {
    let given = [
        f.and.is_some(),
        f.prefix.is_some(),
        f.tag.is_some(),
        f.object_size_greater_than.is_some(),
        f.object_size_less_than.is_some(),
    ];
    if given.into_iter().filter(|g| *g).count() > 1 {
        return Err(s3_error!(
            MalformedXML,
            "a Filter holds one condition; combine several with And"
        ));
    }
    let (prefix, tags, larger, smaller) = match f.and {
        Some(a) => {
            rule.and = true;
            (
                a.prefix,
                a.tags.unwrap_or_default(),
                a.object_size_greater_than,
                a.object_size_less_than,
            )
        }
        None => (
            f.prefix,
            f.tag.into_iter().collect(),
            f.object_size_greater_than,
            f.object_size_less_than,
        ),
    };
    rule.prefix = prefix;
    rule.tags = tags.into_iter().map(tag).collect::<S3Result<_>>()?;
    tagging::validate(&rule.tags)
        .map_err(|e| S3Error::with_message(S3ErrorCode::InvalidTag, e.to_string()))?;
    rule.larger_than = size(larger)?;
    rule.smaller_than = size(smaller)?;
    if rule
        .larger_than
        .zip(rule.smaller_than)
        .is_some_and(|(l, s)| l >= s)
    {
        return Err(invalid(
            "ObjectSizeGreaterThan must be below ObjectSizeLessThan",
        ));
    }
    Ok(())
}

fn rule_to_s3(r: &Rule) -> S3Result<dto::LifecycleRule> {
    let as_tag = |(k, v): &(String, String)| dto::Tag {
        key: Some(k.clone()),
        value: Some(v.clone()),
    };
    let signed = |n: Option<u64>| n.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
    let days = |d: u32| i32::try_from(d).unwrap_or(i32::MAX);
    let filter = (!r.rule_prefix).then(|| {
        let mut f = dto::LifecycleRuleFilter::default();
        if r.and {
            f.and = Some(dto::LifecycleRuleAndOperator {
                prefix: r.prefix.clone(),
                tags: (!r.tags.is_empty()).then(|| r.tags.iter().map(as_tag).collect()),
                object_size_greater_than: signed(r.larger_than),
                object_size_less_than: signed(r.smaller_than),
            });
        } else {
            f.prefix = r.prefix.clone();
            f.tag = r.tags.first().map(as_tag);
            f.object_size_greater_than = signed(r.larger_than);
            f.object_size_less_than = signed(r.smaller_than);
        }
        f
    });
    let date = r
        .expire_date
        .map(|d| {
            time::OffsetDateTime::from_unix_timestamp(d)
                .map(dto::Timestamp::from)
                .map_err(|_| s3_error!(InternalError, "bad expiration date"))
        })
        .transpose()?;
    let expiration =
        (r.expire_days.is_some() || date.is_some()).then(|| dto::LifecycleExpiration {
            days: r.expire_days.map(days),
            date,
            ..Default::default()
        });
    Ok(dto::LifecycleRule {
        id: Some(r.id.clone()),
        status: dto::ExpirationStatus::from_static(if r.enabled {
            dto::ExpirationStatus::ENABLED
        } else {
            dto::ExpirationStatus::DISABLED
        }),
        filter,
        prefix: r.rule_prefix.then(|| r.prefix.clone()).flatten(),
        expiration,
        abort_incomplete_multipart_upload: r.abort_upload_days.map(|d| {
            dto::AbortIncompleteMultipartUpload {
                days_after_initiation: Some(days(d)),
            }
        }),
        noncurrent_version_expiration: None,
        noncurrent_version_transitions: None,
        transitions: None,
    })
}

/// What one pass did, or with a dry run would have done.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    pub expired: u64,
    pub expired_bytes: u64,
    pub aborted_uploads: u64,
    /// Due, but retention-locked or on legal hold.
    pub locked: u64,
    /// Due, but changed or gone by the time they were to be removed.
    pub changed: u64,
    pub failed: u64,
}

fn errno(e: i32) -> StoreError {
    StoreError::Io(e)
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

impl Bucket {
    fn stored_lifecycle(&self) -> Result<Option<Vec<u8>>, StoreError> {
        match self.ops.getxattr(ROOT_INO, LIFECYCLE_XATTR) {
            Ok(v) => Ok(Some(v)),
            Err(libc::ENODATA) => Ok(None),
            Err(e) => Err(errno(e)),
        }
    }

    /// The bucket's rules. One that cannot be read (damaged, or written by a newer build) is an
    /// error, never "no rules" or a part of them.
    pub fn lifecycle(&self) -> Result<Option<Lifecycle>, StoreError> {
        self.stored_lifecycle()?
            .map(|v| {
                serde_json::from_slice(&v).map_err(|_| {
                    StoreError::Invalid("the stored lifecycle configuration cannot be read".into())
                })
            })
            .transpose()
    }

    pub fn set_lifecycle(&self, rules: &Lifecycle) -> Result<(), StoreError> {
        if self.is_read_only() {
            return Err(StoreError::ReadOnly);
        }
        let bytes = serde_json::to_vec(rules).map_err(|_| errno(libc::EINVAL))?;
        if bytes.len() > MAX_STORED_BYTES {
            return Err(StoreError::Invalid(
                "the lifecycle configuration is over 64 KiB".into(),
            ));
        }
        self.ops
            .setxattr(ROOT_INO, LIFECYCLE_XATTR, &bytes, false, false)
            .map_err(errno)
    }

    pub fn delete_lifecycle(&self) -> Result<(), StoreError> {
        if self.is_read_only() {
            return Err(StoreError::ReadOnly);
        }
        match self.ops.removexattr(ROOT_INO, LIFECYCLE_XATTR) {
            Ok(()) | Err(libc::ENODATA) => Ok(()),
            Err(e) => Err(errno(e)),
        }
    }

    fn attribute(&self, ino: u64, name: &str) -> Result<Option<Vec<u8>>, StoreError> {
        match self.ops.getxattr(ino, name) {
            Ok(v) => Ok(Some(v)),
            Err(libc::ENODATA) => Ok(None),
            Err(libc::ENOENT) => Err(StoreError::NoSuchKey),
            Err(e) => Err(errno(e)),
        }
    }

    /// Applies the bucket's rules to its current objects and unfinished uploads as of `now`
    /// (Unix seconds; `None`: the clock). Stops early when `stop` is set or the rules change.
    /// With `dry_run` nothing is removed; what would be is logged and counted.
    pub fn apply_lifecycle(
        &self,
        now: Option<i64>,
        dry_run: bool,
        stop: &AtomicBool,
    ) -> Result<Report, StoreError> {
        let mut report = Report::default();
        if self.is_read_only() {
            return Ok(report);
        }
        let Some(stored) = self.stored_lifecycle()? else {
            return Ok(report);
        };
        let Some(rules) = self.lifecycle()? else {
            return Ok(report);
        };
        let pass = Pass {
            bucket: self,
            stored,
            rules,
            now: now.unwrap_or_else(unix_now),
            dry_run,
            stop,
        };
        pass.objects(&mut report)?;
        pass.uploads(&mut report)?;
        Ok(report)
    }
}

struct Pass<'a> {
    bucket: &'a Bucket,
    /// The configuration as read at the start.
    stored: Vec<u8>,
    rules: Lifecycle,
    now: i64,
    dry_run: bool,
    stop: &'a AtomicBool,
}

impl Pass<'_> {
    /// False once the pass must end: asked to, or the rules are no longer the ones it read.
    fn current(&self) -> Result<bool, StoreError> {
        Ok(!self.stop.load(Ordering::Relaxed)
            && self.bucket.stored_lifecycle()?.as_ref() == Some(&self.stored))
    }

    fn objects(&self, report: &mut Report) -> Result<(), StoreError> {
        if !self
            .rules
            .rules
            .iter()
            .any(|r| r.enabled && (r.expire_days.is_some() || r.expire_date.is_some()))
        {
            return Ok(());
        }
        // Expiring a current object there must keep it as a version; removing it would not.
        if self.bucket.attribute(ROOT_INO, VERSIONING_XATTR)?.is_some() {
            tracing::warn!(bucket = %self.bucket.name, "lifecycle expiration is not applied to a bucket with versioning configured");
            return Ok(());
        }
        let mut after: Option<String> = None;
        let mut attempts = 0;
        while !self.stop.load(Ordering::Relaxed) {
            let (items, more) = match self.bucket.list("", None, after.as_deref(), 1000) {
                // A directory emptied and removed while it was walked.
                Err(StoreError::Io(libc::ENOENT) | StoreError::NoSuchKey)
                    if attempts < LIST_ATTEMPTS =>
                {
                    attempts += 1;
                    continue;
                }
                r => r?,
            };
            attempts = 0;
            for item in &items {
                let Listed::Object { key, object } = item else {
                    continue;
                };
                after = Some(key.clone());
                // The age judged below is never younger than the listed modification time.
                let born = object.mtime_ns.div_euclid(1_000_000_000);
                if key.ends_with('/')
                    || self
                        .rules
                        .expiring(key, object.content_len(), born, None, self.now)
                        .is_none()
                {
                    continue;
                }
                if !self.current()? {
                    return Ok(());
                }
                match self.expire(key, report) {
                    Ok(()) => {}
                    // Removed while it was judged.
                    Err(StoreError::NoSuchKey) => report.changed += 1,
                    Err(e @ (StoreError::ConditionalUnsupported | StoreError::ReadOnly)) => {
                        return Err(e)
                    }
                    Err(e) => {
                        tracing::warn!(bucket = %self.bucket.name, key, error = %e, "lifecycle could not expire an object");
                        report.failed += 1;
                    }
                }
            }
            if !more || items.is_empty() {
                break;
            }
        }
        Ok(())
    }

    /// Judges the object at `key` again from its file, then has the cluster remove exactly that.
    fn expire(&self, key: &str, report: &mut Report) -> Result<(), StoreError> {
        let b = self.bucket;
        let Ok(path) = parse_key(key) else {
            return Ok(());
        };
        let Some(name) = path.name else {
            return Ok(());
        };
        let mut chain = vec![ROOT_INO];
        for d in &path.dirs {
            match b.ops.lookup(*chain.last().unwrap_or(&ROOT_INO), d) {
                Ok(a) if a.kind == NodeType::Dir => chain.push(a.ino),
                Ok(_) | Err(libc::ENOENT) => return Ok(()),
                Err(e) => return Err(errno(e)),
            }
        }
        let dir = *chain.last().unwrap_or(&ROOT_INO);
        b.ops.forget_entry(dir, name);
        // Attributes first: whatever is read afterwards, a change since moves the change time
        // and the cluster refuses.
        let a = match b.ops.lookup(dir, name) {
            Ok(a) if a.kind == NodeType::File => a,
            Ok(_) | Err(libc::ENOENT) => return Ok(()),
            Err(e) => return Err(errno(e)),
        };
        // A file whose times were set through NFS or FUSE (`cp -p`, `rsync -a`, an unpacked
        // archive) can look years old the day it arrives. Only the gateway's own record vouches
        // for a modification time; otherwise the later of it and the change time counts.
        let born_ns = if b.recorded(&a)? {
            a.mtime_ns
        } else {
            a.mtime_ns.max(a.ctime_ns)
        };
        let born = born_ns.div_euclid(1_000_000_000);
        let tags = b.tags_of(a.ino)?;
        // Size filters are about the content, which is shorter than an encrypted file.
        let size = b.object(&a)?.content_len();
        let Some(rule) = self.rules.expiring(key, size, born, Some(&tags), self.now) else {
            return Ok(());
        };
        // Judged by this gateway's clock only to report it: the cluster decides.
        // A hold placed after this read moves the change time, so the cluster refuses then.
        let held = b.attribute(a.ino, HOLD_XATTR)?.is_some_and(|v| v != b"OFF");
        if held || b.retained_until(a.ino)? > u64::try_from(unix_now()).unwrap_or(0) {
            report.locked += 1;
            return Ok(());
        }
        if self.dry_run {
            tracing::info!(bucket = %b.name, key, rule = %rule.id, bytes = a.size, "lifecycle dry run: would expire");
        } else {
            let unlink = ConditionalUnlink {
                fs: String::new(),
                parent: dir,
                name: name.into(),
                ino: a.ino,
                size: a.size,
                mtime_ns: a.mtime_ns,
                ctime_ns: a.ctime_ns,
                retain_xattr: Some(RETAIN_XATTR.into()),
                now_ns: 0,
            };
            match b.ops.unlink_if(&unlink) {
                Ok(()) => {}
                Err(libc::ECANCELED | libc::ENOENT) => {
                    report.changed += 1;
                    return Ok(());
                }
                Err(libc::EAGAIN) => {
                    report.locked += 1;
                    return Ok(());
                }
                // Never fall back to a plain delete.
                Err(libc::ENOSYS | libc::EOPNOTSUPP) => {
                    return Err(StoreError::ConditionalUnsupported)
                }
                Err(e) => return Err(errno(e)),
            }
            tracing::info!(bucket = %b.name, key, rule = %rule.id, bytes = a.size, "lifecycle expired an object");
            b.prune(&chain, &path.dirs);
        }
        report.expired += 1;
        report.expired_bytes += a.size;
        Ok(())
    }

    fn uploads(&self, report: &mut Report) -> Result<(), StoreError> {
        if !self
            .rules
            .rules
            .iter()
            .any(|r| r.enabled && r.abort_upload_days.is_some())
        {
            return Ok(());
        }
        for Upload {
            key,
            id,
            initiated_ns,
        } in self.bucket.list_uploads("")?
        {
            let initiated = initiated_ns.div_euclid(1_000_000_000);
            let Some(rule) = self.rules.aborting(&key, initiated, self.now) else {
                continue;
            };
            if !self.current()? {
                break;
            }
            if self.dry_run {
                tracing::info!(bucket = %self.bucket.name, key, upload = id, rule = %rule.id, "lifecycle dry run: would abort an upload");
            } else {
                match self.bucket.abort_upload(&id, &key) {
                    Ok(()) => {}
                    // Completed or aborted meanwhile.
                    Err(StoreError::NoSuchUpload) => continue,
                    Err(e) => {
                        tracing::warn!(bucket = %self.bucket.name, key, error = %e, "lifecycle could not abort an upload");
                        report.failed += 1;
                        continue;
                    }
                }
                tracing::info!(bucket = %self.bucket.name, key, upload = id, rule = %rule.id, "lifecycle aborted an upload");
            }
            report.aborted_uploads += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2030-01-01T00:00:00Z.
    const MIDNIGHT: i64 = 1_893_456_000;

    fn days(n: i32) -> dto::LifecycleExpiration {
        dto::LifecycleExpiration {
            days: Some(n),
            ..Default::default()
        }
    }

    fn rule(filter: Option<dto::LifecycleRuleFilter>) -> dto::LifecycleRule {
        dto::LifecycleRule {
            id: None,
            status: dto::ExpirationStatus::from_static(dto::ExpirationStatus::ENABLED),
            filter,
            prefix: None,
            expiration: Some(days(1)),
            abort_incomplete_multipart_upload: None,
            noncurrent_version_expiration: None,
            noncurrent_version_transitions: None,
            transitions: None,
        }
    }

    fn config(rules: Vec<dto::LifecycleRule>) -> S3Result<Lifecycle> {
        Lifecycle::from_s3(dto::BucketLifecycleConfiguration { rules })
    }

    fn all() -> Option<dto::LifecycleRuleFilter> {
        Some(dto::LifecycleRuleFilter::default())
    }

    fn code(r: S3Result<Lifecycle>) -> S3ErrorCode {
        r.unwrap_err().code().clone()
    }

    #[test]
    fn ages_round_up_to_the_next_midnight() {
        for born in [MIDNIGHT, MIDNIGHT + 1, MIDNIGHT + DAY_SECS - 1] {
            let due = MIDNIGHT + 3 * DAY_SECS;
            assert!(!aged(born, 2, due - 1), "{born}");
            assert!(aged(born, 2, due), "{born}");
        }
        assert!(!aged(i64::MAX, u32::MAX, i64::MAX - 1));
    }

    #[test]
    fn every_condition_of_a_rule_must_hold() {
        let c = config(vec![rule(Some(dto::LifecycleRuleFilter {
            and: Some(dto::LifecycleRuleAndOperator {
                prefix: Some("logs/".into()),
                tags: Some(vec![dto::Tag {
                    key: Some("tmp".into()),
                    value: Some("yes".into()),
                }]),
                object_size_greater_than: Some(10),
                object_size_less_than: Some(20),
            }),
            ..Default::default()
        }))])
        .unwrap();
        let tagged: Tags = vec![("tmp".into(), "yes".into()), ("a".into(), "b".into())];
        let now = MIDNIGHT + 2 * DAY_SECS;
        let hit = |key: &str, size, tags: &Tags, now| {
            c.expiring(key, size, MIDNIGHT, Some(tags), now).is_some()
        };
        assert!(hit("logs/a", 11, &tagged, now));
        assert!(hit("logs/a", 19, &tagged, now));
        assert!(!hit("logs/a", 10, &tagged, now));
        assert!(!hit("logs/a", 20, &tagged, now));
        assert!(!hit("log/a", 11, &tagged, now));
        assert!(!hit("logs/a", 11, &Tags::new(), now));
        assert!(!hit("logs/a", 11, &vec![("tmp".into(), "no".into())], now));
        assert!(!hit("logs/a", 11, &tagged, now - 1));
        // Tags and sizes round-trip.
        let back = c.to_s3().unwrap();
        assert_eq!(config(back).unwrap(), c);
    }

    #[test]
    fn dates_disabled_rules_and_uploads() {
        let mut dated = rule(all());
        dated.expiration = Some(dto::LifecycleExpiration {
            date: Some(dto::Timestamp::from(
                time::OffsetDateTime::from_unix_timestamp(MIDNIGHT).unwrap(),
            )),
            ..Default::default()
        });
        let c = config(vec![dated.clone()]).unwrap();
        assert!(c.expiring("k", 0, 0, None, MIDNIGHT - 1).is_none());
        assert!(c.expiring("k", 0, 0, None, MIDNIGHT).is_some());
        assert_eq!(config(c.to_s3().unwrap()).unwrap(), c);

        dated.status = dto::ExpirationStatus::from_static(dto::ExpirationStatus::DISABLED);
        dated.abort_incomplete_multipart_upload = Some(dto::AbortIncompleteMultipartUpload {
            days_after_initiation: Some(1),
        });
        let off = config(vec![dated]).unwrap();
        assert!(off.expiring("k", 0, 0, None, MIDNIGHT).is_none());
        assert!(off.aborting("k", 0, MIDNIGHT).is_none());

        let mut abort = rule(None);
        abort.prefix = Some("up/".into());
        abort.expiration = None;
        abort.abort_incomplete_multipart_upload = Some(dto::AbortIncompleteMultipartUpload {
            days_after_initiation: Some(7),
        });
        let c = config(vec![abort]).unwrap();
        let due = MIDNIGHT + 8 * DAY_SECS;
        assert!(c.aborting("up/x", MIDNIGHT, due).is_some());
        assert!(c.aborting("up/x", MIDNIGHT, due - 1).is_none());
        assert!(c.aborting("other", MIDNIGHT, due).is_none());
        assert!(c.expiring("up/x", 0, 0, None, due).is_none());
        assert_eq!(config(c.to_s3().unwrap()).unwrap(), c);
    }

    #[test]
    fn refuses_what_it_would_have_to_ignore() {
        use S3ErrorCode as E;
        assert_eq!(code(config(vec![])), E::MalformedXML);
        // No filter and no prefix, or both.
        assert_eq!(code(config(vec![rule(None)])), E::MalformedXML);
        let mut both = rule(all());
        both.prefix = Some("a".into());
        assert_eq!(code(config(vec![both])), E::MalformedXML);
        // Two conditions outside And.
        let two = dto::LifecycleRuleFilter {
            prefix: Some("a".into()),
            object_size_less_than: Some(1),
            ..Default::default()
        };
        assert_eq!(code(config(vec![rule(Some(two))])), E::MalformedXML);
        for n in [0, -1] {
            let mut r = rule(all());
            r.expiration = Some(days(n));
            assert_eq!(code(config(vec![r])), E::InvalidArgument);
        }
        let mut r = rule(all());
        r.expiration = None;
        assert_eq!(code(config(vec![r])), E::InvalidArgument);
        let mut r = rule(all());
        r.expiration = Some(dto::LifecycleExpiration::default());
        assert_eq!(code(config(vec![r])), E::MalformedXML);
        let mut r = rule(all());
        r.expiration = Some(dto::LifecycleExpiration {
            date: Some(dto::Timestamp::from(
                time::OffsetDateTime::from_unix_timestamp(MIDNIGHT + 1).unwrap(),
            )),
            ..Default::default()
        });
        assert_eq!(code(config(vec![r])), E::InvalidArgument);
        let mut r = rule(all());
        r.transitions = Some(Vec::new());
        assert_eq!(code(config(vec![r])), E::NotImplemented);
        let mut r = rule(all());
        r.noncurrent_version_expiration = Some(Default::default());
        assert_eq!(code(config(vec![r])), E::NotImplemented);
        let mut r = rule(Some(dto::LifecycleRuleFilter {
            object_size_greater_than: Some(1),
            ..Default::default()
        }));
        r.abort_incomplete_multipart_upload = Some(dto::AbortIncompleteMultipartUpload {
            days_after_initiation: Some(1),
        });
        assert_eq!(code(config(vec![r])), E::InvalidArgument);
        let mut a = rule(all());
        a.id = Some("same".into());
        assert_eq!(code(config(vec![a.clone(), a])), E::InvalidArgument);
    }
}
