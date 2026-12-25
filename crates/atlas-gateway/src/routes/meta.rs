// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
use axum::{extract::State, http::StatusCode, Extension, Json};
use serde_json::{json, Value};

use super::util::CEPH_BACKEND_ID;
use crate::state::AppState;

/// `GET /metrics` — Atlas's own operational state in Prometheus text-exposition format, so a
/// Prometheus/Grafana stack can scrape the control plane itself. Requires an operator-or-admin
/// token with the `global` tenant (or the bootstrap admin token); viewers, tenant-confined and
/// MCP-scoped tokens get 403.
pub(crate) async fn prometheus_metrics(
    State(s): State<AppState>,
    Extension(actor): Extension<crate::auth::Actor>,
) -> Result<impl axum::response::IntoResponse, atlas_common::AppError> {
    use std::fmt::Write;
    // Fleet gauges with per-backend labels: platform operators only. The shipped Prometheus job
    // scrapes with the bootstrap admin token (deploy/observability/prometheus.yaml).
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    super::util::require_platform(&s, &actor, "scrape the fleet metrics")?;
    let mut out = String::with_capacity(1024);
    let summary = atlas_inventory::metrics_summary(&s.pool)
        .await
        .unwrap_or(Value::Null);
    let g = |o: &mut String, name: &str, help: &str, v: i64| {
        let _ = writeln!(o, "# HELP {name} {help}\n# TYPE {name} gauge\n{name} {v}");
    };
    let n = |k: &str| summary.get(k).and_then(|x| x.as_i64()).unwrap_or(0);
    let _ = writeln!(
        out,
        "# HELP atlas_build_info Atlas gateway build info.\n# TYPE atlas_build_info gauge\natlas_build_info{{version=\"{}\"}} 1",
        env!("CARGO_PKG_VERSION")
    );
    g(&mut out, "atlas_volumes", "Total volumes.", n("volumes"));
    g(
        &mut out,
        "atlas_snapshots",
        "Total snapshots.",
        n("snapshots"),
    );
    g(&mut out, "atlas_buckets", "Total buckets.", n("buckets"));
    g(&mut out, "atlas_backups", "Total backups.", n("backups"));
    g(&mut out, "atlas_pools", "Total pools.", n("pools"));
    g(&mut out, "atlas_clusters", "Total clusters.", n("clusters"));
    g(
        &mut out,
        "atlas_capacity_raw_bytes",
        "Raw cluster capacity (bytes).",
        n("raw_capacity_bytes"),
    );
    g(
        &mut out,
        "atlas_capacity_used_bytes",
        "Used cluster capacity (bytes).",
        n("used_capacity_bytes"),
    );
    // Jobs by state.
    if let Ok(states) = atlas_inventory::jobs::count_by_state(&s.pool).await {
        let _ = writeln!(
            out,
            "# HELP atlas_jobs Total jobs by state.\n# TYPE atlas_jobs gauge"
        );
        for (state, count) in states {
            let _ = writeln!(out, "atlas_jobs{{state=\"{state}\"}} {count}");
        }
    }
    // Open alerts.
    if let Ok(alerts) = atlas_inventory::alerts::list(&s.pool, Some("open")).await {
        g(
            &mut out,
            "atlas_alerts_open",
            "Open alerts.",
            alerts.len() as i64,
        );
    }
    // Per-backend breakdown (labelled by backend id + type).
    if let Ok(backends) = atlas_inventory::backend_breakdown(&s.pool).await {
        g(
            &mut out,
            "atlas_backends",
            "Registered backends.",
            backends.len() as i64,
        );
        let bn = |b: &Value, k: &str| b.get(k).and_then(|x| x.as_i64()).unwrap_or(0);
        let bs = |b: &Value, k: &str| b.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
        let _ = writeln!(
            out,
            "# HELP atlas_backend_volumes Volumes per backend.\n# TYPE atlas_backend_volumes gauge"
        );
        for b in &backends {
            let _ = writeln!(
                out,
                "atlas_backend_volumes{{backend=\"{}\",type=\"{}\"}} {}",
                bs(b, "backend_id"),
                bs(b, "backend_type"),
                bn(b, "volumes")
            );
        }
        let _ = writeln!(
            out,
            "# HELP atlas_backend_capacity_raw_bytes Raw capacity per backend.\n# TYPE atlas_backend_capacity_raw_bytes gauge"
        );
        for b in &backends {
            let _ = writeln!(
                out,
                "atlas_backend_capacity_raw_bytes{{backend=\"{}\",type=\"{}\"}} {}",
                bs(b, "backend_id"),
                bs(b, "backend_type"),
                bn(b, "raw_capacity_bytes")
            );
        }
    }
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        out,
    ))
}

/// The compiled Storage Center SPA (`crates/atlas-gateway/ui/dist`), embedded into the binary.
#[derive(rust_embed::Embed)]
#[folder = "ui/dist"]
struct Ui;

