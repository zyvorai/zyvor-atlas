// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Kubernetes `VolumeGroupSnapshot`s of CSI volumes (docs/SNAPSHOTS.md). Kubernetes is the only
//! record of them. Not to be confused with `/volume-groups`, the RBD groups of direct images.

use std::collections::BTreeMap;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Extension, Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use atlas_api_types::tenancy::TENANT_NAMESPACES_ENV;
use atlas_common::{AppError, AppResult};
use atlas_driver_k8s::{K8sDriver, K8sError};

use super::app_recovery::{kube, kube_error, refuse_reserved, tenant_owns_namespace};
use super::util::{check_pvc_namespace, confined_tenant, validate_k8s_name};
use crate::auth::Actor;
use crate::state::AppState;

const DEFAULT_CLASS: &str = "zyvor-rbd-groupsnapclass";
const MAX_PVCS: usize = 64;
const MAX_LABELS: usize = 16;

/// An API-server 404 on these objects' collections means the CRDs are not installed.
fn group_error(e: K8sError) -> AppError {
    match e {
        K8sError::Api(kube::Error::Api(e)) if e.code == 404 => AppError::Unavailable(
            "the VolumeGroupSnapshot CRDs (groupsnapshot.storage.k8s.io/v1) are not installed"
                .into(),
        ),
        K8sError::Api(kube::Error::Api(e)) if e.code == 409 => {
            AppError::Conflict(e.message.clone())
        }
        e => kube_error(e),
    }
}

/// As for application recovery points: not a platform namespace, and a tenant must be listed for
/// it in `ATLAS_TENANT_NAMESPACES`.
fn check_namespace(s: &AppState, actor: &Actor, namespace: &str) -> AppResult<()> {
    check_pvc_namespace(s, None, namespace)?;
    refuse_reserved(s, namespace)?;
    let tenant = confined_tenant(s, actor).unwrap_or("global");
    let allowed = std::env::var(TENANT_NAMESPACES_ENV).ok();
    if !tenant_owns_namespace(tenant, namespace, allowed.as_deref()) {
        return Err(AppError::Forbidden(format!(
            "tenant '{tenant}' is not listed for namespace '{namespace}' in {TENANT_NAMESPACES_ENV}"
        )));
    }
    Ok(())
}

/// The name part or the value of a Kubernetes label.
fn label_part(s: &str) -> bool {
    s.len() <= 63
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
        && s.ends_with(|c: char| c.is_ascii_alphanumeric())
}

/// Labels go into a selector string, so anything that is not a plain label is refused. An empty
/// selector would take every PVC of the namespace.
fn check_match_labels(labels: &BTreeMap<String, String>) -> AppResult<()> {
    if labels.is_empty() || labels.len() > MAX_LABELS {
        return Err(AppError::Validation(format!(
            "match_labels takes 1 to {MAX_LABELS} labels"
        )));
    }
    for (key, value) in labels {
        let (prefix, name) = match key.split_once('/') {
            Some((prefix, name)) => (Some(prefix), name),
            None => (None, key.as_str()),
        };
        let key_ok = label_part(name) && prefix.is_none_or(|p| validate_k8s_name(p).is_ok());
        if !key_ok || !(value.is_empty() || label_part(value)) {
            return Err(AppError::Validation(format!(
                "'{key}={value}' is not a valid Kubernetes label"
            )));
        }
    }
    Ok(())
}

/// The class must exist and the labels select 1 to [`MAX_PVCS`] Bound claims, whose names are
/// returned. The controller would only report these later, on the object's status.
async fn check_selection(
    k8s: &K8sDriver,
    namespace: &str,
    class: &str,
    match_labels: &BTreeMap<String, String>,
) -> AppResult<Vec<String>> {
    let classes = k8s
        .list_volume_group_snapshot_classes()
        .await
        .map_err(group_error)?;
    if !classes.iter().any(|c| c.name == class) {
        return Err(AppError::Validation(format!(
            "no VolumeGroupSnapshotClass named '{class}'"
        )));
    }
    let pvcs = k8s
        .list_pvcs_by_labels(namespace, match_labels)
        .await
        .map_err(kube_error)?;
    if pvcs.is_empty() || pvcs.len() > MAX_PVCS {
        return Err(AppError::Validation(format!(
            "match_labels selects {} PVCs; a group takes 1 to {MAX_PVCS}",
            pvcs.len()
        )));
    }
    let unbound: Vec<&str> = pvcs
        .iter()
        .filter(|p| p.phase.as_deref() != Some("Bound"))
        .map(|p| p.name.as_str())
        .collect();
    if !unbound.is_empty() {
        return Err(AppError::Conflict(format!(
            "PVCs not Bound, so they cannot be snapshotted: {}",
            unbound.join(", ")
        )));
    }
    Ok(pvcs.into_iter().map(|p| p.name).collect())
}

