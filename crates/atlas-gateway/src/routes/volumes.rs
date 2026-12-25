// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use atlas_api_types::{
    CloneSnapshotRequest, CreateSnapshotRequest, CreateVolumeRequest, DeleteSnapshotRequest,
    DeleteVolumeRequest, ExpandVolumeRequest, Owner, Placement,
};
use atlas_common::{ids, AppError, AppResult};
use atlas_driver_core::{DriverError, StorageDriver};
use atlas_jobs::{JobSpec, OwnerRef};

use super::util::{
    accepted, admit_capacity, check_pvc_namespace, enqueue_claimed, validate_k8s_name,
    validate_volume_size, volume_create_key, CEPH_BACKEND_ID,
};
use crate::auth::Actor;
use crate::startup::{LONGHORN_BACKEND_ID, NATIVE_BACKEND_ID};
use crate::state::AppState;

// ---- snapshots (read) ----

/// `GET /snapshots[?limit=&offset=]` — `X-Total-Count` carries the unsliced size.
pub(crate) async fn list_snapshots(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(page): Query<super::util::Page>,
) -> AppResult<Response> {
    page.validate()?;
    let (snaps, total) = atlas_inventory::snapshots::list_snapshots_page(
        &s.pool,
        None,
        crate::auth::tenant_scope(s.config.auth_required, &actor),
        page.limit,
        page.offset_or_zero(),
    )
    .await?;
    Ok(super::util::counted_json(snaps, total))
}

/// `POST /volumes` — create a PVC as an async job (Ceph by default, Longhorn when selected).
pub(crate) async fn create_volume(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<CreateVolumeRequest>,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    // A tenant-scoped operator must not create a volume attributed to (and billed against the
    // quota of) a DIFFERENT tenant by simply naming it in the request body — `tenant_id` here is
    // caller-supplied, unlike the read/single-resource paths where it's looked up from inventory.
    if let Some(scope) = crate::auth::tenant_scope(s.config.auth_required, &actor) {
        if body.tenant_id != scope {
            return Err(AppError::Forbidden(format!(
                "actor '{}' may only create volumes for tenant '{scope}'",
                actor.id
            )));
        }
    }
    if body.name.trim().is_empty() {
        return Err(AppError::Validation("name is required".into()));
    }
    validate_k8s_name(&body.name)?;
    validate_volume_size("size_bytes", body.size_bytes)?;

    if body
        .kubernetes
        .as_ref()
        .and_then(|k| k.backend_id.as_deref())
        == Some(NATIVE_BACKEND_ID)
    {
        return create_native_volume(&s, &actor, body).await;
    }

    let k8s_opts = body.kubernetes.clone();
    let namespace = k8s_opts
        .as_ref()
        .and_then(|k| k.namespace.clone())
        .unwrap_or_else(|| "default".into());
    check_pvc_namespace(
        &s,
        crate::auth::tenant_scope(s.config.auth_required, &actor),
        &namespace,
    )?;
    let sc_override = k8s_opts.as_ref().and_then(|k| k.storage_class.clone());
    // Per-tenant policy override (PDF §14): unless the request pins an explicit StorageClass, a
    // tenant's override for this intent wins over the built-in catalog — and, since
    // `PUT /tenants/{id}/policies/{intent}` isn't restricted to the built-in catalog, this can
    // resolve an `intent` that `atlas_policy::resolve` doesn't recognize at all.
    let tenant_override = if sc_override.is_none() {
        match body.policy.as_deref() {
            Some(intent) => {
                atlas_inventory::tenants::get_policy(&s.pool, &body.tenant_id, intent).await?
            }
            None => None,
        }
    } else {
        None
    };
    let mut placement =
        match atlas_policy::resolve(body.policy.as_deref(), body.kind, sc_override.as_deref()) {
            Ok(p) => p,
            // Unrecognized by the built-in catalog, but the tenant has its own override for this
            // intent — the fields below get overwritten from `tenant_override` immediately after.
            Err(_) if tenant_override.is_some() => Placement {
                intent: body.policy.clone().unwrap_or_default(),
                storage_class: String::new(),
                access_mode: String::new(),
                volume_mode: String::new(),
                kind: body.kind,
            },
            Err(e) => return Err(AppError::Validation(e)),
        };
    if let Some(tp) = tenant_override {
        placement.storage_class = tp.storage_class;
        placement.access_mode = tp.access_mode;
        placement.volume_mode = tp.volume_mode;
        // `tenant_policies` has no `kind` column, so `placement.kind` (already set from the
        // built-in policy's kind, or the request's kind if the intent isn't a known built-in) is
        // the best available signal here — still correct for the common case of a tenant
        // overriding just the StorageClass for an existing named intent.
    }
    let backend_id = k8s_opts
        .as_ref()
        .and_then(|k| k.backend_id.as_deref())
        .unwrap_or(CEPH_BACKEND_ID);
    if backend_id != CEPH_BACKEND_ID {
        if backend_id != LONGHORN_BACKEND_ID || s.driver_for(backend_id).is_none() {
            return Err(AppError::Validation(format!(
                "backend {backend_id} is not available for PVC provisioning"
            )));
        }
        let k8s = s
            .k8s
            .as_ref()
            .ok_or_else(|| AppError::Unavailable("Kubernetes unavailable".into()))?;
        let classes = k8s
            .list_storage_classes()
            .await
            .map_err(|e| AppError::Unavailable(e.to_string()))?;
        if !classes
            .iter()
            .any(|sc| sc.name == placement.storage_class && sc.provisioner == "driver.longhorn.io")
        {
            return Err(AppError::Validation(format!(
                "storage class {} must use driver.longhorn.io for backend {backend_id}",
                placement.storage_class
            )));
        }
    }
    if atlas_inventory::is_backend_cordoned(&s.pool, backend_id).await? {
        return Err(AppError::Unavailable(format!(
            "backend {backend_id} is cordoned for maintenance"
        )));
    }
    let access_modes = k8s_opts
        .as_ref()
        .map(|k| k.access_modes.clone())
        .filter(|m| !m.is_empty());
    let access_mode = access_modes
        .and_then(|m| m.into_iter().next())
        .unwrap_or_else(|| placement.access_mode.clone());
    let volume_mode = k8s_opts
        .as_ref()
        .and_then(|k| k.volume_mode.clone())
        .unwrap_or_else(|| placement.volume_mode.clone());

    let volume_id = ids::volume_id();
    let job_id = ids::job_id();
    let owner = body.owner.clone().map(|o| OwnerRef {
        product: o.product,
        resource_type: o.resource_type,
        resource_id: o.resource_id,
        role: o.role,
    });
    // Idempotency: a repeat of the same create returns the same job (PDF §17.4). Looked up before
    // admission, so that a retry is not refused for the capacity the original already holds.
    let idem = volume_create_key(
        &body.tenant_id,
        backend_id,
        &namespace,
        &body.name,
        body.size_bytes,
        &placement.storage_class,
    );
    let created = |job: &atlas_api_types::JobRecord, volume_id: &str| {
        accepted(
            job,
            json!({ "volume_id": volume_id, "storage_class": placement.storage_class,
                    "namespace": namespace, "pvc": body.name }),
        )
    };
    if let Some(job) = atlas_inventory::jobs::find_by_idempotency(&s.pool, &idem).await? {
        let original = requested_volume_id(&s.pool, &job.id).await?;
        return Ok(created(&job, &original));
    }
    // Tenant quota admission (PDF §14): reject a create that would exceed the tenant's limits.
    admit_capacity(
        &s.pool,
        &body.tenant_id,
        &job_id,
        &volume_id,
        body.size_bytes,
    )
    .await?;

    let spec = JobSpec::VolumeCreate {
        volume_id: volume_id.clone(),
        backend_id: backend_id.into(),
        name: body.name.clone(),
        namespace: namespace.clone(),
        storage_class: placement.storage_class.clone(),
        access_mode,
        volume_mode,
        size_bytes: body.size_bytes,
        // Use the *resolved* kind, not the raw request's — a named policy (e.g. `shared`) always
        // implies a specific kind (CephFS/`Filesystem`) regardless of what the client passed or
        // defaulted to; trusting `body.kind` here mis-tags the volume and it gets silently pruned
        // by discovery on drivers that only enumerate one storage kind.
        kind: format!("{:?}", placement.kind).to_lowercase(),
        policy: Some(placement.intent.clone()),
        owner,
    };

    let job = enqueue_claimed(&s, &job_id, &body.tenant_id, &actor.id, spec, Some(&idem)).await?;
    // Lost a race with an identical request: answer with that request's volume.
    if job.id != job_id {
        let original = requested_volume_id(&s.pool, &job.id).await?;
        return Ok(created(&job, &original));
    }

    let _ = atlas_inventory::audit::record(
        &s.pool,
        Some(&body.tenant_id),
        &actor.id,
        "volume.create.requested",
        "volume",
        &volume_id,
        "accepted",
        Some(json!({ "name": body.name, "policy": placement.intent, "storage_class": placement.storage_class })),
        None,
    )
    .await;

    Ok(created(&job, &volume_id))
}

