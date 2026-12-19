// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Intent → placement resolution (PDF §12.3 default policies).
//!
//! Products request *intent* ("production", "database", ...) and Atlas decides the concrete
//! backend placement (StorageClass, access mode, volume mode). This keeps Ceph internals out of
//! every product. The MVP ships a built-in policy table; later slices load policies from the
//! `storage_policies` table / CRDs.

use atlas_api_types::{Placement, VolumeKind};

/// A built-in policy definition.
#[derive(Debug, Clone)]
pub struct Policy {
    pub intent: &'static str,
    pub storage_class: &'static str,
    pub access_mode: &'static str,
    pub volume_mode: &'static str,
    /// The volume kind this policy actually provisions — authoritative over whatever `kind` the
    /// caller passed in, since a named policy fully determines the backing storage (e.g. `shared`
    /// is always CephFS/`Filesystem`, never `Block`, no matter what the request said or defaulted to).
    pub kind: VolumeKind,
    pub description: &'static str,
}

/// Object-storage intent: maps a named policy to S3 Object Lock settings.
///
/// Used when creating buckets so products can request `immutable-medical-images` or
/// `audit-logs-7y` instead of manually specifying mode + days.
#[derive(Debug, Clone)]
pub struct ObjectLockIntent {
    pub intent: &'static str,
    /// `"GOVERNANCE"` or `"COMPLIANCE"`.
    pub mode: &'static str,
    /// Default retention in days (0 = no default rule, objects locked individually).
    pub default_retention_days: u32,
    pub description: &'static str,
}

/// Built-in object-lock intents for compliance and healthcare workloads.
pub const OBJECT_LOCK_INTENTS: &[ObjectLockIntent] = &[
    ObjectLockIntent {
        intent: "immutable-medical-images",
        mode: "COMPLIANCE",
        default_retention_days: 2555, // ~7 years
        description: "Medical imaging (DICOM) — COMPLIANCE, 7-year retention",
    },
    ObjectLockIntent {
        intent: "audit-logs-7y",
        mode: "COMPLIANCE",
        default_retention_days: 2555,
        description: "Audit / compliance logs — COMPLIANCE, 7-year retention",
    },
    ObjectLockIntent {
        intent: "clinical-notes-3y",
        mode: "GOVERNANCE",
        default_retention_days: 1095, // 3 years
        description: "Clinical notes — GOVERNANCE, 3-year retention",
    },
    ObjectLockIntent {
        intent: "worm-backup",
        mode: "GOVERNANCE",
        default_retention_days: 90,
        description: "Backup objects — GOVERNANCE, 90-day retention",
    },
];

/// Look up an object-lock intent by name.
pub fn find_object_lock_intent(intent: &str) -> Option<&'static ObjectLockIntent> {
    OBJECT_LOCK_INTENTS.iter().find(|p| p.intent == intent)
}

/// Resolve an intent into the settings needed to lock a single object.
/// Returns `(mode, retain_until_iso8601)` or `None` if the intent is unknown.
/// `now_unix` is the current time in seconds since the Unix epoch.
/// The returned timestamp is a simple UTC ISO-8601 string (no fractional seconds).
pub fn object_lock_for_intent(intent: &str, now_unix: i64) -> Option<(String, String)> {
    let p = find_object_lock_intent(intent)?;
    let until = now_unix + (p.default_retention_days as i64) * 86_400;
    let secs = until.max(0);
    let days = secs / 86_400;
    let time = secs % 86_400;
    let (y, m, d) = civil_from_days(days);
    let hh = time / 3600;
    let mm = (time % 3600) / 60;
    let ss = time % 60;
    let iso = format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z");
    Some((p.mode.to_string(), iso))
}

/// Convert days since Unix epoch (1970-01-01) to (year, month, day).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

/// Default block/file StorageClasses (match the Rook lab manifests, PDF §7.1).
pub const DEFAULT_BLOCK_SC: &str = "zyvor-rbd-prod";
pub const DEFAULT_FILE_SC: &str = "zyvor-cephfs-shared";

/// The built-in policy catalog (PDF §12.3).
pub const POLICIES: &[Policy] = &[
    Policy {
        intent: "production",
        storage_class: DEFAULT_BLOCK_SC,
        access_mode: "ReadWriteOnce",
        volume_mode: "Filesystem",
        kind: VolumeKind::Block,
        description: "Business VMs / app servers — RBD, 3 replicas, daily snapshots",
    },
    Policy {
        intent: "database",
        storage_class: DEFAULT_BLOCK_SC,
        access_mode: "ReadWriteOnce",
        volume_mode: "Filesystem",
        kind: VolumeKind::Block,
        description: "Databases — RBD NVMe, hourly snapshots, daily backup",
    },
    Policy {
        intent: "development",
        storage_class: DEFAULT_BLOCK_SC,
        access_mode: "ReadWriteOnce",
        volume_mode: "Filesystem",
        kind: VolumeKind::Block,
        description: "Dev/test VMs — RBD, 2 replicas, manual snapshots",
    },
    Policy {
        intent: "shared",
        storage_class: DEFAULT_FILE_SC,
        access_mode: "ReadWriteMany",
        volume_mode: "Filesystem",
        kind: VolumeKind::Filesystem,
        description: "ISO library, templates, shared reports — CephFS RWX",
    },
    Policy {
        intent: "ai",
        storage_class: DEFAULT_BLOCK_SC,
        access_mode: "ReadWriteOnce",
        volume_mode: "Filesystem",
        kind: VolumeKind::Block,
        description: "AI datasets / model workspaces — high-throughput RBD/CephFS",
    },
];

