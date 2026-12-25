// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Application recovery points: a namespace's manifests plus one CSI VolumeSnapshot per PVC, and a
//! restore into a namespace that does not exist yet (docs/APPLICATION_RECOVERY.md). A point is crash
//! consistent unless the request opts into the administrator's snapshot hooks (`app_hooks`).
//! Secrets are never captured.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use atlas_api_types::tenancy::{listed_namespaces, RESERVED_NAMESPACES, TENANT_NAMESPACES_ENV};
use atlas_common::{AppError, AppResult};
use atlas_driver_k8s::app_recovery::{SnapshotContent, SnapshotProgress};
use atlas_driver_k8s::{K8sDriver, K8sError};
use atlas_inventory::app_recovery::{self as catalog, HookRun, RecoveryPoint};

use super::app_hooks::{self, Target};
use super::util::{check_pvc_namespace, confined_tenant, validate_k8s_name};
use crate::auth::Actor;
use crate::state::AppState;

const DEFAULT_SNAPSHOT_CLASS: &str = "zyvor-rbd-snapclass";
const MAX_PVCS: usize = 64;
const MAX_OBJECTS: usize = 500;
const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
/// How long a create request waits for the snapshots before returning the point as `pending`.
const READY_POLLS: u32 = 15;
const READY_POLL_INTERVAL: Duration = Duration::from_secs(2);
/// How often the frozen application's snapshots are checked.
const CUT_POLL_INTERVAL: Duration = Duration::from_millis(500);
/// A point still `creating` after this was left behind by a stopped gateway.
const CREATING_STALE_SECONDS: i64 = 600;

const CONSISTENCY_NOTE: &str = "crash consistent: no application hooks run, and each volume is \
     snapshotted separately, so there is no single point in time across volumes";
const HOOKED_NOTE: &str = "application hooks ran around the snapshots: every snapshot was taken \
     after the pre hooks succeeded and before the post hooks. How consistent the data is depends on \
     what those hooks do";
const UNUSABLE_NOTE: &str = "the hooked capture did not complete, so this point holds no usable \
     snapshots";

#[derive(Debug, Serialize, Deserialize, Default)]
struct Manifests {
    objects: Vec<Value>,
    pvcs: Vec<Value>,
    namespace_labels: BTreeMap<String, String>,
    skipped: Vec<String>,
    /// Names of the snapshot hooks this point was taken with; empty when none were asked for.
    #[serde(default)]
    hooks: Vec<String>,
}

