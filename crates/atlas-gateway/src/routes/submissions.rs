// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Review and publish of agent workspaces (docs/AGENT_SANDBOX.md, stage 1).
//!
//! `submit` seals a filesystem workspace with a snapshot. Someone who is neither the submitter nor
//! the workspace owner approves or rejects it, and `publish` clones the approved snapshot into a new
//! filesystem. The source is never written. Submissions and their workspaces change state together,
//! compare-and-set (`atlas_inventory::submissions`). Approve, reject and publish exist on REST only,
//! and a scoped agent token is refused there.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::{json, Value};

use atlas_common::{AppError, AppResult};
use atlas_driver_core::DriverError;
use atlas_driver_native::{native_volume_ref, NativeRef};
use atlas_inventory::submissions::{self as store, Submission};
use atlas_inventory::workspaces as ws_store;

use super::volumes::{self, audit, driver_error};
use super::workspaces::{self, ChangesQuery, DEFAULT_CHANGES, MAX_CHANGES};
use crate::auth::{require_role, require_tenant, tenant_scope, Actor, ROLE_OPERATOR};
use crate::state::AppState;

const DEFAULT_REVIEW_TTL_SECS: i64 = 7 * 24 * 3600;
const MIN_REVIEW_TTL_SECS: i64 = 60;
const MAX_TEXT_CHARS: usize = 2000;
const MAX_NAME_CHARS: usize = 128;

