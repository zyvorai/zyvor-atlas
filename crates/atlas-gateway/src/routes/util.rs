// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

use atlas_api_types::tenancy::{listed_namespaces, RESERVED_NAMESPACES, TENANT_NAMESPACES_ENV};
use atlas_api_types::{BackendType, Capabilities, MAX_VOLUME_BYTES};
use atlas_common::AppError;
use axum::{http::StatusCode, Json};
use serde_json::{json, Value};

use crate::state::AppState;

pub(crate) const CEPH_BACKEND_ID: &str = "bkd_ceph_lab";
pub(crate) const DEFAULT_RBD_POOL: &str = "rbd-nvme-prod";

/// The pool used when a request names none: `ATLAS_CEPH_DEFAULT_RBD_POOL`, for clusters that have
/// no [`DEFAULT_RBD_POOL`].
pub(crate) fn default_rbd_pool() -> String {
    rbd_pool_or_builtin(std::env::var("ATLAS_CEPH_DEFAULT_RBD_POOL").ok())
}

fn rbd_pool_or_builtin(configured: Option<String>) -> String {
    configured
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| DEFAULT_RBD_POOL.into())
}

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
pub(crate) fn counted_json<T: serde::Serialize>(
    items: Vec<T>,
    total: i64,
) -> axum::response::Response {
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

/// Reject a volume size outside `1..=`[`MAX_VOLUME_BYTES`].
pub(crate) fn validate_volume_size(field: &str, bytes: i64) -> Result<(), AppError> {
    if bytes <= 0 {
        return Err(AppError::Validation(format!("{field} must be > 0")));
    }
    if bytes > MAX_VOLUME_BYTES {
        return Err(AppError::Validation(format!(
            "{field} must be at most {MAX_VOLUME_BYTES}"
        )));
    }
    Ok(())
}

/// Whether a tenant may provision into `namespace`. `allowed` is the value of
/// `ATLAS_TENANT_NAMESPACES` (`tenant-a=ns1,ns2;tenant-b=ns3`): a tenant listed there is limited to
/// its namespaces; any tenant is kept out of the reserved ones.
pub(crate) fn tenant_may_use_namespace(
    tenant: &str,
    namespace: &str,
    rook_namespace: &str,
    allowed: Option<&str>,
) -> bool {
    let listed = listed_namespaces(tenant, allowed);
    match listed {
        // An explicit grant wins, including of a reserved namespace.
        Some(l) => l.contains(&namespace),
        None => namespace != rook_namespace && !RESERVED_NAMESPACES.contains(&namespace),
    }
}

/// Validate the namespace of a PVC about to be created, and refuse a tenant-scoped actor one it may
/// not provision into.
/// The tenant an actor is confined to on fleet-wide surfaces (alerts, DR, audit, reports): `None`
/// for admins, with auth off, and for operators of the platform (`global`) tenant.
pub(crate) fn confined_tenant<'a>(s: &AppState, actor: &'a crate::auth::Actor) -> Option<&'a str> {
    crate::auth::tenant_scope(s.config.auth_required, actor).filter(|t| *t != "global")
}

/// The clusters a tenant-confined actor may see: those that hold at least one of its volumes (the
/// rule `GET /fleet` uses). `None` means unconfined (admin, auth off, platform `global` tenant).
pub(crate) async fn visible_cluster_ids(
    s: &AppState,
    actor: &crate::auth::Actor,
) -> Result<Option<std::collections::HashSet<String>>, AppError> {
    let Some(tenant) = confined_tenant(s, actor) else {
        return Ok(None);
    };
    let rows = atlas_inventory::fleet(&s.pool, Some(tenant)).await?;
    Ok(Some(
        rows.iter()
            .filter_map(|r| r["cluster_id"].as_str().map(str::to_string))
            .collect(),
    ))
}

/// 404 unless the actor may see the cluster, so a tenant cannot tell "no such cluster" from "a
/// cluster that holds none of my volumes".
pub(crate) async fn require_cluster_visible(
    s: &AppState,
    actor: &crate::auth::Actor,
    id: &str,
) -> Result<(), AppError> {
    match visible_cluster_ids(s, actor).await? {
        Some(ids) if !ids.contains(id) => Err(AppError::NotFound(format!("cluster {id}"))),
        _ => Ok(()),
    }
}