/// The `consistency` and `consistency_note` a point can honestly claim.
fn consistency(status: &str, hooks: &[String]) -> (&'static str, &'static str) {
    match status {
        _ if hooks.is_empty() => ("crash", CONSISTENCY_NOTE),
        "pending" | "ready" => ("application", HOOKED_NOTE),
        _ => ("none", UNUSABLE_NOTE),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Volume {
    pvc: String,
    snapshot: String,
    /// Set once the snapshot is ready and its content retained.
    content_name: Option<String>,
    driver: Option<String>,
    snapshot_handle: Option<String>,
    source_volume_mode: Option<String>,
}

impl Volume {
    fn content(&self) -> Option<SnapshotContent> {
        Some(SnapshotContent {
            content_name: self.content_name.clone()?,
            driver: self.driver.clone()?,
            snapshot_handle: self.snapshot_handle.clone()?,
            source_volume_mode: self.source_volume_mode.clone(),
        })
    }
}

fn internal(e: impl std::fmt::Display) -> AppError {
    AppError::Internal(e.to_string())
}

pub(super) fn kube_error(e: K8sError) -> AppError {
    match e {
        K8sError::NotFound(what) => AppError::NotFound(what),
        e => AppError::Driver(e.to_string()),
    }
}

pub(super) fn kube(s: &AppState) -> AppResult<&K8sDriver> {
    s.k8s
        .as_deref()
        .ok_or_else(|| AppError::Unavailable("no Kubernetes cluster is attached".into()))
}

pub(super) fn refuse_reserved(s: &AppState, namespace: &str) -> AppResult<()> {
    if namespace == s.config.rook_namespace || RESERVED_NAMESPACES.contains(&namespace) {
        return Err(AppError::Forbidden(format!(
            "namespace '{namespace}' belongs to the platform"
        )));
    }
    Ok(())
}

/// Reading a whole namespace needs more than provisioning a PVC does: a tenant must be listed for
/// it in `ATLAS_TENANT_NAMESPACES`, not merely be absent from the list.
pub(super) fn tenant_owns_namespace(tenant: &str, namespace: &str, allowed: Option<&str>) -> bool {
    tenant == "global" || listed_namespaces(tenant, allowed).is_some_and(|l| l.contains(&namespace))
}

async fn audit(
    s: &AppState,
    tenant: &str,
    actor: &str,
    action: &str,
    id: &str,
    status: &str,
    detail: Value,
) {
    if let Err(e) = atlas_inventory::audit::record(
        &s.pool,
        Some(tenant),
        actor,
        action,
        "app_recovery_point",
        id,
        status,
        Some(detail),
        None,
    )
    .await
    {
        tracing::warn!("audit {action} {id}: {e}");
    }
}

fn view(p: &RecoveryPoint) -> Value {
    let manifests: Manifests = serde_json::from_str(&p.manifests).unwrap_or_default();
    let volumes: Vec<Volume> = serde_json::from_str(&p.volumes).unwrap_or_default();
    // Names only: manifest bodies can hold credentials in env values or ConfigMaps.
    let objects: Vec<Value> = manifests
        .objects
        .iter()
        .map(|o| json!({ "kind": o["kind"], "name": o["metadata"]["name"] }))
        .collect();
    let volumes: Vec<Value> = volumes
        .iter()
        .map(|v| json!({ "pvc": v.pvc, "snapshot": v.snapshot, "ready": v.content_name.is_some() }))
        .collect();
    let (level, note) = consistency(&p.status, &manifests.hooks);
    json!({
        "id": p.id, "name": p.name, "tenant_id": p.tenant_id, "namespace": p.namespace,
        "status": p.status, "consistency": level, "consistency_note": note,
        "hooks": manifests.hooks,
        "secrets_included": false, "objects": objects, "volumes": volumes,
        "skipped": manifests.skipped, "error": p.error,
        "created_by": p.created_by, "created_at": p.created_at,
    })
}

/// The point, or 404 when it does not exist or belongs to a tenant the actor may not see.
async fn visible_point(s: &AppState, actor: &Actor, id: &str) -> AppResult<RecoveryPoint> {
    let point = catalog::get(&s.pool, id).await?;
    match point {
        Some(p) if confined_tenant(s, actor).is_none_or(|t| t == p.tenant_id) => Ok(p),
        _ => Err(AppError::NotFound(format!("recovery point {id}"))),
    }
}

/// Move a `pending` point forward: retain each ready snapshot's content, and mark the point
/// `ready` once all are.
async fn refresh(s: &AppState, k8s: &K8sDriver, mut p: RecoveryPoint) -> AppResult<RecoveryPoint> {
    if p.status != "pending" {
        return Ok(p);
    }
    let mut volumes: Vec<Volume> = serde_json::from_str(&p.volumes).map_err(internal)?;
    let mut status = "pending";
    let mut error = None;
    for v in volumes.iter_mut().filter(|v| v.content_name.is_none()) {
        match k8s
            .snapshot_progress(&p.namespace, &v.snapshot)
            .await
            .map_err(kube_error)?
        {
            SnapshotProgress::Ready(c) => {
                k8s.retain_snapshot_content(&c.content_name, &p.id)
                    .await
                    .map_err(kube_error)?;
                v.content_name = Some(c.content_name);
                v.driver = Some(c.driver);
                v.snapshot_handle = Some(c.snapshot_handle);
                v.source_volume_mode = c.source_volume_mode;
            }
            SnapshotProgress::Waiting(e) => {
                error = e.map(|e| format!("snapshot of {}: {e}", v.pvc)).or(error);
            }
            SnapshotProgress::Missing => {
                status = "failed";
                error = Some(format!("VolumeSnapshot {} no longer exists", v.snapshot));
            }
        }
    }
    if status != "failed" && volumes.iter().all(|v| v.content_name.is_some()) {
        status = "ready";
        error = None;
    }
    let volumes = serde_json::to_string(&volumes).map_err(internal)?;
    catalog::update(&s.pool, &p.id, status, &volumes, error.as_deref()).await?;
    p.status = status.into();
    p.volumes = volumes;
    p.error = error;
    Ok(p)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateBody {
    name: String,
    namespace: String,
    snapshot_class: Option<String>,
    /// Owner of the point; only a platform caller may name another than its own.
    tenant_id: Option<String>,
    /// Run the snapshot hooks the administrator configured for the namespace. The request cannot
    /// say what they run.
    #[serde(default)]
    application_consistent: bool,
}

/// What a hooked capture needs, resolved before anything is frozen.
struct Hooked {
    run: HookRun,
    targets: Vec<Target>,
    max_frozen: Duration,
}

/// The configured hooks of `namespace`, each resolved to the pods it will run in.
async fn plan_hooks(k8s: &K8sDriver, namespace: &str) -> AppResult<(Vec<Target>, Duration)> {
    let config = app_hooks::load_config()
        .map_err(|e| AppError::Unavailable(format!("snapshot hook configuration: {e}")))?;
    let none = || {
        AppError::Validation(format!(
            "no snapshot hooks are configured for namespace '{namespace}'"
        ))
    };
    let config = config.ok_or_else(none)?;
    let mut targets = Vec::new();
    for hook in config.hooks.iter().filter(|h| h.namespace == namespace) {
        let pods = k8s
            .running_pods(namespace, &hook.pod_selector, &hook.container)
            .await
            .map_err(kube_error)?;
        if pods.is_empty() {
            return Err(AppError::Conflict(format!(
                "hook {}: no running pod with container '{}' matches '{}'",
                hook.name, hook.container, hook.pod_selector
            )));
        }
        targets.extend(pods.into_iter().map(|pod| hook.target(pod)));
    }
    if targets.is_empty() {
        return Err(none());
    }
    if targets.len() > app_hooks::MAX_TARGETS {
        return Err(AppError::Validation(format!(
            "the hooks match more than {} pods",
            app_hooks::MAX_TARGETS
        )));
    }
    Ok((targets, Duration::from_secs(config.max_frozen_seconds)))
}

/// `POST /app-recovery-points` (operator). `201` when every snapshot is ready, `202` when some are
/// still pending (`GET /app-recovery-points/{id}` finishes the point).
pub(crate) async fn create_app_recovery_point(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<CreateBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    validate_k8s_name(&body.name)?;
    if body.name.len() > 63 {
        return Err(AppError::Validation(
            "name must be at most 63 characters".into(),
        ));
    }
    check_pvc_namespace(&s, None, &body.namespace)?;
    let tenant = match confined_tenant(&s, &actor) {
        Some(own) => {
            if body.tenant_id.as_deref().is_some_and(|t| t != own) {
                return Err(AppError::Forbidden(
                    "cannot create a recovery point for another tenant".into(),
                ));
            }
            own.to_string()
        }
        None => body.tenant_id.clone().unwrap_or_else(|| "global".into()),
    };
    let allowed = std::env::var(TENANT_NAMESPACES_ENV).ok();
    let permitted = refuse_reserved(&s, &body.namespace).and_then(|()| {
        if tenant_owns_namespace(&tenant, &body.namespace, allowed.as_deref()) {
            Ok(())
        } else {
            Err(AppError::Forbidden(format!(
                "tenant '{tenant}' is not listed for namespace '{}' in {TENANT_NAMESPACES_ENV}",
                body.namespace
            )))
        }
    });
    if let Err(e) = permitted {
        audit(
            &s,
            &tenant,
            &actor.id,
            "app_recovery.create",
            &body.name,
            "denied",
            json!({ "namespace": body.namespace }),
        )
        .await;
        return Err(e);
    }
    let conflict = || AppError::Conflict(format!("recovery point {} already exists", body.name));
    if catalog::name_exists(&s.pool, &tenant, &body.name).await? {
        return Err(conflict());
    }

    let capture = kube(&s)?
        .capture_namespace(&body.namespace)
        .await
        .map_err(kube_error)?;
    let unbound: Vec<&str> = capture
        .pvcs
        .iter()
        .filter(|p| !p.bound)
        .map(|p| p.name.as_str())
        .collect();
    if !unbound.is_empty() {
        return Err(AppError::Conflict(format!(
            "PVCs not Bound, so they cannot be snapshotted: {}",
            unbound.join(", ")
        )));
    }
    if capture.pvcs.len() > MAX_PVCS || capture.objects.len() > MAX_OBJECTS {
        return Err(AppError::Validation(format!(
            "a recovery point takes at most {MAX_PVCS} PVCs and {MAX_OBJECTS} other objects"
        )));
    }

    let plan = if body.application_consistent {
        if capture.pvcs.is_empty() {
            return Err(AppError::Validation(
                "the namespace has no PVCs, so there is nothing to run hooks around".into(),
            ));
        }
        Some(plan_hooks(kube(&s)?, &body.namespace).await?)
    } else {
        None
    };

    let key = uuid::Uuid::new_v4().simple().to_string();
    let id = format!("arp_{key}");
    let volumes: Vec<Volume> = capture
        .pvcs
        .iter()
        .enumerate()
        .map(|(i, pvc)| Volume {
            pvc: pvc.name.clone(),
            snapshot: format!("atlas-{key}-{i}"),
            content_name: None,
            driver: None,
            snapshot_handle: None,
            source_volume_mode: None,
        })
        .collect();
    let manifests = serde_json::to_string(&Manifests {
        objects: capture.objects,
        pvcs: capture.pvcs.into_iter().map(|p| p.manifest).collect(),
        namespace_labels: capture.namespace_labels,
        skipped: capture.skipped,
        hooks: plan
            .iter()
            .flat_map(|(targets, _)| targets.iter().map(|t| t.hook.clone()))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
    })
    .map_err(internal)?;
    if manifests.len() > MAX_MANIFEST_BYTES {
        return Err(AppError::Validation(
            "the namespace's manifests exceed 4 MiB".into(),
        ));
    }
    let point = RecoveryPoint {
        id: id.clone(),
        tenant_id: tenant.clone(),
        name: body.name.clone(),
        namespace: body.namespace.clone(),
        status: "creating".into(),
        manifests,
        volumes: serde_json::to_string(&volumes).map_err(internal)?,
        error: None,
        created_by: actor.id.clone(),
        created_at: String::new(),
    };
    // One hooked capture of a namespace at a time: one's post hook would thaw under another.
    let hooked = match plan {
        Some((targets, max_frozen)) => {
            let run = app_hooks::new_run(&body.namespace, &id, &tenant, &actor.id);
            if !catalog::claim_hook_run(&s.pool, &run).await? {
                return Err(AppError::Conflict(format!(
                    "another capture of namespace '{}' is running its hooks, or its post hooks \
                     have not succeeded yet",
                    body.namespace
                )));
            }
            Some(Hooked {
                run,
                targets,
                max_frozen,
            })
        }
        None => None,
    };
    if let Err(e) = catalog::insert(&s.pool, &point).await {
        if let Some(h) = &hooked {
            catalog::finish_hook_run(&s.pool, &h.run.namespace, &h.run.owner).await?;
        }
        // Lost a race on the unique name.
        if catalog::name_exists(&s.pool, &tenant, &body.name).await? {
            return Err(conflict());
        }
        return Err(e.into());
    }
    audit(
        &s,
        &tenant,
        &actor.id,
        "app_recovery.create",
        &id,
        "accepted",
        json!({ "name": body.name, "namespace": body.namespace,
                "application_consistent": body.application_consistent }),
    )
    .await;

    let class = body
        .snapshot_class
        .unwrap_or_else(|| DEFAULT_SNAPSHOT_CLASS.into());
    // On its own task, so a client that disconnects does not leave the point half created.
    let task = tokio::spawn(take_snapshots(s.clone(), point, volumes, class, hooked));
    let point = task.await.map_err(internal)??;
    let code = if point.status == "ready" {
        StatusCode::CREATED
    } else {
        StatusCode::ACCEPTED
    };
    Ok((code, Json(view(&point))))
}

async fn create_snapshots(
    k8s: &K8sDriver,
    point: &RecoveryPoint,
    volumes: &[Volume],
    class: &str,
) -> Result<(), String> {
    for v in volumes {
        k8s.create_volume_snapshot(&point.namespace, &v.snapshot, &v.pvc, class, &point.id)
            .await
            .map_err(|e| format!("snapshot of {}: {e}", v.pvc))?;
    }
    Ok(())
}

/// Wait until every snapshot has been taken, after which the application may write again. The
/// caller bounds the wait.
async fn wait_cut(k8s: &K8sDriver, namespace: &str, volumes: &[Volume]) -> Result<(), String> {
    for v in volumes {
        while !k8s
            .snapshot_cut(namespace, &v.snapshot)
            .await
            .map_err(|e| format!("snapshot of {}: {e}", v.pvc))?
        {
            tokio::time::sleep(CUT_POLL_INTERVAL).await;
        }
    }
    Ok(())
}

async fn take_snapshots(
    s: AppState,
    mut point: RecoveryPoint,
    volumes: Vec<Volume>,
    class: String,
    hooked: Option<Hooked>,
) -> AppResult<RecoveryPoint> {
    let k8s = kube(&s)?;
    let taken = match &hooked {
        None => create_snapshots(k8s, &point, &volumes, &class).await,
        Some(h) => {
            let work = async {
                create_snapshots(k8s, &point, &volumes, &class).await?;
                wait_cut(k8s, &point.namespace, &volumes).await
            };
            app_hooks::run_hooked(&s.pool, k8s, &h.run, &h.targets, h.max_frozen, work).await
        }
    };
    if let Err(message) = taken {
        // The names are unique to this point, so this removes only what this request made.
        for v in &volumes {
            if let Err(e) = k8s
                .delete_volume_snapshot(&point.namespace, &v.snapshot)
                .await
            {
                tracing::warn!("cleanup of VolumeSnapshot {}: {e}", v.snapshot);
            }
        }
        catalog::update(&s.pool, &point.id, "failed", &point.volumes, Some(&message)).await?;
        if let Some(h) = &hooked {
            catalog::finish_hook_run(&s.pool, &h.run.namespace, &h.run.owner).await?;
        }
        audit(
            &s,
            &point.tenant_id,
            &point.created_by,
            "app_recovery.create",
            &point.id,
            "failed",
            json!({ "error": message }),
        )
        .await;
        return Err(AppError::Driver(message));
    }
    catalog::update(&s.pool, &point.id, "pending", &point.volumes, None).await?;
    point.status = "pending".into();
    if let Some(h) = &hooked {
        catalog::finish_hook_run(&s.pool, &h.run.namespace, &h.run.owner).await?;
    }
    for poll in 0..READY_POLLS {
        if poll > 0 {
            tokio::time::sleep(READY_POLL_INTERVAL).await;
        }
        point = refresh(&s, k8s, point).await?;
        if point.status != "pending" {
            break;
        }
    }
    Ok(point)
}

/// `GET /app-recovery-points` (operator): the stored state, newest first.
pub(crate) async fn list_app_recovery_points(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let points = catalog::list(&s.pool, confined_tenant(&s, &actor)).await?;
    Ok(Json(json!(points.iter().map(view).collect::<Vec<_>>())))
}

/// `GET /app-recovery-points/{id}` (operator): also finishes a `pending` point.
pub(crate) async fn get_app_recovery_point(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let mut point = visible_point(&s, &actor, &id).await?;
    if let Some(k8s) = s.k8s.as_deref() {
        point = refresh(&s, k8s, point).await?;
    }
    Ok(Json(view(&point)))
}

/// Whether a `creating` point may still have a request working on it.
fn recently_created(created_at: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(created_at)
        .is_ok_and(|t| chrono::Utc::now().timestamp() - t.timestamp() < CREATING_STALE_SECONDS)
}

/// `DELETE /app-recovery-points/{id}` (admin): the storage snapshots, then the catalog entry. A
/// failure keeps the entry, so the request can be repeated.
pub(crate) async fn delete_app_recovery_point(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<StatusCode> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_ADMIN)?;
    let point = visible_point(&s, &actor, &id).await?;
    if point.status == "creating"
        && (recently_created(&point.created_at)
            || catalog::hook_run_active(&s.pool, &id, chrono::Utc::now().timestamp()).await?)
    {
        return Err(AppError::Conflict(format!(
            "recovery point {id} is still being created"
        )));
    }
    let volumes: Vec<Volume> = serde_json::from_str(&point.volumes).map_err(internal)?;
    let mut result = Ok(());
    if !volumes.is_empty() {
        let k8s = kube(&s)?;
        for v in &volumes {
            result = k8s
                .delete_point_snapshot(&point.namespace, &v.snapshot, v.content_name.as_deref())
                .await
                .map_err(kube_error);
            if result.is_err() {
                break;
            }
        }
    }
    if result.is_ok() {
        result = catalog::delete(&s.pool, &id).await.map_err(Into::into);
    }
    let (status, detail) = match &result {
        Ok(()) => ("succeeded", json!({ "name": point.name })),
        Err(e) => (
            "failed",
            json!({ "name": point.name, "error": e.to_string() }),
        ),
    };
    audit(
        &s,
        &point.tenant_id,
        &actor.id,
        "app_recovery.delete",
        &id,
        status,
        detail,
    )
    .await;
    result.map(|()| StatusCode::NO_CONTENT)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RestoreBody {
    target_namespace: String,
    /// Restore Deployments and StatefulSets at their captured replica counts instead of zero.
    #[serde(default)]
    start_workloads: bool,
}

/// `POST /app-recovery-points/{id}/restore` (admin): into a namespace that does not exist. A
/// failure part way leaves what was created; nothing is deleted or overwritten.
pub(crate) async fn restore_app_recovery_point(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<RestoreBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    // Admin only: this creates workloads with the gateway's service account.
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_ADMIN)?;
    let point = visible_point(&s, &actor, &id).await?;
    check_pvc_namespace(&s, None, &body.target_namespace)?;
    refuse_reserved(&s, &body.target_namespace)?;
    let point = refresh(&s, kube(&s)?, point).await?;
    if point.status != "ready" {
        return Err(AppError::Conflict(format!(
            "recovery point {id} is {}, not ready",
            point.status
        )));
    }
    audit(
        &s,
        &point.tenant_id,
        &actor.id,
        "app_recovery.restore",
        &id,
        "accepted",
        json!({ "target_namespace": body.target_namespace,
                "start_workloads": body.start_workloads }),
    )
    .await;

    let task = tokio::spawn(async move {
        let result = restore(&s, &point, &body).await;
        let (status, detail) = match &result {
            Ok(()) => (
                "succeeded",
                json!({ "target_namespace": body.target_namespace }),
            ),
            Err(e) => (
                "failed",
                json!({ "target_namespace": body.target_namespace, "error": e.to_string() }),
            ),
        };
        audit(
            &s,
            &point.tenant_id,
            &actor.id,
            "app_recovery.restore",
            &point.id,
            status,
            detail,
        )
        .await;
        result.map(|()| {
            let manifests: Manifests = serde_json::from_str(&point.manifests).unwrap_or_default();
            let (level, note) = consistency(&point.status, &manifests.hooks);
            json!({
                "recovery_point_id": point.id,
                "target_namespace": body.target_namespace,
                "workloads_started": body.start_workloads,
                "consistency": level, "consistency_note": note,
                "secrets_included": false,
                "note": "objects were created; check that the PVCs bind. Secrets must be \
                         recreated by hand",
            })
        })
    });
    let restored = task.await.map_err(internal)??;
    Ok((StatusCode::CREATED, Json(restored)))
}

fn partial(target: &str, what: &str, e: K8sError) -> AppError {
    AppError::Driver(format!(
        "{what}: {e}. Namespace '{target}' is partly restored and was left in place"
    ))
}

async fn apply(
    k8s: &K8sDriver,
    point: &RecoveryPoint,
    body: &RestoreBody,
    manifest: &Value,
    data_snapshot: Option<&str>,
) -> AppResult<()> {
    let target = body.target_namespace.as_str();
    k8s.restore_manifest(
        target,
        manifest,
        data_snapshot,
        body.start_workloads,
        &point.id,
    )
    .await
    .map_err(|e| {
        let what = format!(
            "{} {}",
            manifest["kind"].as_str().unwrap_or_default(),
            manifest["metadata"]["name"].as_str().unwrap_or_default()
        );
        partial(target, &what, e)
    })
}

async fn restore(s: &AppState, point: &RecoveryPoint, body: &RestoreBody) -> AppResult<()> {
    let k8s = kube(s)?;
    let manifests: Manifests = serde_json::from_str(&point.manifests).map_err(internal)?;
    let volumes: Vec<Volume> = serde_json::from_str(&point.volumes).map_err(internal)?;
    let target = body.target_namespace.as_str();
    let created = k8s
        .create_restore_namespace(target, &manifests.namespace_labels, &point.id)
        .await
        .map_err(kube_error)?;
    if !created {
        return Err(AppError::Conflict(format!(
            "namespace '{target}' already exists; restore only into a new namespace"
        )));
    }
    // Identity and configuration first, then data, then what consumes them.
    let (before, after): (Vec<&Value>, Vec<&Value>) = manifests
        .objects
        .iter()
        .partition(|m| m["kind"] == "ServiceAccount" || m["kind"] == "ConfigMap");
    for m in before {
        apply(k8s, point, body, m, None).await?;
    }
    for m in &manifests.pvcs {
        let volume = volumes
            .iter()
            .find(|v| m["metadata"]["name"] == v.pvc.as_str())
            .ok_or_else(|| internal("a captured PVC has no snapshot"))?;
        let content = volume
            .content()
            .ok_or_else(|| internal("a snapshot has no recorded content"))?;
        // Content names are cluster wide and outlive the namespace, so each import gets its own.
        let name = format!("rst-{}", uuid::Uuid::new_v4().simple());
        k8s.import_snapshot(target, &name, &content, &point.id)
            .await
            .map_err(|e| partial(target, &format!("snapshot for {}", volume.pvc), e))?;
        apply(k8s, point, body, m, Some(&name)).await?;
    }
    for m in after {
        apply(k8s, point, body, m, None).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{consistency, recently_created, tenant_owns_namespace};

    #[test]
    fn a_failed_hooked_point_claims_no_consistency() {
        let hooks = vec!["db".to_string()];
        assert_eq!(consistency("ready", &[]).0, "crash");
        assert_eq!(consistency("ready", &hooks).0, "application");
        assert_eq!(consistency("failed", &hooks).0, "none");
        assert_eq!(consistency("creating", &hooks).0, "none");
    }

    #[test]
    fn only_a_fresh_creating_point_is_protected() {
        assert!(recently_created(&chrono::Utc::now().to_rfc3339()));
        assert!(!recently_created("2020-01-01T00:00:00.000Z"));
    }

    #[test]
    fn a_tenant_needs_an_explicit_grant() {
        assert!(tenant_owns_namespace("global", "shop", None));
        assert!(!tenant_owns_namespace("t1", "shop", None));
        assert!(!tenant_owns_namespace("t1", "shop", Some("t2=shop")));
        assert!(tenant_owns_namespace("t1", "shop", Some("t1=shop,web")));
    }
}