/// The volume id a `volume.create` job was asked to make.
async fn requested_volume_id(pool: &sqlx::AnyPool, job_id: &str) -> AppResult<String> {
    atlas_inventory::jobs::request(pool, job_id).await?["volume_id"]
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| AppError::Internal(format!("job {job_id} has no volume id")))
}

/// The atlas-native driver when `volume_id` lives on that backend.
pub(super) async fn native_driver_for_volume(
    s: &AppState,
    volume_id: &str,
) -> AppResult<Option<std::sync::Arc<dyn StorageDriver>>> {
    if atlas_inventory::volume_backend_id(&s.pool, volume_id)
        .await?
        .as_deref()
        != Some(NATIVE_BACKEND_ID)
    {
        return Ok(None);
    }
    s.drivers
        .get(NATIVE_BACKEND_ID)
        .map(Some)
        .ok_or_else(|| AppError::Unavailable("the atlas-native driver is not enabled".into()))
}

pub(super) fn driver_error(e: DriverError) -> AppError {
    match e {
        DriverError::Unreachable(m) => AppError::Unavailable(m),
        DriverError::Backend(m) if m.starts_with("not found") => AppError::NotFound(m),
        DriverError::Backend(m) if m.starts_with("invalid") => AppError::Validation(m),
        DriverError::Backend(m) => AppError::Conflict(m),
        e => AppError::Driver(e.to_string()),
    }
}

pub(super) async fn audit(
    s: &AppState,
    tenant: Option<&str>,
    actor: &Actor,
    action: &str,
    kind: &str,
    id: &str,
    detail: Option<Value>,
) {
    let _ = atlas_inventory::audit::record(
        &s.pool,
        tenant,
        &actor.id,
        action,
        kind,
        id,
        "succeeded",
        detail,
        None,
    )
    .await;
}

/// `POST /volumes` on the atlas-native backend: synchronous (no Kubernetes involved).
async fn create_native_volume(
    s: &AppState,
    actor: &Actor,
    body: CreateVolumeRequest,
) -> AppResult<(StatusCode, Json<Value>)> {
    let driver = s.drivers.get(NATIVE_BACKEND_ID).ok_or_else(|| {
        AppError::Validation(format!("backend {NATIVE_BACKEND_ID} is not enabled"))
    })?;
    if atlas_inventory::is_backend_cordoned(&s.pool, NATIVE_BACKEND_ID).await? {
        return Err(AppError::Unavailable(format!(
            "backend {NATIVE_BACKEND_ID} is cordoned for maintenance"
        )));
    }
    let claim = ids::job_id();
    admit_capacity(&s.pool, &body.tenant_id, &claim, &claim, body.size_bytes).await?;
    let made = provision_native_volume(s, driver, &body, &claim).await;
    atlas_inventory::tenants::release_claim(&s.pool, &claim).await?;
    let res = made?;
    audit(
        s,
        Some(&body.tenant_id),
        actor,
        "volume.create",
        "volume",
        &res.volume_id,
        Some(json!({ "name": body.name, "backend_id": NATIVE_BACKEND_ID })),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(
            json!({ "volume_id": res.volume_id, "backend_id": NATIVE_BACKEND_ID,
                     "backend_native_id": res.backend_native_id, "state": "available" }),
        ),
    ))
}

