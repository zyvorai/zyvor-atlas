// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

use atlas_api_types::{BackendType, Capabilities};
use atlas_common::AppError;
use axum::{http::StatusCode, Json};
use serde_json::{json, Value};

pub(crate) const CEPH_BACKEND_ID: &str = "bkd_ceph_lab";
pub(crate) const DEFAULT_RBD_POOL: &str = "rbd-nvme-prod";

pub(crate) fn accepted(
    job: &atlas_api_types::JobRecord,
    resource: Value,
) -> (StatusCode, Json<Value>) {
    (
        StatusCode::ACCEPTED,
        Json(json!({
            "job_id": job.id,
            "state": job.state,
            "resource": resource,
            "links": { "job": format!("/api/atlas/v1/jobs/{}", job.id) }
        })),
    )
}

/// Optional `?limit=&offset=` for list endpoints. Without them a list is returned whole, as before.
#[derive(Debug, Default, serde::Deserialize)]
pub(crate) struct Page {
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// Maximum `limit` a caller may ask for.
pub(crate) const MAX_PAGE_LIMIT: i64 = 1000;

/// Maximum `offset` a caller may ask for (one million rows).
pub(crate) const MAX_PAGE_OFFSET: i64 = atlas_inventory::MAX_PAGE_OFFSET;

impl Page {
    /// A `limit` outside `1..=1000` or an `offset` outside `0..=1_000_000` is a 400 rather than a
    /// silent clamp.
    pub(crate) fn validate(&self) -> Result<(), AppError> {
        if let Some(l) = self.limit {
            if !(1..=MAX_PAGE_LIMIT).contains(&l) {
                return Err(AppError::Validation(format!(
                    "limit must be between 1 and {MAX_PAGE_LIMIT}"
                )));
            }
        }
        if let Some(o) = self.offset {
            if !(0..=MAX_PAGE_OFFSET).contains(&o) {
                return Err(AppError::Validation(format!(
                    "offset must be between 0 and {MAX_PAGE_OFFSET}"
                )));
            }
        }
        Ok(())
    }

    /// The offset, 0 when not given. Call after [`Page::validate`].
    pub(crate) fn offset_or_zero(&self) -> i64 {
        self.offset.unwrap_or(0)
    }
}

/// A JSON array response that is already one page, with `X-Total-Count` set to `total`.
pub(crate) fn counted_json<T: serde::Serialize>(items: Vec<T>, total: i64) -> axum::response::Response {
    use axum::response::IntoResponse;
    ([("x-total-count", total.to_string())], Json(json!(items))).into_response()
}

pub(crate) fn csv_field(v: &Value, key: &str) -> String {
    let s = v.get(key).and_then(|x| x.as_str()).unwrap_or("");
    // Neutralize CSV formula injection: a cell starting with =/+/-/@ can be interpreted as a
    // formula by spreadsheet apps (Excel/Sheets) when this export is opened.
    let needs_guard = matches!(s.as_bytes().first(), Some(b'=' | b'+' | b'-' | b'@'));
    let guarded = if needs_guard {
        format!("'{s}")
    } else {
        s.to_string()
    };
    format!("\"{}\"", guarded.replace('"', "\"\""))
}

/// Validate `name` as a Kubernetes-safe RFC 1123 name — lowercase alphanumeric and `-`/`.` only,
/// each `.`-separated label must start and end with an alphanumeric character, max 253 chars.
/// Without this, a name like `RT-Upper_Invalid!!` (uppercase, underscore, `!`) sails through
/// Atlas's own validation with a `202 Accepted` and only fails minutes later, deep in a PVC/OBC
/// create call, surfacing a raw Kubernetes API error straight to the operator instead of a clean
/// upfront `400`.
pub(crate) fn validate_k8s_name(name: &str) -> Result<(), AppError> {
    let valid_label = |s: &str| {
        !s.is_empty()
            && s.len() <= 63
            && s.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            && s.chars().next().is_some_and(|c| c.is_ascii_alphanumeric())
            && s.chars().last().is_some_and(|c| c.is_ascii_alphanumeric())
    };
    if name.len() > 253 || !name.split('.').all(valid_label) {
        return Err(AppError::Validation(format!(
            "name {name:?} must be a valid Kubernetes resource name: lowercase alphanumeric \
             characters, '-', or '.', and must start and end with an alphanumeric character"
        )));
    }
    Ok(())
}

pub(crate) fn ceph_default_caps(t: BackendType) -> Capabilities {
    match t {
        BackendType::Ceph => Capabilities {
            block: true,
            file: true,
            object: true,
            snapshots: true,
            clone: true,
            expansion: true,
            replication: true,
        },
        // NFS, ZFS and macOS only implement the read methods (write methods stay NotImplemented)
        // and classify volumes as filesystems. WEKA's driver also creates and deletes filesystems,
        // but the gateway volume routes do not call them, so the catalog still only advertises
        // `file`. `Capabilities::default()` (all false, including `file`) was reporting a live
        // backend as supporting nothing at all.
        BackendType::Nfs | BackendType::Zfs | BackendType::Weka | BackendType::Macos => {
            Capabilities {
                file: true,
                ..Capabilities::default()
            }
        }
        // atlas-driver-san / atlas-driver-cloudblock classify volumes as VolumeKind::Block.
        // Both are discover-only today (write methods stay the trait default), but expansion is
        // advertised so a later resize path has a capability bit to gate on.
        BackendType::San | BackendType::CloudBlock => Capabilities {
            block: true,
            expansion: true,
            ..Capabilities::default()
        },
        // The Longhorn driver creates, deletes and expands Volume CRs, clones a snapshot into a
        // Volume (`dataSource: snap://`), and creates Backup CRs. Gateway volume routes still
        // provision a PVC, so this catalog stays block-only.
        BackendType::Longhorn => Capabilities {
            block: true,
            ..Capabilities::default()
        },
        // atlas-driver-rustfs only implements discover/health/list_pools/list_volumes/metrics
        // (read-only) and classifies its volumes as VolumeKind::Object.
        BackendType::Rustfs => Capabilities {
            object: true,
            ..Capabilities::default()
        },
        // atlas-driver-native: block volumes (resizable) and filesystems, both with snapshots
        // and clones.
        BackendType::Native => Capabilities {
            block: true,
            file: true,
            snapshots: true,
            clone: true,
            expansion: true,
            ..Capabilities::default()
        },
        _ => Capabilities::default(),
    }
}

#[cfg(test)]
mod page_tests {
    use super::*;

    fn pg(limit: Option<i64>, offset: Option<i64>) -> Page {
        Page { limit, offset }
    }

    #[test]
    fn in_range_values_are_accepted() {
        assert!(pg(None, None).validate().is_ok());
        assert!(pg(Some(1), Some(0)).validate().is_ok());
        assert!(pg(Some(MAX_PAGE_LIMIT), Some(MAX_PAGE_OFFSET)).validate().is_ok());
        assert_eq!(pg(None, None).offset_or_zero(), 0);
        assert_eq!(pg(None, Some(7)).offset_or_zero(), 7);
    }

    #[test]
    fn bad_values_are_rejected() {
        assert!(pg(Some(0), None).validate().is_err());
        assert!(pg(Some(1001), None).validate().is_err());
        assert!(pg(None, Some(-1)).validate().is_err());
        assert!(pg(None, Some(MAX_PAGE_OFFSET + 1)).validate().is_err());
        assert!(pg(None, Some(i64::MAX)).validate().is_err());
    }
}
