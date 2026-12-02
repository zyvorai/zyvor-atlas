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

/// Slice `items` by `page`; returns the page and the total before slicing. A `limit` outside
/// `1..=1000` or a negative `offset` is a 400 rather than a silent clamp.
pub(crate) fn paginate<T>(items: Vec<T>, page: &Page) -> Result<(Vec<T>, usize), AppError> {
    if let Some(l) = page.limit {
        if !(1..=MAX_PAGE_LIMIT).contains(&l) {
            return Err(AppError::Validation(format!(
                "limit must be between 1 and {MAX_PAGE_LIMIT}"
            )));
        }
    }
    if page.offset.is_some_and(|o| o < 0) {
        return Err(AppError::Validation("offset must be >= 0".into()));
    }
    let total = items.len();
    let offset = page.offset.unwrap_or(0) as usize;
    let it = items.into_iter().skip(offset);
    let out: Vec<T> = match page.limit {
        Some(l) => it.take(l as usize).collect(),
        None => it.collect(),
    };
    Ok((out, total))
}

/// A JSON array response carrying `X-Total-Count` (the size before `limit`/`offset`).
pub(crate) fn paged_json<T: serde::Serialize>(
    items: Vec<T>,
    page: &Page,
) -> Result<axum::response::Response, AppError> {
    use axum::response::IntoResponse;
    let (out, total) = paginate(items, page)?;
    Ok(([("x-total-count", total.to_string())], Json(json!(out))).into_response())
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
    fn no_params_returns_everything() {
        let (v, t) = paginate(vec![1, 2, 3], &pg(None, None)).unwrap();
        assert_eq!((v, t), (vec![1, 2, 3], 3));
    }

    #[test]
    fn limit_and_offset_slice_and_total_is_unsliced() {
        let (v, t) = paginate((1..=10).collect(), &pg(Some(3), Some(4))).unwrap();
        assert_eq!((v, t), (vec![5, 6, 7], 10));
        let (v, _) = paginate(vec![1, 2], &pg(Some(5), Some(9))).unwrap();
        assert!(v.is_empty());
    }

    #[test]
    fn bad_values_are_rejected() {
        assert!(paginate(vec![1], &pg(Some(0), None)).is_err());
        assert!(paginate(vec![1], &pg(Some(1001), None)).is_err());
        assert!(paginate(vec![1], &pg(None, Some(-1))).is_err());
    }
}