/// Create the volume on the native cluster and record it.
async fn provision_native_volume(
    s: &AppState,
    driver: std::sync::Arc<dyn StorageDriver>,
    body: &CreateVolumeRequest,
    claim: &str,
) -> AppResult<atlas_api_types::CreateVolumeResult> {
    let res = driver
        .create_volume(body.clone())
        .await
        .map_err(driver_error)?;
    let recorded: AppResult<()> = async {
        atlas_inventory::tenants::claim_volume(&s.pool, claim, &res.volume_id).await?;
        let vol = discover_new_volume(s, driver.clone(), &res.volume_id).await?;
        atlas_inventory::upsert_volume(&s.pool, NATIVE_BACKEND_ID, &body.tenant_id, &vol, None)
            .await?;
        if let Some(o) = &body.owner {
            atlas_inventory::insert_binding(
                &s.pool,
                &format!("bind_{}", res.volume_id),
                &body.tenant_id,
                &o.product,
                &o.resource_type,
                &o.resource_id,
                "volume",
                &res.volume_id,
                &o.role,
            )
            .await?;
        }
        Ok(())
    }
    .await;
    match recorded {
        Ok(()) => Ok(res),
        Err(e) => Err(discard_native_volume(s, driver, &res, e).await),
    }
}

/// Run discovery, which records the cluster/pool rows and a just-created volume, and return it.
async fn discover_new_volume(
    s: &AppState,
    driver: std::sync::Arc<dyn StorageDriver>,
    volume_id: &str,
) -> AppResult<atlas_api_types::StorageVolume> {
    atlas_discovery::run_discovery(&s.pool, driver, None, None)
        .await
        .map_err(|e| AppError::Unavailable(format!("discovery after create: {e:#}")))?;
    atlas_inventory::get_volume(&s.pool, volume_id)
        .await?
        .ok_or_else(|| AppError::Internal(format!("{volume_id} missing after discovery")))
}

/// A volume was made on the cluster but could not be recorded for its owner: delete it again, so
/// that it is not left behind unowned. Returns the original error.
async fn discard_native_volume(
    s: &AppState,
    driver: std::sync::Arc<dyn StorageDriver>,
    res: &atlas_api_types::CreateVolumeResult,
    error: AppError,
) -> AppError {
    let volume_id = res.backend_native_id.clone();
    if let Err(e) = driver
        .delete_volume(DeleteVolumeRequest { volume_id })
        .await
    {
        tracing::error!(
            "volume {} was left on the native cluster after a failed create: {e}",
            res.volume_id
        );
        return error;
    }
    if let Err(e) = atlas_inventory::delete_volume_row(&s.pool, &res.volume_id).await {
        tracing::warn!(
            "remove inventory row of failed create {}: {e:#}",
            res.volume_id
        );
    }
    error
}

/// Refuses to delete a volume that has snapshots. The backend keeps a snapshot after its volume is
/// gone, but the snapshot's inventory row goes with the volume's: deleting now would leave one Atlas
/// can neither show, restore nor delete.
pub(crate) async fn refuse_if_snapshots(pool: &sqlx::AnyPool, id: &str) -> AppResult<()> {
    let snapshots = atlas_inventory::snapshots::list_snapshots(pool, Some(id)).await?;
    if snapshots.is_empty() {
        return Ok(());
    }
    let mut names: Vec<&str> = snapshots.iter().take(5).map(|s| s.name.as_str()).collect();
    if snapshots.len() > names.len() {
        names.push("...");
    }
    Err(AppError::Conflict(format!(
        "volume {id} has {} snapshot(s) ({}); delete them first",
        snapshots.len(),
        names.join(", ")
    )))
}

