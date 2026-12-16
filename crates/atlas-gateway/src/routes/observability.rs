// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
use axum::{
    extract::{Path, Query, State},
    Extension, Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use atlas_common::{ids, AppError, AppResult};

use super::util::csv_field;
use crate::auth::Actor;
use crate::state::AppState;

/// `GET /metrics/summary` — fleet capacity/I-O rollup. A tenant-confined caller gets the same shape
/// computed from its own volumes, snapshots, buckets and backups, with the shared-infrastructure
/// figures (capacity, pools, client I/O, recovery) zeroed, so the Overview still renders.
pub(crate) async fn metrics_summary(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> AppResult<Json<Value>> {
    Ok(Json(match super::util::confined_tenant(&s, &actor) {
        Some(tenant) => atlas_inventory::metrics_summary_for_tenant(&s.pool, tenant).await?,
        None => atlas_inventory::metrics_summary(&s.pool).await?,
    }))
}

#[derive(Debug, Deserialize)]
pub(crate) struct MetricQuery {
    prefix: Option<String>,
}

/// `GET /metrics/ceph[?prefix=ceph_osd]` — latest Ceph metrics scraped from the mgr Prometheus module.
/// Shared infrastructure: refused to a tenant-confined caller.
pub(crate) async fn metrics_ceph(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<MetricQuery>,
) -> AppResult<Json<Value>> {
    super::util::require_platform(&s, &actor, "read the Ceph metrics")?;
    Ok(Json(json!(
        atlas_inventory::metrics::list(&s.pool, q.prefix.as_deref()).await?
    )))
}

#[derive(Debug, Deserialize)]
pub(crate) struct HistoryQuery {
    minutes: Option<i64>,
}

/// `GET /metrics/history[?minutes=60]` — persisted capacity/IO/job time-series for trend charts.
/// The series is fleet-wide, so a tenant-confined caller gets an empty one (the trend charts then
/// fall back to their live samples) rather than the fleet's capacity and I/O history.
pub(crate) async fn metrics_history(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<HistoryQuery>,
) -> AppResult<Json<Value>> {
    if super::util::confined_tenant(&s, &actor).is_some() {
        return Ok(Json(json!([])));
    }
    let minutes = q.minutes.unwrap_or(60).clamp(1, 2880);
    Ok(Json(json!(
        atlas_inventory::metrics::history(&s.pool, minutes).await?
    )))
}

/// `GET /metrics/forecast[?minutes=1440]` — least-squares projection of days-until-full.
/// Fleet-wide capacity; a tenant-confined caller gets the "no data" shape (no samples, no days to
/// full) rather than the fleet's fill level.
pub(crate) async fn metrics_forecast(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<HistoryQuery>,
) -> AppResult<Json<Value>> {
    if super::util::confined_tenant(&s, &actor).is_some() {
        return Ok(Json(json!({
            "samples": 0,
            "window_minutes": q.minutes.unwrap_or(1440).clamp(1, 20160),
            "used_capacity_bytes": 0,
            "raw_capacity_bytes": 0,
            "growth_bytes_per_day": 0.0,
            "days_to_full": null,
        })));
    }
    let minutes = q.minutes.unwrap_or(1440).clamp(1, 20160);
    Ok(Json(
        atlas_inventory::metrics::forecast(&s.pool, minutes).await?,
    ))
}

#[derive(Debug, Deserialize)]
pub(crate) struct AlertQuery {
    state: Option<String>,
}

/// `GET /alerts[?state=open]` — alerts produced by the monitor worker (PDF §15.2).
pub(crate) async fn list_alerts(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<AlertQuery>,
) -> AppResult<Json<Value>> {
    Ok(Json(json!(
        atlas_inventory::alerts::list_for(
            &s.pool,
            q.state.as_deref(),
            super::util::confined_tenant(&s, &actor),
        )
        .await?
    )))
}

/// `POST /alerts/evaluate` — run the alert rules on demand (also runs on the monitor interval).
/// Operator and above (it does fleet-wide work). The rules are global and idempotent, so a tenant
/// operator may run them, but the open-alert count it gets back is its own alerts, not the fleet's.
pub(crate) async fn evaluate_alerts(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    atlas_monitor::evaluate(&s.pool).await?;
    let open = match super::util::confined_tenant(&s, &actor) {
        Some(t) => atlas_inventory::alerts::list_for(&s.pool, Some("open"), Some(t))
            .await?
            .len() as i64,
        None => atlas_inventory::alerts::count_open(&s.pool).await?,
    };
    Ok(Json(json!({ "evaluated": true, "open_alerts": open })))
}

/// `POST /alerts/{id}/ack` — operator acknowledges an alert (records who saw it; not a resolve).
pub(crate) async fn ack_alert(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    super::util::require_alert(&s, &actor, &id).await?;
    if !atlas_inventory::alerts::acknowledge(&s.pool, &id, &actor.id).await? {
        return Err(AppError::NotFound(format!("alert {id}")));
    }
    let _ = atlas_inventory::audit::record(
        &s.pool,
        None,
        &actor.id,
        "alert.ack",
        "alert",
        &id,
        "success",
        None,
        None,
    )
    .await;
    Ok(Json(json!({ "id": id, "acknowledged_by": actor.id })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct AckProposeBody {
    #[serde(default)]
    reason: String,
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// `POST /alerts/{id}/ack/propose` — first operator asks to acknowledge an alert. The alert stays
/// unacknowledged until a different operator confirms. `POST /alerts/{id}/ack` is unchanged.
pub(crate) async fn propose_ack_alert(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<AckProposeBody>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    super::util::require_alert(&s, &actor, &id).await?;
    let reason = body.reason.trim();
    if reason.chars().count() > 512 {
        return Err(AppError::Validation(
            "reason must be at most 512 characters".into(),
        ));
    }
    if !atlas_inventory::alerts::exists(&s.pool, &id).await? {
        return Err(AppError::NotFound(format!("alert {id}")));
    }
    let proposal_id = ids::proposal_id();
    let expires_unix = unix_now().saturating_add(atlas_inventory::proposals::TTL_SECS);
    atlas_inventory::proposals::insert(
        &s.pool,
        &proposal_id,
        atlas_inventory::proposals::KIND_ACK,
        &id,
        &actor.tenant_id,
        &actor.id,
        reason,
        expires_unix,
    )
    .await?;
    let _ = atlas_inventory::audit::record(
        &s.pool,
        None,
        &actor.id,
        "alert.ack.proposed",
        "alert",
        &id,
        "proposed",
        Some(json!({ "proposal_id": proposal_id })),
        None,
    )
    .await;
    Ok(Json(json!({
        "proposal_id": proposal_id,
        "alert_id": id,
        "expires_unix": expires_unix,
        "state": "pending",
    })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct AckConfirmBody {
    proposal_id: String,
}

/// `POST /alerts/{id}/ack/confirm` — a second operator acknowledges the alert.
pub(crate) async fn confirm_ack_alert(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<AckConfirmBody>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    super::util::require_alert(&s, &actor, &id).await?;
    atlas_inventory::proposals::begin_confirm(
        &s.pool,
        &body.proposal_id,
        atlas_inventory::proposals::KIND_ACK,
        &id,
        &actor.id,
        unix_now(),
    )
    .await
    .map_err(super::volumes::proposal_error)?;
    if !atlas_inventory::alerts::acknowledge(&s.pool, &id, &actor.id).await? {
        let _ = atlas_inventory::proposals::abort(&s.pool, &body.proposal_id).await;
        return Err(AppError::NotFound(format!("alert {id}")));
    }
    atlas_inventory::proposals::finish(&s.pool, &body.proposal_id).await?;
    let _ = atlas_inventory::audit::record(
        &s.pool,
        None,
        &actor.id,
        "alert.ack",
        "alert",
        &id,
        "success",
        Some(json!({ "proposal_id": body.proposal_id, "two_person": true })),
        None,
    )
    .await;
    Ok(Json(json!({
        "id": id,
        "acknowledged_by": actor.id,
        "proposal_id": body.proposal_id,
    })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct SilenceQuery {
    /// Silence window in seconds (default 1h, capped at 30d).
    pub(crate) secs: Option<i64>,
}

/// `POST /alerts/{id}/silence[?secs=]` — suppress webhook notification for a window; the condition
/// keeps being tracked and still shows in `/alerts`.
pub(crate) async fn silence_alert(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Query(q): Query<SilenceQuery>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    super::util::require_alert(&s, &actor, &id).await?;
    let secs = q.secs.unwrap_or(3600).clamp(1, 30 * 24 * 3600);
    if !atlas_inventory::alerts::silence(&s.pool, &id, secs).await? {
        return Err(AppError::NotFound(format!("alert {id}")));
    }
    let _ = atlas_inventory::audit::record(
        &s.pool,
        None,
        &actor.id,
        "alert.silence",
        "alert",
        &id,
        "success",
        None,
        Some(json!({ "secs": secs })),
    )
    .await;
    Ok(Json(json!({ "id": id, "silenced_secs": secs })))
}

/// `POST /alerts/{id}/resolve` — operator override to resolve an open alert.
pub(crate) async fn resolve_alert(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    super::util::require_alert(&s, &actor, &id).await?;
    if !atlas_inventory::alerts::resolve_manual(&s.pool, &id).await? {
        return Err(AppError::NotFound(format!("open alert {id}")));
    }
    let _ = atlas_inventory::audit::record(
        &s.pool,
        None,
        &actor.id,
        "alert.resolve",
        "alert",
        &id,
        "success",
        None,
        None,
    )
    .await;
    Ok(Json(json!({ "id": id, "state": "resolved" })))
}
// ---- jobs ----

#[derive(Debug, Deserialize)]
pub(crate) struct JobsQuery {
    state: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

/// `GET /jobs[?state=&limit=&offset=]` — newest first. Without `limit` the newest 100 are returned,
/// as before; `limit` goes up to 1000. `X-Total-Count` is the true number of jobs matching `state`
/// (counted in SQL), not just the rows fetched.
pub(crate) async fn list_jobs(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<JobsQuery>,
) -> AppResult<axum::response::Response> {
    let page = super::util::Page {
        limit: q.limit,
        offset: q.offset,
    };
    // Validate first so a bad value is a 400 rather than a clamped query.
    page.validate()?;
    let (jobs, total) = atlas_inventory::jobs::list_jobs_page(
        &s.pool,
        crate::auth::tenant_scope(s.config.auth_required, &actor),
        q.state.as_deref(),
        page.limit.unwrap_or(100),
        page.offset_or_zero(),
    )
    .await?;
    Ok(super::util::counted_json(jobs, total))
}

/// A job the actor may see; 404 otherwise.
async fn visible_job(
    s: &AppState,
    actor: &Actor,
    id: &str,
) -> AppResult<atlas_api_types::JobRecord> {
    let job = atlas_inventory::jobs::get_job(&s.pool, id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("job {id}")))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        actor,
        &job.tenant_id,
        format!("job {id}"),
    )?;
    Ok(job)
}

pub(crate) async fn get_job(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    Ok(Json(json!(visible_job(&s, &actor, &id).await?)))
}

/// `POST /jobs/{id}/cancel` — the operator escape hatch for a wedged job. The job engine's worker
/// is single-threaded (PDF-aligned ordering guarantee), so a job stuck inside a shelled-out
/// `ceph`/`rbd` call that never errors or returns (e.g. `rbd migration prepare` against a degraded
/// pool — verified live) blocks every other job on the gateway for up to the 2h default
/// `ATLAS_JOB_TIMEOUT_SECS`, for every tenant, with no prior recovery path short of finding and
/// killing the underlying OS process inside the pod by hand. `409` if the job is already terminal.
pub(crate) async fn cancel_job(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_ADMIN)?;
    let job = atlas_inventory::jobs::get_job(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("job {id}")))?;
    if job.state == "succeeded" || job.state == "failed" {
        return Err(AppError::Conflict(format!(
            "job {id} is already {}",
            job.state
        )));
    }
    let cancelled = s.jobs.cancel_job(&id).await?;
    if !cancelled {
        return Err(AppError::Conflict(format!(
            "job {id} could not be cancelled (already terminal)"
        )));
    }
    let _ = atlas_inventory::audit::record(
        &s.pool,
        None,
        &actor.id,
        "job.cancel",
        "job",
        &id,
        "success",
        None,
        None,
    )
    .await;
    Ok(Json(json!({ "id": id, "cancelled": true })))
}

/// `GET /jobs/{id}/watch` — Server-Sent Events; emits the job on each state change until terminal
/// (REST parity with the gRPC `WatchJob` stream).
pub(crate) async fn watch_job_sse(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> axum::response::sse::Sse<
    impl tokio_stream::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>,
> {
    use axum::response::sse::{Event, KeepAlive, Sse};
    let pool = s.pool.clone();
    let scope = crate::auth::tenant_scope(s.config.auth_required, &actor).map(str::to_string);
    let stream = async_stream::stream! {
        let mut last = String::new();
        for _ in 0..240 {
            match atlas_inventory::jobs::get_job(&pool, &id).await.map(|j| {
                j.filter(|j| scope.as_deref().is_none_or(|t| j.tenant_id == t))
            }) {
                Ok(Some(j)) => {
                    let terminal = j.state == "succeeded" || j.state == "failed";
                    if j.state != last {
                        last = j.state.clone();
                        let data = serde_json::to_string(&j).unwrap_or_default();
                        yield Ok(Event::default().event("job").data(data));
                    }
                    if terminal {
                        break;
                    }
                }
                Ok(None) => {
                    yield Ok(Event::default().event("error").data(format!("job {id} not found")));
                    break;
                }
                Err(e) => {
                    yield Ok(Event::default().event("error").data(e.to_string()));
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        }
    };
    Sse::new(stream).keep_alive(KeepAlive::default())
}
#[derive(Debug, Deserialize)]
pub(crate) struct AuditQuery {
    actor: Option<String>,
    action: Option<String>,
    resource_type: Option<String>,
    resource_id: Option<String>,
    /// Only rows made under this agent run id.
    run_id: Option<String>,
    limit: Option<i64>,
}
pub(crate) async fn list_audit(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<AuditQuery>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    if let Some(r) = q.run_id.as_deref() {
        if !atlas_inventory::audit::valid_run_id(r) {
            return Err(AppError::Validation("run_id is not a valid run id".into()));
        }
    }
    let mut rows = atlas_inventory::audit::list_by_run(
        &s.pool,
        q.actor.as_deref(),
        q.action.as_deref(),
        q.resource_type.as_deref(),
        q.resource_id.as_deref(),
        q.run_id.as_deref(),
        q.limit.unwrap_or(100),
    )
    .await?;
    confine_rows(&mut rows, super::util::confined_tenant(&s, &actor));
    Ok(Json(json!(rows)))
}

/// `GET /audit.csv` — export the audit trail as CSV (operator; for SIEM / compliance archival).
pub(crate) async fn export_audit_csv(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> AppResult<axum::response::Response> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let mut rows = atlas_inventory::audit::list(&s.pool, None, None, None, None, 1000).await?;
    confine_rows(&mut rows, super::util::confined_tenant(&s, &actor));
    let mut csv = String::from("created_at,actor_id,action,resource_type,resource_id,status\n");
    for r in &rows {
        csv.push_str(&format!(
            "{},{},{},{},{},{}\n",
            csv_field(r, "created_at"),
            csv_field(r, "actor_id"),
            csv_field(r, "action"),
            csv_field(r, "resource_type"),
            csv_field(r, "resource_id"),
            csv_field(r, "status"),
        ));
    }
    use axum::response::IntoResponse;
    Ok(([(axum::http::header::CONTENT_TYPE, "text/csv")], csv).into_response())
}

/// Keep only the confined tenant's rows; a row that names no tenant is the platform's.
fn confine_rows(rows: &mut Vec<Value>, tenant: Option<&str>) {
    if let Some(t) = tenant {
        rows.retain(|r| r["tenant_id"].as_str() == Some(t));
    }
}

/// `GET /chargeback` — per-tenant usage + optional cost (showback). Rate from
/// `ATLAS_CHARGEBACK_USD_PER_GIB_MONTH` (0 = usage only). Point-in-time snapshot.
pub(crate) async fn chargeback(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let rate: f64 = std::env::var("ATLAS_CHARGEBACK_USD_PER_GIB_MONTH")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.0);
    let gib = 1024.0 * 1024.0 * 1024.0;
    let own = super::util::confined_tenant(&s, &actor);
    let tenants: Vec<Value> = atlas_inventory::tenants::list_overview(&s.pool)
        .await?
        .into_iter()
        .filter(|t| own.is_none_or(|own| t.tenant_id == own))
        .map(|t| {
            let used_gib = t.used_bytes as f64 / gib;
            json!({
                "tenant_id": t.tenant_id,
                "used_bytes": t.used_bytes,
                "used_gib": (used_gib * 100.0).round() / 100.0,
                "volume_count": t.volume_count,
                "quota_bytes": t.max_bytes,
                "estimated_usd_month": (used_gib * rate * 100.0).round() / 100.0,
            })
        })
        .collect();
    Ok(Json(
        json!({ "usd_per_gib_month": rate, "tenants": tenants }),
    ))
}

/// `GET /policy-drift` — volumes whose applied StorageClass no longer matches their policy (or whose
/// policy was deleted). Day-2 governance: catch configuration drift from the intended policy.
pub(crate) async fn policy_drift(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let mut drift = atlas_inventory::list_policy_drift(&s.pool).await?;
    confine_rows(&mut drift, super::util::confined_tenant(&s, &actor));
    Ok(Json(json!({ "drift": drift, "count": drift.len() })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct EventsQuery {
    limit: Option<i64>,
}

/// `GET /events[?limit=100]` — unified activity feed (jobs + audit + alerts), newest first.
/// Operator-gated because it surfaces audit records.
pub(crate) async fn list_events(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<EventsQuery>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let rows = atlas_inventory::events::feed_for(
        &s.pool,
        q.limit.unwrap_or(100),
        super::util::confined_tenant(&s, &actor),
    )
    .await?;
    Ok(Json(json!(rows)))
}