/// Look up a policy by intent name.
pub fn find(intent: &str) -> Option<&'static Policy> {
    POLICIES.iter().find(|p| p.intent == intent)
}

/// Default backend for new object (bucket) provisioning — Ceph RGW.
pub const DEFAULT_OBJECT_BACKEND: &str = "bkd_ceph_lab";

/// Resolve which backend provisions a new bucket.
pub fn resolve_object_backend(explicit: Option<&str>) -> String {
    explicit
        .map(str::to_string)
        .unwrap_or_else(|| DEFAULT_OBJECT_BACKEND.to_string())
}

/// Resolve a placement decision from an optional intent and the requested volume kind.
pub fn resolve(
    intent: Option<&str>,
    kind: VolumeKind,
    storage_class_override: Option<&str>,
) -> Result<Placement, String> {
    if let Some(sc) = storage_class_override {
        let (access, mode) = defaults_for_kind(kind);
        return Ok(Placement {
            intent: intent.unwrap_or("custom").to_string(),
            storage_class: sc.to_string(),
            access_mode: access.to_string(),
            volume_mode: mode.to_string(),
            kind,
        });
    }
    if let Some(name) = intent {
        return match find(name) {
            Some(p) => Ok(Placement {
                intent: p.intent.to_string(),
                storage_class: p.storage_class.to_string(),
                access_mode: p.access_mode.to_string(),
                volume_mode: p.volume_mode.to_string(),
                kind: p.kind,
            }),
            None => Err(format!(
                "unknown policy {name:?} — known policies: {}",
                POLICIES.iter().map(|p| p.intent).collect::<Vec<_>>().join(", ")
            )),
        };
    }
    let (access, mode) = defaults_for_kind(kind);
    Ok(Placement {
        intent: "default".to_string(),
        storage_class: match kind {
            VolumeKind::Filesystem => DEFAULT_FILE_SC.to_string(),
            _ => DEFAULT_BLOCK_SC.to_string(),
        },
        access_mode: access.to_string(),
        volume_mode: mode.to_string(),
        kind,
    })
}

fn defaults_for_kind(kind: VolumeKind) -> (&'static str, &'static str) {
    match kind {
        VolumeKind::Filesystem => ("ReadWriteMany", "Filesystem"),
        VolumeKind::Block => ("ReadWriteOnce", "Filesystem"),
        VolumeKind::Object => ("ReadWriteOnce", "Filesystem"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn named_policy_resolves() {
        let p = resolve(Some("database"), VolumeKind::Block, None).unwrap();
        assert_eq!(p.storage_class, DEFAULT_BLOCK_SC);
        assert_eq!(p.access_mode, "ReadWriteOnce");
        assert_eq!(p.intent, "database");
    }

    #[test]
    fn shared_uses_cephfs_rwx() {
        let p = resolve(Some("shared"), VolumeKind::Filesystem, None).unwrap();
        assert_eq!(p.storage_class, DEFAULT_FILE_SC);
        assert_eq!(p.access_mode, "ReadWriteMany");
    }

    #[test]
    fn override_wins() {
        let p = resolve(Some("production"), VolumeKind::Block, Some("custom-sc")).unwrap();
        assert_eq!(p.storage_class, "custom-sc");
    }

    #[test]
    fn no_intent_falls_back_by_kind() {
        let p = resolve(None, VolumeKind::Filesystem, None).unwrap();
        assert_eq!(p.storage_class, DEFAULT_FILE_SC);
    }

    #[test]
    fn unknown_intent_errors() {
        let err = resolve(Some("nonsense"), VolumeKind::Filesystem, None).unwrap_err();
        assert!(err.contains("unknown policy"));
    }

    #[test]
    fn override_ignores_unknown_intent() {
        let p = resolve(Some("nonsense"), VolumeKind::Block, Some("custom-sc")).unwrap();
        assert_eq!(p.storage_class, "custom-sc");
    }

    #[test]
    fn resolve_object_backend_explicit_override_wins() {
        assert_eq!(resolve_object_backend(Some("bkd_ceph_lab")), "bkd_ceph_lab");
    }

    #[test]
    fn resolve_object_backend_defaults_to_ceph_rgw() {
        assert_eq!(resolve_object_backend(None), DEFAULT_OBJECT_BACKEND);
        assert_eq!(DEFAULT_OBJECT_BACKEND, "bkd_ceph_lab");
    }
}

#[cfg(test)]
mod object_lock_tests {
    use super::*;

    #[test]
    fn known_object_lock_intents_resolve() {
        let medical = find_object_lock_intent("immutable-medical-images").unwrap();
        assert_eq!(medical.mode, "COMPLIANCE");
        assert_eq!(medical.default_retention_days, 2555);

        let audit = find_object_lock_intent("audit-logs-7y").unwrap();
        assert_eq!(audit.mode, "COMPLIANCE");

        assert!(find_object_lock_intent("no-such-policy").is_none());
    }

    #[test]
    fn object_lock_for_intent_computes_future_date() {
        let now = 1_767_225_600;
        let (mode, until) = object_lock_for_intent("worm-backup", now).unwrap();
        assert_eq!(mode, "GOVERNANCE");
        assert!(until.starts_with("2026-04-01T"));
        assert!(until.ends_with("Z"));
    }
}