/// `DELETE /volumes/{id}[?confirm=true]` — delete the PVC + inventory row as a job.
/// Safe-by-default (PDF §14 Rule 2): production-class volumes require confirm=true
/// (legacy force=true also accepted — matches the console delete path).
pub(crate) async fn delete_volume(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Query(q): Query<ConfirmParams>,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_ADMIN)?;
    let vol = atlas_inventory::get_volume(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("volume {id}")))?;
    if volume_requires_delete_confirm(&vol) && !q.confirmed() {
        return Err(AppError::Validation(
            "confirm=true is required to delete this volume (production / protected class)".into(),
        ));
    }
    refuse_if_snapshots(&s.pool, &id).await?;
    let resource_tenant = atlas_inventory::volume_tenant(&s.pool, &id).await?;
    if let Some(driver) = native_driver_for_volume(&s, &id).await? {
        let native = vol.backend_native_id.clone().unwrap_or_else(|| id.clone());
        driver
            .delete_volume(DeleteVolumeRequest { volume_id: native })
            .await
            .map_err(driver_error)?;
        atlas_inventory::delete_volume_row(&s.pool, &id).await?;
        audit(
            &s,
            Some(&resource_tenant),
            &actor,
            "volume.delete",
            "volume",
            &id,
            None,
        )
        .await;
        return Ok((
            StatusCode::OK,
            Json(json!({ "volume_id": id, "deleted": true })),
        ));
    }
    let namespace = vol
        .kubernetes_namespace
        .ok_or_else(|| AppError::Validation("volume has no kubernetes namespace".into()))?;
    let pvc_name = vol
        .pvc_name
        .ok_or_else(|| AppError::Validation("volume has no pvc".into()))?;

    let job_id = ids::job_id();
    let spec = JobSpec::VolumeDelete {
        volume_id: id.clone(),
        namespace,
        pvc_name,
    };
    let job = s
        .jobs
        .enqueue(&job_id, &resource_tenant, &actor.id, spec, None)
        .await
        .map_err(AppError::from)?;

    let _ = atlas_inventory::audit::record(
        &s.pool,
        Some(&resource_tenant),
        &actor.id,
        "volume.delete.requested",
        "volume",
        &id,
        "accepted",
        None,
        None,
    )
    .await;
    Ok(accepted(&job, json!({ "volume_id": id })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct ExpandBody {
    new_size_bytes: i64,
}

/// `POST /volumes/{id}/expand`
pub(crate) async fn expand_volume(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<ExpandBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let vol = atlas_inventory::get_volume(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("volume {id}")))?;
    let resource_tenant = atlas_inventory::volume_tenant(&s.pool, &id).await?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &resource_tenant,
        format!("volume {id}"),
    )?;
    if body.new_size_bytes <= vol.size_bytes {
        return Err(AppError::Validation(
            "new_size_bytes must be larger than the current size".into(),
        ));
    }
    validate_volume_size("new_size_bytes", body.new_size_bytes)?;
    if let Some(driver) = native_driver_for_volume(&s, &id).await? {
        let native = vol.backend_native_id.clone().unwrap_or_else(|| id.clone());
        let claim = ids::job_id();
        admit_capacity(&s.pool, &resource_tenant, &claim, &id, body.new_size_bytes).await?;
        let grown: AppResult<()> = async {
            driver
                .expand_volume(ExpandVolumeRequest {
                    volume_id: native,
                    new_size_bytes: body.new_size_bytes,
                })
                .await
                .map_err(driver_error)?;
            atlas_inventory::set_volume_size(&s.pool, &id, body.new_size_bytes).await?;
            Ok(())
        }
        .await;
        atlas_inventory::tenants::release_claim(&s.pool, &claim).await?;
        grown?;
        audit(
            &s,
            Some(&resource_tenant),
            &actor,
            "volume.expand",
            "volume",
            &id,
            Some(json!({ "new_size_bytes": body.new_size_bytes })),
        )
        .await;
        return Ok((
            StatusCode::OK,
            Json(json!({ "volume_id": id, "size_bytes": body.new_size_bytes })),
        ));
    }
    let namespace = vol
        .kubernetes_namespace
        .ok_or_else(|| AppError::Validation("volume has no kubernetes namespace".into()))?;
    let pvc_name = vol
        .pvc_name
        .ok_or_else(|| AppError::Validation("volume has no pvc".into()))?;

    let job_id = ids::job_id();
    let spec = JobSpec::VolumeExpand {
        volume_id: id.clone(),
        namespace,
        pvc_name,
        new_size_bytes: body.new_size_bytes,
    };
    admit_capacity(&s.pool, &resource_tenant, &job_id, &id, body.new_size_bytes).await?;
    let job = enqueue_claimed(&s, &job_id, &resource_tenant, &actor.id, spec, None).await?;
    let _ = atlas_inventory::audit::record(
        &s.pool,
        Some(&resource_tenant),
        &actor.id,
        "volume.expand.requested",
        "volume",
        &id,
        "accepted",
        None,
        Some(json!({ "new_size_bytes": body.new_size_bytes })),
    )
    .await;
    Ok(accepted(
        &job,
        json!({ "volume_id": id, "new_size_bytes": body.new_size_bytes }),
    ))
}

#[derive(Debug, Deserialize)]
pub(crate) struct SnapshotBody {
    name: Option<String>,
    snapshot_class: Option<String>,
    /// When true and a snapshot of this volume already has the same name, return that one (200,
    /// `"existing": true`) instead of creating another. Best effort: the check is a read followed
    /// by a create, and snapshot names are not unique in the catalog, so two concurrent requests
    /// (even on one gateway) can both pass it. Default false keeps the historic behaviour.
    #[serde(default)]
    if_not_exists: bool,
}

/// The response for a snapshot reused by `if_not_exists`.
fn existing_snapshot_response(
    snap: &atlas_api_types::StorageSnapshot,
) -> (StatusCode, Json<Value>) {
    (
        StatusCode::OK,
        Json(json!({
            "snapshot_id": snap.id,
            "volume_id": snap.volume_id,
            "name": snap.name,
            "state": snap.state,
            "existing": true,
        })),
    )
}

impl SnapshotBody {
    /// A named snapshot with no class override and no `if_not_exists` reuse.
    pub(crate) fn named(name: impl Into<String>) -> Self {
        Self {
            name: Some(name.into()),
            snapshot_class: None,
            if_not_exists: false,
        }
    }
}

/// `POST /volumes/{id}/snapshots`
pub(crate) async fn create_snapshot(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<SnapshotBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    snapshot_volume(&s, &actor, id, body).await
}