/// Refuse a tenant's own operators on actions that change shared infrastructure.
pub(crate) fn require_platform(
    s: &AppState,
    actor: &crate::auth::Actor,
    what: &str,
) -> Result<(), AppError> {
    match confined_tenant(s, actor) {
        Some(t) => Err(AppError::Forbidden(format!(
            "tenant '{t}' may not {what}; ask a platform operator"
        ))),
        None => Ok(()),
    }
}

/// 404 unless the actor may see the alert.
pub(crate) async fn require_alert(
    s: &AppState,
    actor: &crate::auth::Actor,
    id: &str,
) -> Result<(), AppError> {
    if atlas_inventory::alerts::visible(&s.pool, id, confined_tenant(s, actor)).await? {
        Ok(())
    } else {
        Err(AppError::NotFound(format!("alert {id}")))
    }
}

pub(crate) fn check_pvc_namespace(
    s: &AppState,
    scope: Option<&str>,
    namespace: &str,
) -> Result<(), AppError> {
    if namespace.contains('.') || namespace.len() > 63 {
        return Err(AppError::Validation(format!(
            "namespace {namespace:?} is not a valid Kubernetes namespace"
        )));
    }
    validate_k8s_name(namespace)?;
    if let Some(tenant) = scope {
        let allowed = std::env::var(TENANT_NAMESPACES_ENV).ok();
        if !tenant_may_use_namespace(
            tenant,
            namespace,
            &s.config.rook_namespace,
            allowed.as_deref(),
        ) {
            return Err(AppError::Forbidden(format!(
                "tenant '{tenant}' may not provision into namespace '{namespace}'"
            )));
        }
    }
    Ok(())
}

/// Admit a create or a grow against `tenant`'s quota, claiming the capacity (see
/// [`atlas_inventory::tenants::admit`]); `409` when it does not fit.
pub(crate) async fn admit_capacity(
    pool: &sqlx::AnyPool,
    tenant: &str,
    claim_id: &str,
    volume_id: &str,
    target_bytes: i64,
) -> Result<(), AppError> {
    use atlas_inventory::tenants::{admit, Claim, QuotaCheck};
    let claim = Claim {
        id: claim_id,
        volume_id,
        target_bytes,
    };
    match admit(pool, tenant, claim).await? {
        QuotaCheck::Ok => Ok(()),
        QuotaCheck::Bytes { limit, would_be } => Err(AppError::Conflict(format!(
            "tenant {tenant} byte quota exceeded: {would_be} > {limit}"
        ))),
        QuotaCheck::Count { limit, current } => Err(AppError::Conflict(format!(
            "tenant {tenant} volume-count quota exceeded: {current} already at limit {limit}"
        ))),
    }
}

/// Enqueue the job a capacity claim was made for (the claim's id is the job id), giving the claim
/// back if no such job came to exist.
pub(crate) async fn enqueue_claimed(
    s: &AppState,
    job_id: &str,
    tenant: &str,
    requested_by: &str,
    spec: atlas_jobs::JobSpec,
    idempotency_key: Option<&str>,
) -> Result<atlas_api_types::JobRecord, AppError> {
    let job = s
        .jobs
        .enqueue(job_id, tenant, requested_by, spec, idempotency_key)
        .await;
    if !matches!(&job, Ok(j) if j.id == job_id) {
        atlas_inventory::tenants::release_claim(&s.pool, job_id).await?;
    }
    job.map_err(AppError::from)
}

/// Idempotency key of a PVC create (PDF §17.4): the same request, for the same object in the same
/// place, returns the same job while that job's work stands.
pub(crate) fn volume_create_key(
    tenant: &str,
    backend_id: &str,
    namespace: &str,
    name: &str,
    size_bytes: i64,
    storage_class: &str,
) -> String {
    atlas_common::ids::stable_id(
        "idem",
        &format!(
            "{tenant}|{backend_id}|{namespace}|{name}|{size_bytes}|{storage_class}|volume.create"
        ),
    )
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
        assert!(pg(Some(MAX_PAGE_LIMIT), Some(MAX_PAGE_OFFSET))
            .validate()
            .is_ok());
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

#[cfg(test)]
mod default_pool_tests {
    use super::*;

    #[test]
    fn unset_or_blank_falls_back_to_the_builtin_pool() {
        assert_eq!(rbd_pool_or_builtin(None), DEFAULT_RBD_POOL);
        assert_eq!(rbd_pool_or_builtin(Some("  ".into())), DEFAULT_RBD_POOL);
        assert_eq!(
            rbd_pool_or_builtin(Some(" replicapool ".into())),
            "replicapool"
        );
    }
}