/// Serve an embedded UI asset by path; fall back to `index.html` for client-side routes.
pub(crate) async fn spa_handler(uri: axum::http::Uri) -> axum::response::Response {
    use axum::response::IntoResponse;
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    let (body, file) = match Ui::get(path) {
        Some(f) => (f.data, path.to_string()),
        None => match Ui::get("index.html") {
            Some(f) => (f.data, "index.html".to_string()),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    "UI not built — run `make ui` (or build the Docker image)",
                )
                    .into_response()
            }
        },
    };
    let mime = mime_guess::from_path(&file).first_or_octet_stream();
    (
        [
            (axum::http::header::CONTENT_TYPE, mime.as_ref()),
            (axum::http::header::CACHE_CONTROL, ui_cache_control(&file)),
        ],
        body.into_owned(),
    )
        .into_response()
}

/// Cache policy for an embedded UI file. Vite names everything under `assets/` with a content hash,
/// so it can be cached for a year; `index.html` (and the client-side-route fallback to it) must be
/// revalidated so a new release is picked up; other static files (icons, manifest) get a day.
fn ui_cache_control(file: &str) -> &'static str {
    if file.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else if file == "index.html" {
        "no-cache"
    } else {
        "public, max-age=86400"
    }
}

// ---- meta ----

pub(crate) async fn health() -> Json<Value> {
    Json(json!({ "status": "ok" }))
}

/// `GET /readyz` — readiness deep-check: probes the DB and the backend driver, and reports
/// Kubernetes attachment and workers. 503 only when the database cannot be read. An unreachable or
/// slow storage backend answers 200 with `"status": "degraded"`: the console and inventory are
/// served from the database, every replica shares the same backend, and depooling the gateway
/// would take away the view needed to fix it (under load, `ceph status` alone can exceed the probe).
pub(crate) async fn readyz(State(s): State<AppState>) -> (StatusCode, Json<Value>) {
    use atlas_common::config::CephDriverMode;

    let driver_mode = match s.config.ceph_driver_mode {
        CephDriverMode::Real => "real",
        CephDriverMode::Fake => "fake",
    };

    // DB reachable + migrated (a readable backend row proves both), and the actual backend driver
    // probed. Both bounded and concurrent, so the answer arrives within the kubelet's probe timeout.
    let limit = std::time::Duration::from_secs(3);
    let db = async {
        let query = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM storage_backends")
            .fetch_one(&s.pool);
        match tokio::time::timeout(limit, query).await {
            Ok(Ok(n)) => (true, format!("{n} backend(s)")),
            Ok(Err(e)) => (false, format!("query failed: {e}")),
            Err(_) => (false, "query timed out".into()),
        }
    };
    // Ok/Warn = reachable and serving (possibly degraded); Critical/Unknown/error/timeout = not.
    let driver = async {
        match s.driver_for(CEPH_BACKEND_ID) {
            Some(d) => match tokio::time::timeout(limit, d.health()).await {
                Ok(Ok(h)) => (
                    matches!(
                        h.status,
                        atlas_api_types::Health::Ok | atlas_api_types::Health::Warn
                    ),
                    format!("{:?}", h.status).to_lowercase(),
                ),
                Ok(Err(e)) => (false, format!("error: {e}")),
                Err(_) => (false, "probe timed out".into()),
            },
            None => (false, "no driver registered".into()),
        }
    };
    let ((db_ok, db_detail), (driver_ok, driver_status)) = tokio::join!(db, driver);
    let k8s_ok = s.k8s.is_some();

    // Worker heartbeats — reported for visibility, not gated (a single worker hiccup shouldn't depool
    // the read/inventory API). Stale = no beat within 5× the monitor interval + 30s.
    let interval = s.config.monitor_interval_secs.max(1);
    let stale_after = interval.saturating_mul(5).saturating_add(30);
    let workers: Vec<Value> = s
        .workers
        .ages()
        .into_iter()
        .map(|(name, age, own_interval)| {
            // A worker with its own declared interval is stale after two missed ticks (+30s).
            let limit =
                own_interval.map_or(stale_after, |i| i.saturating_mul(2).saturating_add(30));
            json!({ "worker": name, "age_secs": age, "stale": age > limit })
        })
        .collect();

    let (code, status) = readiness(db_ok, driver_ok);
    (
        code,
        Json(json!({
            "status": status,
            "components": {
                "database": { "ok": db_ok, "detail": db_detail },
                "ceph_driver": { "ok": driver_ok, "mode": driver_mode, "status": driver_status },
                "kubernetes": { "ok": k8s_ok, "detail": if k8s_ok { "attached" } else { "not attached" } },
                "workers": workers,
            },
        })),
    )
}

/// Only the database gates readiness; see [`readyz`].
fn readiness(db_ok: bool, driver_ok: bool) -> (StatusCode, &'static str) {
    match (db_ok, driver_ok) {
        (false, _) => (StatusCode::SERVICE_UNAVAILABLE, "not_ready"),
        (true, false) => (StatusCode::OK, "degraded"),
        (true, true) => (StatusCode::OK, "ready"),
    }
}

#[cfg(test)]
mod readiness_tests {
    use super::*;