/// Create a snapshot of `id`. Shared by `POST /volumes/{id}/snapshots` and the advisor's
/// two-person `create_snapshot` confirm.
pub(crate) async fn snapshot_volume(
    s: &AppState,
    actor: &Actor,
    id: String,
    body: SnapshotBody,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, actor, crate::auth::ROLE_OPERATOR)?;
    let vol = atlas_inventory::get_volume(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("volume {id}")))?;
    let resource_tenant = atlas_inventory::volume_tenant(&s.pool, &id).await?;
    crate::auth::require_tenant(
        s.config.auth_required,
        actor,
        &resource_tenant,
        format!("volume {id}"),
    )?;
    if let Some(driver) = native_driver_for_volume(s, &id).await? {
        let name = body
            .name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| format!("{}-snap", vol.name));
        if body.if_not_exists {
            if let Some(snap) =
                atlas_inventory::snapshots::find_by_name(&s.pool, &id, &name).await?
            {
                return Ok(existing_snapshot_response(&snap));
            }
        }
        let native = vol.backend_native_id.clone().unwrap_or_else(|| id.clone());
        let res = driver
            .create_snapshot(CreateSnapshotRequest {
                volume_id: native,
                name: name.clone(),
            })
            .await
            .map_err(driver_error)?;
        atlas_inventory::snapshots::insert_snapshot(
            &s.pool,
            &res.snapshot_id,
            &resource_tenant,
            &id,
            &name,
            Some(&res.backend_native_id),
            "crash",
            "ready",
        )
        .await?;
        audit(
            s,
            Some(&resource_tenant),
            actor,
            "snapshot.create",
            "volume",
            &id,
            Some(json!({ "snapshot_id": res.snapshot_id, "name": name })),
        )
        .await;
        return Ok((
            StatusCode::CREATED,
            Json(
                json!({ "snapshot_id": res.snapshot_id, "volume_id": id, "name": name,
                         "state": "ready" }),
            ),
        ));
    }
    let namespace = vol
        .kubernetes_namespace
        .ok_or_else(|| AppError::Validation("volume has no kubernetes namespace".into()))?;
    let pvc_name = vol
        .pvc_name
        .ok_or_else(|| AppError::Validation("volume has no pvc".into()))?;

    let snapshot_id = ids::snapshot_id();
    let snap_name = body
        .name
        .unwrap_or_else(|| format!("{}-{}", vol.name, &snapshot_id[5..]));
    if body.if_not_exists {
        // The row of a snapshot still being created by its job does not exist yet, so a request
        // that races a pending create is not caught here.
        if let Some(snap) =
            atlas_inventory::snapshots::find_by_name(&s.pool, &id, &snap_name).await?
        {
            return Ok(existing_snapshot_response(&snap));
        }
    }
    let snapshot_class = body
        .snapshot_class
        .unwrap_or_else(|| "zyvor-rbd-snapclass".into());

    let job_id = ids::job_id();
    let spec = JobSpec::SnapshotCreate {
        snapshot_id: snapshot_id.clone(),
        volume_id: id.clone(),
        name: snap_name.clone(),
        namespace,
        pvc_name,
        snapshot_class,
    };
    let job = s
        .jobs
        .enqueue(&job_id, &resource_tenant, &actor.id, spec, None)
        .await
        .map_err(AppError::from)?;

    let _ = atlas_inventory::audit::record(
        &s.pool,
        Some(&resource_tenant),
        &actor.id,
        "snapshot.create.requested",
        "volume",
        &id,
        "accepted",
        Some(json!({ "snapshot_id": snapshot_id, "name": snap_name })),
        None,
    )
    .await;
    Ok(accepted(
        &job,
        json!({ "snapshot_id": snapshot_id, "volume_id": id, "name": snap_name }),
    ))
}

#[derive(Debug, Deserialize)]
pub(crate) struct ForceParams {
    #[serde(default)]
    pub(crate) force: bool,
}

/// Explicit destructive confirm for volume delete (PDF §14 Rule 2).
#[derive(Debug, Deserialize, Default)]
pub(crate) struct ConfirmParams {
    #[serde(default)]
    pub(crate) confirm: bool,
    /// Legacy alias used by the console (`?force=true`).
    #[serde(default)]
    pub(crate) force: bool,
}

impl ConfirmParams {
    pub(crate) fn confirmed(&self) -> bool {
        self.confirm || self.force
    }
}

fn volume_requires_delete_confirm(vol: &atlas_api_types::StorageVolume) -> bool {
    let sc = vol
        .storage_class_name
        .as_deref()
        .unwrap_or("")
        .to_ascii_lowercase();
    // Production / protected classes (zyvor-rbd-prod, *-production*, etc.).
    sc.contains("prod") || sc.contains("production") || sc.contains("database")
}

/// `DELETE /snapshots/{id}[?force=true]` — blocked if the snapshot has dependent clones (PDF §8.3).
pub(crate) async fn delete_snapshot(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Query(q): Query<ForceParams>,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    // Force-deleting past the dependency guard is an admin action.
    if q.force {
        crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_ADMIN)?;
    }
    let snap = atlas_inventory::snapshots::get_snapshot(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("snapshot {id}")))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &snap.tenant_id,
        format!("snapshot {id}"),
    )?;

    // What a reviewer sees and publishes must stay; discard the workspace to get rid of it.
    if atlas_inventory::submissions::seals_pending(&s.pool, &id).await? {
        return Err(AppError::Conflict(format!(
            "snapshot {id} is the sealed snapshot of a workspace submission that is still open"
        )));
    }

    // Safe-by-default: refuse to delete a snapshot that still has clones/restores derived from it.
    let deps = atlas_inventory::count_snapshot_dependents(&s.pool, &id).await?;
    if deps > 0 && !q.force {
        return Err(AppError::Conflict(format!(
            "snapshot {id} has {deps} dependent volume(s); delete them first or pass ?force=true"
        )));
    }

    if let Some(driver) = native_driver_for_volume(&s, &snap.volume_id).await? {
        let native = snap.backend_native_id.clone().unwrap_or_else(|| id.clone());
        driver
            .delete_snapshot(DeleteSnapshotRequest {
                snapshot_id: native,
            })
            .await
            .map_err(driver_error)?;
        atlas_inventory::snapshots::delete_snapshot_row(&s.pool, &id).await?;
        audit(
            &s,
            Some(&snap.tenant_id),
            &actor,
            "snapshot.delete",
            "snapshot",
            &id,
            None,
        )
        .await;
        return Ok((
            StatusCode::OK,
            Json(json!({ "snapshot_id": id, "deleted": true })),
        ));
    }
    // The VolumeSnapshot lives in the source volume's namespace.
    let vol = atlas_inventory::get_volume(&s.pool, &snap.volume_id).await?;
    let namespace = vol
        .and_then(|v| v.kubernetes_namespace)
        .unwrap_or_else(|| "default".into());

    let job_id = ids::job_id();
    let spec = JobSpec::SnapshotDelete {
        snapshot_id: id.clone(),
        namespace,
        name: snap.name,
    };
    let job = s
        .jobs
        .enqueue(&job_id, &snap.tenant_id, &actor.id, spec, None)
        .await
        .map_err(AppError::from)?;
    Ok(accepted(
        &job,
        json!({ "snapshot_id": id, "forced": q.force }),
    ))
}