async fn audit(s: &AppState, actor: &Actor, action: &str, id: &str, status: &str, detail: Value) {
    if let Err(e) = atlas_inventory::audit::record(
        &s.pool,
        Some(confined_tenant(s, actor).unwrap_or("global")),
        &actor.id,
        action,
        "k8s_volume_group_snapshot",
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

/// `GET /kubernetes/volume-group-snapshot-classes` (operator).
pub(crate) async fn list_classes(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let classes = kube(&s)?
        .list_volume_group_snapshot_classes()
        .await
        .map_err(group_error)?;
    Ok(Json(json!(classes)))
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListQuery {
    namespace: Option<String>,
}

/// `GET /kubernetes/volume-group-snapshots?namespace=` (operator). A tenant must name one of its
/// namespaces.
pub(crate) async fn list(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(query): Query<ListQuery>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    match query.namespace.as_deref() {
        Some(ns) => check_namespace(&s, &actor, ns)?,
        None if confined_tenant(&s, &actor).is_some() => {
            return Err(AppError::Validation("namespace is required".into()))
        }
        None => {}
    }
    let found = kube(&s)?
        .list_volume_group_snapshots(query.namespace.as_deref())
        .await
        .map_err(group_error)?;
    Ok(Json(json!(found)))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateBody {
    namespace: String,
    name: String,
    match_labels: BTreeMap<String, String>,
    class: Option<String>,
}

/// `POST /kubernetes/volume-group-snapshots` (operator). `202`: the snapshot is taken by the
/// cluster afterwards; poll the `GET` until `ready`.
pub(crate) async fn create(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<CreateBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    validate_k8s_name(&body.name)?;
    let class = body.class.as_deref().unwrap_or(DEFAULT_CLASS);
    validate_k8s_name(class)?;
    check_match_labels(&body.match_labels)?;
    let id = format!("{}/{}", body.namespace, body.name);
    let detail = json!({ "class": class, "match_labels": body.match_labels });
    if let Err(e) = check_namespace(&s, &actor, &body.namespace) {
        audit(
            &s,
            &actor,
            "volume_group_snapshot.create",
            &id,
            "denied",
            detail,
        )
        .await;
        return Err(e);
    }
    let k8s = kube(&s)?;
    let pvcs = check_selection(k8s, &body.namespace, class, &body.match_labels).await?;
    let created = k8s
        .create_volume_group_snapshot(&body.namespace, &body.name, class, &body.match_labels, None)
        .await
        .map_err(group_error)?;
    audit(
        &s,
        &actor,
        "volume_group_snapshot.create",
        &id,
        "accepted",
        detail,
    )
    .await;
    Ok((
        StatusCode::ACCEPTED,
        Json(json!({ "group_snapshot": created, "selected_pvcs": pvcs })),
    ))
}

/// `GET /kubernetes/volume-group-snapshots/{namespace}/{name}` (operator): with its members.
pub(crate) async fn get_one(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path((namespace, name)): Path<(String, String)>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    check_namespace(&s, &actor, &namespace)?;
    validate_k8s_name(&name)?;
    let k8s = kube(&s)?;
    let found = k8s
        .get_volume_group_snapshot(&namespace, &name)
        .await
        .map_err(group_error)?
        .ok_or_else(|| AppError::NotFound(format!("volume group snapshot {namespace}/{name}")))?;
    let members = k8s
        .volume_group_snapshot_members(&namespace, &name)
        .await
        .map_err(kube_error)?;
    Ok(Json(json!({ "group_snapshot": found, "members": members })))
}

/// `DELETE /kubernetes/volume-group-snapshots/{namespace}/{name}` (admin). Only ones Atlas made.
pub(crate) async fn delete_one(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path((namespace, name)): Path<(String, String)>,
) -> AppResult<StatusCode> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_ADMIN)?;
    check_namespace(&s, &actor, &namespace)?;
    validate_k8s_name(&name)?;
    let k8s = kube(&s)?;
    let found = k8s
        .get_volume_group_snapshot(&namespace, &name)
        .await
        .map_err(group_error)?
        .ok_or_else(|| AppError::NotFound(format!("volume group snapshot {namespace}/{name}")))?;
    if !found.managed_by_atlas {
        return Err(AppError::Conflict(format!(
            "{namespace}/{name} was not created by Atlas; delete it with kubectl"
        )));
    }
    k8s.delete_volume_group_snapshot(&namespace, &name)
        .await
        .map_err(group_error)?;
    audit(
        &s,
        &actor,
        "volume_group_snapshot.delete",
        &format!("{namespace}/{name}"),
        "succeeded",
        json!({}),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

/// Schedule names prefix the snapshot names, which add `-<14 digits>-<4 hex>`.
const MAX_SCHEDULE_NAME: usize = 40;
const MIN_INTERVAL_SECS: i64 = 60;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScheduleBody {
    namespace: String,
    name: String,
    match_labels: BTreeMap<String, String>,
    class: Option<String>,
    interval_secs: i64,
    #[serde(default)]
    keep: i64,
}

/// `POST /kubernetes/volume-group-snapshot-schedules` (operator).
pub(crate) async fn create_schedule(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<ScheduleBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    validate_k8s_name(&body.name)?;
    if body.name.len() > MAX_SCHEDULE_NAME {
        return Err(AppError::Validation(format!(
            "name takes up to {MAX_SCHEDULE_NAME} characters"
        )));
    }
    let class = body.class.as_deref().unwrap_or(DEFAULT_CLASS);
    validate_k8s_name(class)?;
    check_match_labels(&body.match_labels)?;
    if body.interval_secs < MIN_INTERVAL_SECS {
        return Err(AppError::Validation(format!(
            "interval_secs must be at least {MIN_INTERVAL_SECS}"
        )));
    }
    if body.keep < 0 {
        return Err(AppError::Validation("keep must be >= 0".into()));
    }
    let id = atlas_common::ids::schedule_id();
    let detail = json!({ "schedule": id, "namespace": body.namespace, "class": class,
        "match_labels": body.match_labels, "keep": body.keep });
    let target = format!("{}/{}", body.namespace, body.name);
    if let Err(e) = check_namespace(&s, &actor, &body.namespace) {
        audit(
            &s,
            &actor,
            "volume_group_snapshot_schedule.create",
            &target,
            "denied",
            detail,
        )
        .await;
        return Err(e);
    }
    check_selection(kube(&s)?, &body.namespace, class, &body.match_labels).await?;
    let schedule = atlas_inventory::group_schedules::insert(
        &s.pool,
        &atlas_inventory::group_schedules::NewSchedule {
            id: &id,
            tenant_id: confined_tenant(&s, &actor).unwrap_or("global"),
            namespace: &body.namespace,
            name: &body.name,
            class,
            match_labels: &body.match_labels,
            interval_secs: body.interval_secs,
            keep: body.keep,
        },
    )
    .await?;
    audit(
        &s,
        &actor,
        "volume_group_snapshot_schedule.create",
        &target,
        "succeeded",
        detail,
    )
    .await;
    Ok((StatusCode::CREATED, Json(json!(schedule))))
}

/// `GET /kubernetes/volume-group-snapshot-schedules` (operator): a tenant sees its own.
pub(crate) async fn list_schedules(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let mut items = atlas_inventory::group_schedules::list(&s.pool).await?;
    if let Some(own) = confined_tenant(&s, &actor) {
        items.retain(|i| i.tenant_id == own);
    }
    Ok(Json(json!(items)))
}

/// `DELETE /kubernetes/volume-group-snapshot-schedules/{id}` (operator). Its snapshots stay.
pub(crate) async fn delete_schedule(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<StatusCode> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let missing = || AppError::NotFound(format!("schedule {id}"));
    let schedule = atlas_inventory::group_schedules::get(&s.pool, &id)
        .await?
        .ok_or_else(missing)?;
    if confined_tenant(&s, &actor).is_some_and(|own| own != schedule.tenant_id) {
        return Err(missing());
    }
    if !atlas_inventory::group_schedules::delete(&s.pool, &id).await? {
        return Err(missing());
    }
    atlas_inventory::schedules::resolve_alerts(&s.pool, &id).await?;
    audit(
        &s,
        &actor,
        "volume_group_snapshot_schedule.delete",
        &format!("{}/{}", schedule.namespace, schedule.name),
        "succeeded",
        json!({ "schedule": id }),
    )
    .await;
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::check_match_labels;
    use std::collections::BTreeMap;

    fn one(k: &str, v: &str) -> BTreeMap<String, String> {
        BTreeMap::from([(k.to_string(), v.to_string())])
    }

    #[test]
    fn only_plain_labels_reach_the_selector() {
        assert!(check_match_labels(&one("app.kubernetes.io/name", "db")).is_ok());
        assert!(check_match_labels(&one("group", "")).is_ok());
        assert!(check_match_labels(&BTreeMap::new()).is_err());
        for (k, v) in [("a,b", "x"), ("group", "x,y"), ("group!", "x"), ("", "x")] {
            assert!(check_match_labels(&one(k, v)).is_err(), "{k}={v}");
        }
    }
}