#[derive(Debug, Deserialize, Default)]
pub(crate) struct SubmitBody {
    /// What was done, for the reviewer.
    #[serde(default)]
    pub(crate) summary: String,
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct DecisionBody {
    #[serde(default)]
    pub(crate) reason: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct PublishBody {
    /// Name of the new filesystem.
    #[serde(default)]
    pub(crate) name: String,
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct ListQuery {
    #[serde(default)]
    pub(crate) state: Option<String>,
}

fn rfc3339(unix: i64) -> Option<String> {
    chrono::DateTime::<chrono::Utc>::from_timestamp(unix, 0).map(|t| t.to_rfc3339())
}

fn view(s: &Submission) -> Value {
    json!({
        "id": s.id,
        "workspace_id": s.workspace_id,
        "workspace_name": s.workspace_name,
        "tenant_id": s.tenant_id,
        "state": s.state,
        "summary": s.summary,
        "submitted_by": s.submitted_by,
        "decided_by": s.decided_by,
        "decision_reason": s.decision_reason,
        "published_volume_id": s.published_volume_id,
        "created_at": rfc3339(s.created_at_unix),
        "decided_at": s.decided_at_unix.and_then(rfc3339),
    })
}

/// A summary as stored: trimmed, not empty, not over [`MAX_TEXT_CHARS`].
pub(crate) fn check_summary(summary: &str) -> AppResult<String> {
    let t = summary.trim();
    if t.is_empty() || t.chars().count() > MAX_TEXT_CHARS {
        return Err(AppError::Validation(format!(
            "summary must be 1 to {MAX_TEXT_CHARS} characters"
        )));
    }
    Ok(t.to_string())
}

/// A submission the caller may see: unknown, still sealing and another tenant's all read as 404.
pub(crate) async fn load(s: &AppState, actor: &Actor, id: &str) -> AppResult<Submission> {
    let missing = || format!("submission {id}");
    let sub = store::get(&s.pool, id)
        .await?
        .filter(|sub| sub.state != store::SUBMITTING)
        .ok_or_else(|| AppError::NotFound(missing()))?;
    require_tenant(s.config.auth_required, actor, &sub.tenant_id, missing())?;
    Ok(sub)
}

/// Deciding and publishing are for people and orchestrators, never a scoped agent token. The auth
/// layer already refuses one outside MCP; this holds even if a route is reached another way.
fn refuse_scoped(actor: &Actor) -> AppResult<()> {
    if actor.is_scoped() {
        return Err(AppError::Forbidden(
            "a scoped agent token cannot approve, reject or publish".into(),
        ));
    }
    Ok(())
}

/// Refuse a submit that could not work: not active, expired, or a block volume. Returns the volume's
/// backend id. The MCP plan phase calls this too.
pub(crate) async fn preflight_submit(s: &AppState, w: &ws_store::Workspace) -> AppResult<String> {
    if w.state != ws_store::ACTIVE && w.state != ws_store::SUBMITTING {
        return Err(AppError::Conflict(format!(
            "workspace {} is {}; only an active workspace can be submitted",
            w.id, w.state
        )));
    }
    if workspaces::now_unix() >= w.expires_at_unix {
        return Err(AppError::Conflict(format!(
            "workspace {} has expired",
            w.id
        )));
    }
    let vol = atlas_inventory::get_volume(&s.pool, &w.volume_id)
        .await?
        .ok_or_else(|| AppError::Conflict(format!("workspace {} has no volume", w.id)))?;
    let native = vol.backend_native_id.unwrap_or(vol.id);
    if !matches!(native_volume_ref(&native), NativeRef::Filesystem(_)) {
        return Err(AppError::Validation(
            "only filesystem workspaces can be submitted; a block volume has no paths to review"
                .into(),
        ));
    }
    Ok(native)
}

/// Snapshot the workspace and record it on the submission. The caller holds the workspace in
/// `submitting`.
async fn seal(
    s: &AppState,
    actor: &Actor,
    volume_id: &str,
    submission_id: &str,
) -> AppResult<String> {
    let body = serde_json::from_value(json!({ "name": workspaces::sealed_name(submission_id) }))
        .map_err(|e| AppError::Internal(e.to_string()))?;
    let (_, Json(out)) = volumes::snapshot_volume(s, actor, volume_id.to_string(), body).await?;
    let snapshot_id = out["snapshot_id"]
        .as_str()
        .ok_or_else(|| AppError::Internal(format!("snapshot returned no id: {out}")))?
        .to_string();
    if let Err(e) = store::set_sealed(&s.pool, submission_id, &snapshot_id).await {
        // Unrecorded, it would keep the clone from ever being deleted.
        let _ = workspaces::delete_sealed_snapshot(s, &snapshot_id).await;
        return Err(e.into());
    }
    Ok(snapshot_id)
}

/// Undo a submit that did not finish (best effort; what is left goes with the workspace).
async fn abort_submit(s: &AppState, submission_id: &str, workspace_id: &str) {
    if let Ok(Some(sub)) = store::get(&s.pool, submission_id).await {
        let _ = workspaces::delete_sealed_snapshot(s, &sub.sealed_snapshot_id).await;
    }
    let _ = store::delete_if_submitting(&s.pool, submission_id).await;
    let _ = ws_store::transition(
        &s.pool,
        workspace_id,
        &[ws_store::SUBMITTING],
        ws_store::ACTIVE,
    )
    .await;
}

/// `POST /workspaces/{id}/submit`
pub(crate) async fn submit_workspace(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<SubmitBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    require_role(s.config.auth_required, &actor, ROLE_OPERATOR)?;
    let w = workspaces::load(&s, &actor, &id).await?;
    let summary = check_summary(&body.summary)?;
    preflight_submit(&s, &w).await?;
    if !ws_store::transition(&s.pool, &id, &[ws_store::ACTIVE], ws_store::SUBMITTING).await? {
        return Err(AppError::Conflict(format!(
            "workspace {id} is no longer active; it cannot be submitted"
        )));
    }

    let sid = format!("sub_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let sealed: AppResult<(Submission, i64)> = async {
        // Read again now that no reset can run: the volume may have changed since the first read.
        let w = ws_store::get(&s.pool, &id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("workspace {id}")))?;
        preflight_submit(&s, &w).await?;
        let now = workspaces::now_unix();
        let ttl = workspaces::env_i64("ATLAS_WORKSPACE_REVIEW_TTL_SECS", DEFAULT_REVIEW_TTL_SECS)
            .max(MIN_REVIEW_TTL_SECS);
        let mut sub = Submission {
            id: sid.clone(),
            workspace_id: w.id.clone(),
            workspace_name: w.name.clone(),
            workspace_owner: w.owner.clone(),
            tenant_id: w.tenant_id.clone(),
            base_snapshot_id: w.base_snapshot_id.clone(),
            sealed_snapshot_id: String::new(),
            summary,
            state: store::SUBMITTING.into(),
            submitted_by: actor.id.clone(),
            decided_by: None,
            decision_reason: None,
            published_volume_id: None,
            created_at_unix: now,
            decided_at_unix: None,
        };
        store::insert(&s.pool, &sub).await?;
        sub.sealed_snapshot_id = seal(&s, &actor, &w.volume_id, &sid).await?;
        // Never earlier than the TTL the workspace already had.
        Ok((sub, w.expires_at_unix.max(now.saturating_add(ttl))))
    }
    .await;
    let (mut sub, deadline) = match sealed {
        Ok(v) => v,
        Err(e) => {
            abort_submit(&s, &sid, &id).await;
            return Err(e);
        }
    };
    match store::finish_submit(&s.pool, &sid, &id, deadline).await {
        Ok(true) => {}
        Ok(false) => {
            abort_submit(&s, &sid, &id).await;
            return Err(AppError::Conflict(format!(
                "workspace {id} was discarded while it was being submitted"
            )));
        }
        Err(e) => {
            abort_submit(&s, &sid, &id).await;
            return Err(e.into());
        }
    }
    sub.state = store::SUBMITTED.into();
    audit(
        &s,
        Some(&sub.tenant_id),
        &actor,
        "workspace.submit",
        "workspace",
        &id,
        Some(
            json!({ "submission_id": sid, "sealed_snapshot_id": sub.sealed_snapshot_id,
                     "review_deadline_unix": deadline }),
        ),
    )
    .await;
    Ok((StatusCode::CREATED, Json(view(&sub))))
}

/// `GET /submissions[?state=]` (tenant-scoped for non-admins)
pub(crate) async fn list_submissions(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<ListQuery>,
) -> AppResult<Json<Value>> {
    let state = q.state.as_deref().filter(|v| !v.is_empty());
    if let Some(v) = state {
        if ![
            store::SUBMITTED,
            store::APPROVED,
            store::REJECTED,
            store::PUBLISHED,
        ]
        .contains(&v)
        {
            return Err(AppError::Validation(
                "state must be submitted, approved, rejected or published".into(),
            ));
        }
    }
    let rows = store::list(
        &s.pool,
        tenant_scope(s.config.auth_required, &actor),
        state,
        None,
    )
    .await?;
    Ok(Json(Value::Array(rows.iter().map(view).collect())))
}

/// `GET /workspaces/{id}/submissions`
pub(crate) async fn list_workspace_submissions(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let w = workspaces::load(&s, &actor, &id).await?;
    let rows = store::list(&s.pool, None, None, Some(&w.id)).await?;
    Ok(Json(Value::Array(rows.iter().map(view).collect())))
}

/// `GET /submissions/{id}`
pub(crate) async fn get_submission(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    Ok(Json(view(&load(&s, &actor, &id).await?)))
}

/// `GET /submissions/{id}/changes` — base snapshot against sealed snapshot, a page at a time.
pub(crate) async fn submission_changes(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Query(q): Query<ChangesQuery>,
) -> AppResult<Json<Value>> {
    let sub = load(&s, &actor, &id).await?;
    let limit = q.limit.unwrap_or(DEFAULT_CHANGES);
    if !(1..=MAX_CHANGES).contains(&limit) {
        return Err(AppError::Validation(format!(
            "limit must be between 1 and {MAX_CHANGES}"
        )));
    }
    let gone = |what: &str| {
        AppError::Conflict(format!(
            "the {what} of submission {id} has been deleted; its changes cannot be listed"
        ))
    };
    let sealed = atlas_inventory::snapshots::get_snapshot(&s.pool, &sub.sealed_snapshot_id)
        .await?
        .ok_or_else(|| gone("sealed snapshot"))?;
    let base = atlas_inventory::snapshots::get_snapshot(&s.pool, &sub.base_snapshot_id)
        .await?
        .ok_or_else(|| gone("base snapshot"))?;
    let vol = atlas_inventory::get_volume(&s.pool, &sealed.volume_id)
        .await?
        .ok_or_else(|| gone("workspace volume"))?;
    let native = vol.backend_native_id.unwrap_or(vol.id);
    let NativeRef::Filesystem(native_fs) = native_volume_ref(&native) else {
        return Err(AppError::Validation(
            "changes are listed for filesystem workspaces; a block volume has no paths".into(),
        ));
    };
    let sealed_native = sealed
        .backend_native_id
        .clone()
        .unwrap_or_else(|| sealed.id.clone());
    let page = workspaces::native_driver(&s)?
        .filesystem_changes_between(&native, &sealed_native, q.cursor.as_deref(), limit)
        .await
        .map_err(|e| match e {
            DriverError::NotImplemented(why) => {
                AppError::Conflict(format!("this backend cannot list changes: {why}"))
            }
            e => driver_error(e),
        })?;
    workspaces::changes_body(page, &sub.workspace_id, &sealed.volume_id, native_fs, &base).map(Json)
}

/// The workspace of an undecided or unpublished submission, within its review deadline.
async fn held_workspace(s: &AppState, sub: &Submission) -> AppResult<ws_store::Workspace> {
    let w = ws_store::get(&s.pool, &sub.workspace_id)
        .await?
        .ok_or_else(|| {
            AppError::Conflict(format!("workspace {} no longer exists", sub.workspace_id))
        })?;
    if workspaces::now_unix() >= w.review_deadline_unix {
        return Err(AppError::Conflict(format!(
            "the review deadline of submission {} has passed",
            sub.id
        )));
    }
    Ok(w)
}

async fn decide(
    s: &AppState,
    actor: &Actor,
    id: &str,
    reason: Option<String>,
    approve: bool,
) -> AppResult<Json<Value>> {
    require_role(s.config.auth_required, actor, ROLE_OPERATOR)?;
    refuse_scoped(actor)?;
    let sub = load(s, actor, id).await?;
    // Without regard to case, as usernames are matched elsewhere.
    let me = actor.id.to_lowercase();
    if me == sub.submitted_by.to_lowercase() || me == sub.workspace_owner.to_lowercase() {
        return Err(AppError::Forbidden(
            "a submission is decided by someone other than its submitter and the workspace owner"
                .into(),
        ));
    }
    if sub.state != store::SUBMITTED {
        return Err(AppError::Conflict(format!(
            "submission {id} is {}; only a submitted one can be approved or rejected",
            sub.state
        )));
    }
    held_workspace(s, &sub).await?;
    let reason = reason
        .map(|r| r.trim().chars().take(MAX_TEXT_CHARS).collect::<String>())
        .filter(|r| !r.is_empty());
    let (to, workspace_to, action) = if approve {
        if atlas_inventory::snapshots::get_snapshot(&s.pool, &sub.sealed_snapshot_id)
            .await?
            .is_none()
        {
            return Err(AppError::Conflict(format!(
                "the sealed snapshot of submission {id} has been deleted; reject it instead"
            )));
        }
        (store::APPROVED, ws_store::APPROVED, "workspace.approve")
    } else {
        (store::REJECTED, ws_store::ACTIVE, "workspace.reject")
    };
    if !store::decide(
        &s.pool,
        id,
        &sub.workspace_id,
        to,
        workspace_to,
        &actor.id,
        reason.as_deref(),
        workspaces::now_unix(),
    )
    .await?
    {
        return Err(AppError::Conflict(format!(
            "submission {id} changed while it was being decided"
        )));
    }
    audit(
        s,
        Some(&sub.tenant_id),
        actor,
        action,
        "workspace",
        &sub.workspace_id,
        Some(json!({ "submission_id": id, "reason": reason })),
    )
    .await;
    Ok(Json(view(&load(s, actor, id).await?)))
}

/// `POST /submissions/{id}/approve`
pub(crate) async fn approve_submission(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<DecisionBody>,
) -> AppResult<Json<Value>> {
    decide(&s, &actor, &id, body.reason, true).await
}

/// `POST /submissions/{id}/reject` — the workspace goes back to `active`.
pub(crate) async fn reject_submission(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<DecisionBody>,
) -> AppResult<Json<Value>> {
    decide(&s, &actor, &id, body.reason, false).await
}

/// A publish that did not happen leaves the submission approved, so it can be tried again.
async fn release_publish(s: &AppState, workspace_id: &str) {
    let _ = ws_store::transition(
        &s.pool,
        workspace_id,
        &[ws_store::PUBLISHING],
        ws_store::APPROVED,
    )
    .await;
}

/// `POST /submissions/{id}/publish` — clone the approved sealed snapshot into a new filesystem.
pub(crate) async fn publish_submission(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<PublishBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    require_role(s.config.auth_required, &actor, ROLE_OPERATOR)?;
    refuse_scoped(&actor)?;
    let sub = load(&s, &actor, &id).await?;
    let name = body.name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(AppError::Validation(format!(
            "name must be 1 to {MAX_NAME_CHARS} characters"
        )));
    }
    if sub.state != store::APPROVED {
        return Err(AppError::Conflict(format!(
            "submission {id} is {}; only an approved one can be published",
            sub.state
        )));
    }
    held_workspace(&s, &sub).await?;
    let wid = sub.workspace_id.as_str();
    if !ws_store::transition(&s.pool, wid, &[ws_store::APPROVED], ws_store::PUBLISHING).await? {
        return Err(AppError::Conflict(format!(
            "submission {id} is already being published or has changed"
        )));
    }
    let volume_id = match workspaces::clone_base(&s, &actor, &sub.sealed_snapshot_id, name).await {
        Ok(v) => v,
        Err(e) => {
            release_publish(&s, wid).await;
            return Err(e);
        }
    };
    let recorded = store::finish_publish(&s.pool, &id, wid, &volume_id).await;
    if !matches!(recorded, Ok(true)) {
        let _ = workspaces::delete_clone(&s, &volume_id).await;
        release_publish(&s, wid).await;
        return Err(match recorded {
            Err(e) => e.into(),
            Ok(_) => AppError::Conflict(format!(
                "workspace {wid} was discarded while it was being published"
            )),
        });
    }
    audit(
        &s,
        Some(&sub.tenant_id),
        &actor,
        "workspace.publish",
        "workspace",
        wid,
        Some(json!({ "submission_id": id, "volume_id": volume_id, "name": name })),
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(view(&load(&s, &actor, &id).await?)),
    ))
}