/// Remember a snapshot's lock expiry in the catalog (`locked_until` on the snapshot API). The lock
/// itself is already set on the backend, so a failure here is logged, not returned: the snapshot
/// stays locked and the API just does not show the expiry until the next lock call.
pub(crate) async fn record_locked_until(s: &AppState, snapshot_id: &str, until_unix: u64) {
    let until = i64::try_from(until_unix).unwrap_or(i64::MAX);
    if let Err(e) = atlas_inventory::snapshots::set_locked_until(&s.pool, snapshot_id, until).await
    {
        tracing::warn!(snapshot_id, error = %e, "could not record snapshot lock expiry");
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct LockBody {
    retain_secs: u64,
}

/// Longest retention one call may set (10 years): a lock is irreversible, so it is bounded.
const MAX_LOCK_SECS: u64 = 10 * 365 * 24 * 3600;

/// `POST /snapshots/{id}/lock {retain_secs}` — retention-lock (WORM) a snapshot (admin). Delete is
/// refused until the lock expires; it can be extended later, never shortened. atlas-native only.
pub(crate) async fn lock_snapshot(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<LockBody>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_ADMIN)?;
    if body.retain_secs == 0 || body.retain_secs > MAX_LOCK_SECS {
        return Err(AppError::Validation(format!(
            "retain_secs must be between 1 and {MAX_LOCK_SECS}"
        )));
    }
    let snap = atlas_inventory::snapshots::get_snapshot(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("snapshot {id}")))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &snap.tenant_id,
        format!("snapshot {id}"),
    )?;
    let driver = native_driver_for_volume(&s, &snap.volume_id)
        .await?
        .ok_or_else(|| {
            AppError::Validation("snapshot locking is only supported on atlas-native".into())
        })?;
    let native = snap.backend_native_id.clone().unwrap_or_else(|| id.clone());
    let until = driver
        .lock_snapshot(&native, body.retain_secs)
        .await
        .map_err(driver_error)?;
    record_locked_until(&s, &id, until).await;
    audit(
        &s,
        Some(&snap.tenant_id),
        &actor,
        "snapshot.lock",
        "snapshot",
        &id,
        Some(json!({ "retain_secs": body.retain_secs, "retain_until_unix": until })),
    )
    .await;
    Ok(Json(
        json!({ "snapshot_id": id, "retain_until_unix": until }),
    ))
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

