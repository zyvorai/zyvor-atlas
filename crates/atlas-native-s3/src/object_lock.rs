// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Object Lock (`docs/NATIVE_S3.md`, "Object Lock"): per-object COMPLIANCE retention, the
//! bucket's default retention, and legal hold.

use std::time::{SystemTime, UNIX_EPOCH};

use atlas_native::ROOT_INO;
use serde::{Deserialize, Serialize};

use crate::{
    store::{io, Bucket, StoreError, PUBLISH_ATTEMPTS},
    versioning::Versioning,
};

/// On an object: Unix seconds until which it is retention-locked (decimal, compliance mode).
pub(crate) const RETAIN_XATTR: &str = "user.atlas.s3.retain";
/// On an object: its legal hold, `ON` or `OFF`.
pub(crate) const HOLD_XATTR: &str = "user.atlas.s3.hold";
/// On the root: the bucket's Object Lock configuration.
const CONFIG_XATTR: &str = "user.atlas.s3.objectlock";
pub const MAX_RETENTION_DAYS: u32 = 36_500;
pub const MAX_RETENTION_YEARS: u32 = 100;

/// The default retention of new objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Period {
    Days(u32),
    Years(u32),
}

impl Period {
    pub fn seconds(self) -> u64 {
        const DAY: u64 = 86_400;
        match self {
            Period::Days(d) => u64::from(d) * DAY,
            Period::Years(y) => u64::from(y) * 365 * DAY,
        }
    }

    fn validate(self) -> Result<(), StoreError> {
        let ok = match self {
            Period::Days(d) => (1..=MAX_RETENTION_DAYS).contains(&d),
            Period::Years(y) => (1..=MAX_RETENTION_YEARS).contains(&y),
        };
        ok.then_some(()).ok_or_else(|| {
            StoreError::Invalid(format!(
                "a default retention is 1 to {MAX_RETENTION_DAYS} days or \
                 1 to {MAX_RETENTION_YEARS} years"
            ))
        })
    }
}

/// A bucket with Object Lock.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Period>,
}

/// The lock a write asks for on the object it creates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LockRequest {
    /// Retain until this Unix time (seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retain_until: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legal_hold: Option<bool>,
}

impl LockRequest {
    pub fn is_empty(&self) -> bool {
        self.retain_until.is_none() && self.legal_hold.is_none()
    }
}

pub(crate) fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn hold_value(on: bool) -> &'static [u8] {
    if on {
        b"ON"
    } else {
        b"OFF"
    }
}

fn not_enabled() -> StoreError {
    StoreError::InvalidRequest("the bucket has no Object Lock configuration".into())
}

impl Bucket {
    pub fn object_lock(&self) -> Result<Option<LockConfig>, StoreError> {
        match self.ops.getxattr(ROOT_INO, CONFIG_XATTR) {
            // A configuration that cannot be read is not the same as none.
            Ok(v) => serde_json::from_slice(&v)
                .map(Some)
                .map_err(|_| StoreError::Io(libc::EINVAL)),
            Err(libc::ENODATA) => Ok(None),
            Err(e) => Err(io(e)),
        }
    }

    /// Turns Object Lock on (it cannot be turned off) and sets or clears the default retention.
    pub fn set_object_lock(&self, config: &LockConfig) -> Result<(), StoreError> {
        self.writable()?;
        if let Some(p) = config.default {
            p.validate()?;
        }
        if self.versioning()? != Versioning::Enabled {
            return Err(StoreError::BucketState(
                "Object Lock needs versioning to be enabled on the bucket".into(),
            ));
        }
        let bytes = serde_json::to_vec(config).map_err(|_| StoreError::Io(libc::EINVAL))?;
        self.ops
            .setxattr(ROOT_INO, CONFIG_XATTR, &bytes, false, false)
            .map_err(io)
    }

    /// Refuses a request for a lock the bucket cannot give.
    pub fn check_lock_request(&self, lock: &LockRequest) -> Result<(), StoreError> {
        if lock.is_empty() {
            return Ok(());
        }
        self.object_lock()?.map(drop).ok_or_else(not_enabled)
    }

    /// Locks the not yet published file `ino` as `lock` and the bucket's default ask, so that it
    /// is locked from the moment it can be seen.
    pub(crate) fn lock_new(
        &self,
        state: Versioning,
        ino: u64,
        lock: &LockRequest,
    ) -> Result<(), StoreError> {
        let config = match state {
            Versioning::Never => None,
            _ => self.object_lock()?,
        };
        let Some(config) = config else {
            return if lock.is_empty() {
                Ok(())
            } else {
                Err(not_enabled())
            };
        };
        let until = lock
            .retain_until
            .or_else(|| config.default.map(|p| unix_now() + p.seconds()));
        if let Some(until) = until {
            self.ops
                .setxattr(
                    ino,
                    RETAIN_XATTR,
                    until.to_string().as_bytes(),
                    false,
                    false,
                )
                .map_err(io)?;
        }
        if let Some(on) = lock.legal_hold {
            self.ops
                .setxattr(ino, HOLD_XATTR, hold_value(on), false, false)
                .map_err(io)?;
        }
        Ok(())
    }