    #[test]
    fn an_unreachable_backend_does_not_depool_the_gateway() {
        assert_eq!(readiness(true, true), (StatusCode::OK, "ready"));
        assert_eq!(readiness(true, false), (StatusCode::OK, "degraded"));
        for driver_ok in [true, false] {
            assert_eq!(
                readiness(false, driver_ok),
                (StatusCode::SERVICE_UNAVAILABLE, "not_ready")
            );
        }
    }
}

/// `GET /livez` — liveness: the process + async runtime are responsive. Always 200 (a wedged runtime
/// simply won't answer). Distinct from `/readyz`, which gates traffic on dependencies. Wire k8s
/// livenessProbe here (restart on failure) and readinessProbe at `/readyz`.
pub(crate) async fn livez() -> (StatusCode, Json<Value>) {
    (StatusCode::OK, Json(json!({ "status": "alive" })))
}

pub(crate) async fn version() -> Json<Value> {
    Json(json!({
        "name": "atlas-gateway",
        "version": env!("CARGO_PKG_VERSION"),
        "api": "v1",
    }))
}

/// `GET /doctor` — operator one-pager: readiness, inventory rollup, open alerts and jobs by state.
/// Unauthenticated like `/readyz`. Always returns 200 with `ok` so a probe can scrape the body;
/// use `/readyz` when you need a 503 for kubelet. The install checks name cluster resources and
/// probe live backends, so with auth on they are only on `/api/atlas/v1/doctor`.
pub(crate) async fn doctor(State(s): State<AppState>) -> Json<Value> {
    let mut report = doctor_report(&s).await;
    if s.config.auth_required {
        report["checks_hint"] = json!(
            "install checks need a platform operator token: GET /api/atlas/v1/doctor (atlasctl doctor --token ...)"
        );
    } else {
        add_checks(&s, &mut report).await;
    }
    Json(report)
}

/// `GET /api/atlas/v1/doctor` — `/doctor` plus the install checks, for platform operators.
pub(crate) async fn doctor_full(
    State(s): State<AppState>,
    Extension(actor): Extension<crate::auth::Actor>,
) -> Result<Json<Value>, atlas_common::AppError> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    super::util::require_platform(&s, &actor, "run the install checks")?;
    let mut report = doctor_report(&s).await;
    add_checks(&s, &mut report).await;
    Ok(Json(report))
}

pub(super) async fn add_checks(s: &AppState, report: &mut Value) {
    let checks = crate::doctor::run_checks(s).await;
    report["checks_summary"] = crate::doctor::summarize(&checks);
    report["checks"] = json!(checks);
}

pub(super) async fn doctor_report(s: &AppState) -> Value {
    let (_, Json(ready)) = readyz(State(s.clone())).await;
    // The report's `ok` still means everything it probed is healthy, backend included.
    let ready_ok = ready["status"] == "ready";

    let summary = atlas_inventory::metrics_summary(&s.pool)
        .await
        .unwrap_or(Value::Null);
    let open_alerts = atlas_inventory::alerts::count_open(&s.pool)
        .await
        .unwrap_or(0);
    let jobs = match atlas_inventory::jobs::count_by_state(&s.pool).await {
        Ok(rows) => {
            let mut m = serde_json::Map::new();
            for (state, count) in rows {
                m.insert(state, json!(count));
            }
            Value::Object(m)
        }
        Err(_) => Value::Object(serde_json::Map::new()),
    };
    let backends = atlas_inventory::backend_breakdown(&s.pool)
        .await
        .unwrap_or_default();

    json!({
        "ok": ready_ok,
        "product": "atlas",
        "version": env!("CARGO_PKG_VERSION"),
        "api": "v1",
        "ready": ready,
        "inventory": {
            "volumes": summary.get("volumes").cloned().unwrap_or(json!(0)),
            "snapshots": summary.get("snapshots").cloned().unwrap_or(json!(0)),
            "buckets": summary.get("buckets").cloned().unwrap_or(json!(0)),
            "backups": summary.get("backups").cloned().unwrap_or(json!(0)),
            "pools": summary.get("pools").cloned().unwrap_or(json!(0)),
            "clusters": summary.get("clusters").cloned().unwrap_or(json!(0)),
            "raw_capacity_bytes": summary.get("raw_capacity_bytes").cloned().unwrap_or(json!(0)),
            "used_capacity_bytes": summary.get("used_capacity_bytes").cloned().unwrap_or(json!(0)),
        },
        "alerts_open": open_alerts,
        "jobs_by_state": jobs,
        "backends": backends,
    })
}

#[cfg(test)]
mod ui_cache_tests {
    use super::ui_cache_control;

    #[test]
    fn hashed_assets_are_immutable_and_the_shell_revalidates() {
        assert_eq!(
            ui_cache_control("assets/index-Ddnw7CcE.js"),
            "public, max-age=31536000, immutable"
        );
        assert_eq!(ui_cache_control("index.html"), "no-cache");
        assert_eq!(ui_cache_control("atlas-icon.svg"), "public, max-age=86400");
    }
}