pub(super) fn proposal_error(e: atlas_inventory::proposals::ConfirmError) -> AppError {
    use atlas_inventory::proposals::ConfirmError;
    match e {
        ConfirmError::NotFound => AppError::NotFound("proposal not found".into()),
        ConfirmError::Expired => AppError::Conflict("proposal has expired".into()),
        ConfirmError::SameActor => {
            AppError::Forbidden("a different person must confirm this proposal".into())
        }
        ConfirmError::NotPending => AppError::Conflict("proposal is not pending".into()),
        ConfirmError::Db(err) => AppError::Internal(err.to_string()),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct UnlockProposeBody {
    reason: String,
}

/// `POST /snapshots/{id}/unlock/propose` — first admin asks to clear a retention lock. Nothing is
/// unlocked until a different admin confirms.
pub(crate) async fn propose_unlock_snapshot(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<UnlockProposeBody>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_ADMIN)?;
    let reason = body.reason.trim();
    if reason.is_empty() || reason.chars().count() > 512 {
        return Err(AppError::Validation(
            "reason is required and must be at most 512 characters".into(),
        ));
    }
    let snap = atlas_inventory::snapshots::get_snapshot(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("snapshot {id}")))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &snap.tenant_id,
        format!("snapshot {id}"),
    )?;
    if native_driver_for_volume(&s, &snap.volume_id)
        .await?
        .is_none()
    {
        return Err(AppError::Validation(
            "snapshot unlocking is only supported on atlas-native".into(),
        ));
    }
    let proposal_id = ids::proposal_id();
    let expires_unix = unix_now().saturating_add(atlas_inventory::proposals::TTL_SECS);
    atlas_inventory::proposals::insert(
        &s.pool,
        &proposal_id,
        atlas_inventory::proposals::KIND_UNLOCK,
        &id,
        &snap.tenant_id,
        &actor.id,
        reason,
        expires_unix,
    )
    .await?;
    audit(
        &s,
        Some(&snap.tenant_id),
        &actor,
        "snapshot.unlock.proposed",
        "snapshot",
        &id,
        Some(json!({ "proposal_id": proposal_id, "reason": reason, "expires_unix": expires_unix })),
    )
    .await;
    Ok(Json(json!({
        "proposal_id": proposal_id,
        "snapshot_id": id,
        "expires_unix": expires_unix,
        "state": "pending",
    })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct UnlockConfirmBody {
    proposal_id: String,
}

/// `POST /snapshots/{id}/unlock/confirm` — a second admin clears the retention lock.
pub(crate) async fn confirm_unlock_snapshot(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<UnlockConfirmBody>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_ADMIN)?;
    let snap = atlas_inventory::snapshots::get_snapshot(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("snapshot {id}")))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &snap.tenant_id,
        format!("snapshot {id}"),
    )?;
    let driver = native_driver_for_volume(&s, &snap.volume_id)
        .await?
        .ok_or_else(|| {
            AppError::Validation("snapshot unlocking is only supported on atlas-native".into())
        })?;
    atlas_inventory::proposals::begin_confirm(
        &s.pool,
        &body.proposal_id,
        atlas_inventory::proposals::KIND_UNLOCK,
        &id,
        &actor.id,
        unix_now(),
    )
    .await
    .map_err(proposal_error)?;
    let native = snap.backend_native_id.clone().unwrap_or_else(|| id.clone());
    if let Err(e) = driver.unlock_snapshot(&native).await {
        let _ = atlas_inventory::proposals::abort(&s.pool, &body.proposal_id).await;
        return Err(driver_error(e));
    }
    atlas_inventory::proposals::finish(&s.pool, &body.proposal_id).await?;
    let _ = atlas_inventory::snapshots::clear_locked_until(&s.pool, &id).await;
    audit(
        &s,
        Some(&snap.tenant_id),
        &actor,
        "snapshot.unlock",
        "snapshot",
        &id,
        Some(json!({ "proposal_id": body.proposal_id })),
    )
    .await;
    Ok(Json(json!({
        "snapshot_id": id,
        "unlocked": true,
        "proposal_id": body.proposal_id,
    })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct CloneBody {
    /// New volume/PVC name (required for clone; optional for restore).
    name: Option<String>,
    namespace: Option<String>,
    storage_class: Option<String>,
    size_bytes: Option<i64>,
    #[serde(default)]
    owner: Option<Owner>,
}

/// `POST /snapshots/{id}/clone` — provision a new independent volume from a snapshot (PDF §8.3).
pub(crate) async fn clone_snapshot(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<CloneBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    let name = body
        .name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .ok_or_else(|| AppError::Validation("name is required for clone".into()))?;
    enqueue_clone(&s, &actor, &id, "clone", name, body).await
}

/// `POST /snapshots/{id}/restore` — provision a point-in-time copy of the source volume (PDF §8.3).
pub(crate) async fn restore_snapshot(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<CloneBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    // Default restore name derives from the snapshot id when not supplied. `id` is client-supplied
    // (URL path), so strip the "snap_" prefix defensively instead of slicing — a short/malformed id
    // would otherwise panic before the not-found check below runs.
    let name = body
        .name
        .clone()
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| format!("restore-{}", id.strip_prefix("snap_").unwrap_or(&id)));
    enqueue_clone(&s, &actor, &id, "restore", name, body).await
}

pub(crate) async fn enqueue_clone(
    s: &AppState,
    actor: &Actor,
    snapshot_id: &str,
    mode: &str,
    new_name: String,
    body: CloneBody,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, actor, crate::auth::ROLE_OPERATOR)?;
    let snap = atlas_inventory::snapshots::get_snapshot(&s.pool, snapshot_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("snapshot {snapshot_id}")))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        actor,
        &snap.tenant_id,
        format!("snapshot {snapshot_id}"),
    )?;
    // Defaults come from the source volume.
    let src = atlas_inventory::get_volume(&s.pool, &snap.volume_id).await?;
    let requested_namespace = body.namespace.clone();
    let namespace = body
        .namespace
        .or_else(|| src.as_ref().and_then(|v| v.kubernetes_namespace.clone()))
        .unwrap_or_else(|| "default".into());
    let storage_class = body
        .storage_class
        .or_else(|| src.as_ref().and_then(|v| v.storage_class_name.clone()))
        .unwrap_or_else(|| atlas_policy::DEFAULT_BLOCK_SC.to_string());
    let size_bytes = body
        .size_bytes
        .or_else(|| src.as_ref().map(|v| v.size_bytes))
        .ok_or_else(|| {
            AppError::Validation("size_bytes is required (source volume unknown)".into())
        })?;
    // An atlas-native filesystem has no size limit; its size is the bytes in it, possibly 0.
    let unsized_source = src
        .as_ref()
        .is_some_and(|v| v.kind == atlas_api_types::VolumeKind::Filesystem)
        && atlas_inventory::volume_backend_id(&s.pool, &snap.volume_id)
            .await?
            .as_deref()
            == Some(NATIVE_BACKEND_ID);
    if size_bytes < 0 || (size_bytes == 0 && !unsized_source) {
        return Err(AppError::Validation("size_bytes must be > 0".into()));
    }

    if size_bytes > 0 {
        validate_volume_size("size_bytes", size_bytes)?;
    }

    // Tenant quota admission (PDF §14): a clone/restore provisions a new volume just like
    // `POST /volumes` does, so it must be admission-checked the same way.
    if let Some(driver) = native_driver_for_volume(s, &snap.volume_id).await? {
        let claim = ids::job_id();
        admit_capacity(&s.pool, &snap.tenant_id, &claim, &claim, size_bytes).await?;
        let cloned = clone_native_snapshot(
            s, actor, driver, &snap, mode, new_name, size_bytes, body.owner, &claim,
        )
        .await;
        atlas_inventory::tenants::release_claim(&s.pool, &claim).await?;
        return cloned;
    }

    // A PVC data source is local to its namespace: a PVC elsewhere naming this snapshot would be
    // populated from whatever VolumeSnapshot of the same name lives there, perhaps another
    // tenant's.
    let source_namespace = src.as_ref().and_then(|v| v.kubernetes_namespace.as_deref());
    match source_namespace {
        Some(source) if requested_namespace.as_deref().is_some_and(|n| n != source) => {
            return Err(AppError::Validation(format!(
                "a snapshot can only be cloned within its volume's namespace '{source}'"
            )));
        }
        Some(_) => {}
        None => check_pvc_namespace(
            s,
            crate::auth::tenant_scope(s.config.auth_required, actor),
            &namespace,
        )?,
    }

    let new_volume_id = ids::volume_id();
    let job_id = ids::job_id();
    let owner = body.owner.map(|o| OwnerRef {
        product: o.product,
        resource_type: o.resource_type,
        resource_id: o.resource_id,
        role: o.role,
    });

    let spec = JobSpec::SnapshotClone {
        mode: mode.into(),
        new_volume_id: new_volume_id.clone(),
        backend_id: CEPH_BACKEND_ID.into(),
        snapshot_id: snapshot_id.to_string(),
        snapshot_k8s_name: snap.name.clone(),
        new_name: new_name.clone(),
        namespace: namespace.clone(),
        storage_class: storage_class.clone(),
        size_bytes,
        access_mode: "ReadWriteOnce".into(),
        volume_mode: "Filesystem".into(),
        owner,
    };
    admit_capacity(
        &s.pool,
        &snap.tenant_id,
        &job_id,
        &new_volume_id,
        size_bytes,
    )
    .await?;
    let job = enqueue_claimed(s, &job_id, &snap.tenant_id, &actor.id, spec, None).await?;

    let _ = atlas_inventory::audit::record(
        &s.pool,
        Some(&snap.tenant_id),
        &actor.id,
        &format!("snapshot.{mode}.requested"),
        "snapshot",
        snapshot_id,
        "accepted",
        Some(json!({ "new_volume_id": new_volume_id, "new_name": new_name })),
        None,
    )
    .await;

    Ok(accepted(
        &job,
        json!({ "volume_id": new_volume_id, "from_snapshot": snapshot_id,
                "mode": mode, "namespace": namespace, "pvc": new_name,
                "storage_class": storage_class }),
    ))
}