    /// Unix seconds the file is retention-locked until (0 = not locked).
    pub(crate) fn retained_until(&self, ino: u64) -> Result<u64, StoreError> {
        match self.ops.getxattr(ino, RETAIN_XATTR) {
            Ok(v) => Ok(std::str::from_utf8(&v)
                .ok()
                .and_then(|s| s.trim().parse().ok())
                .unwrap_or(0)),
            Err(libc::ENODATA | libc::ENOENT) => Ok(0),
            Err(e) => Err(io(e)),
        }
    }

    pub(crate) fn refuse_if_retained(&self, ino: u64) -> Result<(), StoreError> {
        let until = self.retained_until(ino)?;
        if until > unix_now() {
            return Err(StoreError::Locked(format!(
                "the object is retention-locked until {until} (unix seconds)"
            )));
        }
        Ok(())
    }

    /// Refuses a retained or held file; otherwise returns the legal hold attribute as read.
    pub(crate) fn refuse_if_locked(&self, ino: u64) -> Result<Option<Vec<u8>>, StoreError> {
        let hold = self.xattr(ino, HOLD_XATTR)?;
        if hold.as_deref() == Some(hold_value(true)) {
            return Err(StoreError::Locked("the object is on legal hold".into()));
        }
        self.refuse_if_retained(ino)?;
        Ok(hold)
    }

    /// The file of the current object, or of version `version_id`.
    fn locked_file(&self, key: &str, version_id: Option<&str>) -> Result<u64, StoreError> {
        Ok(match version_id {
            Some(v) => self.version(key, v)?.ino,
            None => self.head(key)?.ino,
        })
    }

    /// The retention-lock expiry (0 = none) of the object or version.
    pub fn retention(&self, key: &str, version_id: Option<&str>) -> Result<u64, StoreError> {
        let ino = self.locked_file(key, version_id)?;
        self.retained_until(ino)
    }

    /// Locks the object or version against deletion until `until`. Only ever extended.
    pub fn set_retention(
        &self,
        key: &str,
        version_id: Option<&str>,
        until: u64,
    ) -> Result<(), StoreError> {
        self.writable()?;
        for _ in 0..PUBLISH_ATTEMPTS {
            let ino = self.locked_file(key, version_id)?;
            let cur = self.retained_until(ino)?;
            if until < cur {
                return Err(StoreError::Locked(format!(
                    "the object is locked until {cur}; retention cannot be shortened"
                )));
            }
            match self.ops.setxattr(
                ino,
                RETAIN_XATTR,
                until.to_string().as_bytes(),
                false,
                false,
            ) {
                // Replaced since it was looked up: lock what is there now.
                Err(libc::ENOENT) => self.forget(key),
                r => return r.map_err(io),
            }
        }
        Err(StoreError::ConditionalConflict(
            "the object kept changing while it was locked".into(),
        ))
    }

    /// The legal hold of the object or version; `None` if it never had one.
    pub fn legal_hold(
        &self,
        key: &str,
        version_id: Option<&str>,
    ) -> Result<Option<bool>, StoreError> {
        let ino = self.locked_file(key, version_id)?;
        self.hold_of(ino)
    }

    pub(crate) fn hold_of(&self, ino: u64) -> Result<Option<bool>, StoreError> {
        Ok(self.xattr(ino, HOLD_XATTR)?.map(|v| v == hold_value(true)))
    }

    pub fn set_legal_hold(
        &self,
        key: &str,
        version_id: Option<&str>,
        on: bool,
    ) -> Result<(), StoreError> {
        self.writable()?;
        if self.object_lock()?.is_none() {
            return Err(not_enabled());
        }
        if key.ends_with('/') {
            return Err(StoreError::InvalidRequest(
                "a directory marker cannot be put on legal hold".into(),
            ));
        }
        for _ in 0..PUBLISH_ATTEMPTS {
            let ino = self.locked_file(key, version_id)?;
            match self
                .ops
                .setxattr(ino, HOLD_XATTR, hold_value(on), false, false)
            {
                Err(libc::ENOENT) => self.forget(key),
                r => return r.map_err(io),
            }
        }
        Err(StoreError::ConditionalConflict(
            "the object kept changing while its hold was set".into(),
        ))
    }
}