/// Clone/restore on the atlas-native backend: a new volume sharing the snapshot's extents,
/// created synchronously.
#[allow(clippy::too_many_arguments)]
async fn clone_native_snapshot(
    s: &AppState,
    actor: &Actor,
    driver: std::sync::Arc<dyn StorageDriver>,
    snap: &atlas_api_types::StorageSnapshot,
    mode: &str,
    new_name: String,
    size_bytes: i64,
    owner: Option<Owner>,
    claim: &str,
) -> AppResult<(StatusCode, Json<Value>)> {
    let native = snap
        .backend_native_id
        .clone()
        .unwrap_or_else(|| snap.id.clone());
    let res = driver
        .clone_snapshot(CloneSnapshotRequest {
            snapshot_id: native,
            new_volume_name: new_name.clone(),
            size_bytes: Some(size_bytes),
        })
        .await
        .map_err(driver_error)?;
    let recorded: AppResult<atlas_api_types::StorageVolume> = async {
        atlas_inventory::tenants::claim_volume(&s.pool, claim, &res.volume_id).await?;
        let vol = discover_new_volume(s, driver.clone(), &res.volume_id).await?;
        atlas_inventory::upsert_volume(&s.pool, NATIVE_BACKEND_ID, &snap.tenant_id, &vol, None)
            .await?;
        atlas_inventory::set_volume_source_snapshot(&s.pool, &res.volume_id, &snap.id).await?;
        if let Some(o) = &owner {
            atlas_inventory::insert_binding(
                &s.pool,
                &format!("bind_{}", res.volume_id),
                &snap.tenant_id,
                &o.product,
                &o.resource_type,
                &o.resource_id,
                "volume",
                &res.volume_id,
                &o.role,
            )
            .await?;
        }
        Ok(vol)
    }
    .await;
    let vol = match recorded {
        Ok(v) => v,
        Err(e) => return Err(discard_native_volume(s, driver, &res, e).await),
    };
    audit(
        s,
        Some(&snap.tenant_id),
        actor,
        &format!("snapshot.{mode}"),
        "snapshot",
        &snap.id,
        Some(json!({ "new_volume_id": res.volume_id, "new_name": new_name })),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(
            json!({ "volume_id": res.volume_id, "from_snapshot": snap.id, "mode": mode,
                     "backend_id": NATIVE_BACKEND_ID, "name": new_name,
                     "size_bytes": vol.size_bytes, "state": "available" }),
        ),
    ))
}

/// Largest block read or write the gateway proxies in one request.
pub(crate) const MAX_VOLUME_IO_BYTES: usize = 4 << 20;

#[derive(Debug, Deserialize)]
pub(crate) struct VolumeIoParams {
    offset: u64,
    len: Option<u64>,
}

/// The native driver and native id for block I/O on `id`, after the role and tenant checks.
pub(super) async fn volume_for_io(
    s: &AppState,
    actor: &Actor,
    id: &str,
) -> AppResult<(std::sync::Arc<dyn StorageDriver>, String)> {
    crate::auth::require_role(s.config.auth_required, actor, crate::auth::ROLE_OPERATOR)?;
    let vol = atlas_inventory::get_volume(&s.pool, id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("volume {id}")))?;
    let tenant = atlas_inventory::volume_tenant(&s.pool, id).await?;
    crate::auth::require_tenant(
        s.config.auth_required,
        actor,
        &tenant,
        format!("volume {id}"),
    )?;
    let driver = native_driver_for_volume(s, id).await?.ok_or_else(|| {
        AppError::Validation("block data access is only available for atlas-native volumes".into())
    })?;
    Ok((
        driver,
        vol.backend_native_id.unwrap_or_else(|| id.to_string()),
    ))
}

/// `GET /volumes/{id}/data?offset=N&len=M` — raw bytes of an atlas-native volume.
pub(crate) async fn read_volume_data(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Query(q): Query<VolumeIoParams>,
) -> AppResult<Response> {
    let len = q
        .len
        .ok_or_else(|| AppError::Validation("query parameter len is required".into()))?;
    if len > MAX_VOLUME_IO_BYTES as u64 {
        return Err(AppError::Validation(format!(
            "len exceeds {MAX_VOLUME_IO_BYTES} bytes"
        )));
    }
    let (driver, native) = volume_for_io(&s, &actor, &id).await?;
    let data = driver
        .read_volume(&native, q.offset, len)
        .await
        .map_err(driver_error)?;
    Ok(([(header::CONTENT_TYPE, "application/octet-stream")], data).into_response())
}

/// `PUT /volumes/{id}/data?offset=N` — writes the raw body into an atlas-native volume.
pub(crate) async fn write_volume_data(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Query(q): Query<VolumeIoParams>,
    body: Bytes,
) -> AppResult<StatusCode> {
    let (driver, native) = volume_for_io(&s, &actor, &id).await?;
    driver
        .write_volume(&native, q.offset, body.to_vec())
        .await
        .map_err(driver_error)?;
    Ok(StatusCode::NO_CONTENT)
}
