// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Guided OSD replacement against the fake Ceph driver (osd.0-1 on node01, 2-3 on node02, 4-5 on
//! node03, osd.3 down): the refusal paths, and one run up to waiting for the new disk.

use std::net::SocketAddr;

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};
use serde_json::{json, Value};

mod common;

const SECRET: &str = "osd-replacement-test-secret-key-32-bytes";

/// The gateway runs one replacement step at a time per process, and these tests share one process:
/// those that advance a replacement take turns, or they would answer each other with 409.
static STEPS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Spawn a gateway with auth enabled; returns its base URL and a handle to the inventory pool for
/// seeding fixtures directly.
async fn spawn_auth(secret: &str) -> (SocketAddr, sqlx::AnyPool) {
    let database_url = common::fresh_database_url("osd-replacement").await;
    let config = Config {
        bind_addr: "127.0.0.1:0".into(),
        grpc_addr: "127.0.0.1:0".into(),
        database_url,
        ceph_driver_mode: CephDriverMode::Fake,
        kubeconfig_path: None,
        jwt_secret: secret.into(),
        jwt_secret_previous: None,
        auth_required: true,
        bootstrap_admin_token: None,
        admin_username: "admin".into(),
        admin_password: String::new(),
        monitor_interval_secs: 0,
        ceph_prometheus_url: None,
        alert_webhook_url: None,
        backup_keep: 0,
        backup_max_age_secs: 0,
        rgw_public_endpoint: None,
        snapshot_tick_secs: 0,
        databridge_reconcile_secs: 0,
        job_poll_secs: 0,
        job_stale_secs: 0,
        https_addr: None,
        tls_cert_path: None,
        tls_key_path: None,
        tls_self_signed: false,
        disable_http: false,
        nfs_enable: false,
        nfs_server: None,
        nfs_exports: Vec::new(),
        nfs_driver_mode: atlas_common::config::DriverMode::Fake,
        zfs_enable: false,
        zfs_host: None,
        zfs_pools: Vec::new(),
        zfs_driver_mode: atlas_common::config::DriverMode::Fake,
        san_enable: false,
        san_server: None,
        san_targets: Vec::new(),
        san_driver_mode: atlas_common::config::DriverMode::Fake,
        cloudblock_enable: false,
        cloudblock_server: None,
        cloudblock_targets: Vec::new(),
        cloudblock_driver_mode: atlas_common::config::DriverMode::Fake,
        oidc: None,
        rook_namespace: "rook-ceph".into(),
        rook_cluster_name: "rook-ceph".into(),
        dr_dataplane_verified: false,
    };
    let state = build_state(
        config,
        BuildOptions {
            enable_k8s: false,
            initial_discovery: false,
            enable_monitor: false,
        },
    )
    .await
    .unwrap();
    let pool = state.pool.clone();
    let app = routes::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, pool)
}

fn token(role: &str, tenant: &str) -> String {
    atlas_gateway::auth::mint_token(SECRET, "u", role, tenant, 3600)
        .unwrap()
        .0
}

struct Api {
    base: String,
    token: String,
}

impl Api {
    async fn get(&self, path: &str) -> (u16, Value) {
        let r = reqwest::Client::new()
            .get(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let r = reqwest::Client::new()
            .post(format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .json(&body)
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap_or(Value::Null))
    }

    async fn start(&self, osd: i64, host: &str) -> (u16, Value) {
        self.post(
            "/osd-replacements",
            json!({ "osd_id": osd, "confirm": format!("replace osd.{osd} on {host}") }),
        )
        .await
    }

    async fn advance(&self, id: &str, step: &str, confirm: &str) -> u16 {
        self.post(
            &format!("/osd-replacements/{id}/advance"),
            json!({ "step": step, "confirm": confirm }),
        )
        .await
        .0
    }
}

async fn admin() -> Api {
    let (addr, _) = spawn_auth(SECRET).await;
    Api {
        base: format!("http://{addr}/api/atlas/v1"),
        token: token("admin", "global"),
    }
}

#[tokio::test]
async fn only_an_admin_may_look_or_start() {
    let (addr, _) = spawn_auth(SECRET).await;
    for role in ["viewer", "operator"] {
        let api = Api {
            base: format!("http://{addr}/api/atlas/v1"),
            token: token(role, "global"),
        };
        assert_eq!(api.get("/osd-replacements").await.0, 403, "{role}");
        assert_eq!(api.get("/osd-replacements/plan?osd_id=3").await.0, 403);
        assert_eq!(api.start(3, "node02").await.0, 403);
        assert_eq!(api.advance("x", "purge", "purge osd.3").await, 403);
    }
}

#[tokio::test]
async fn starting_needs_the_typed_phrase_and_only_one_runs() {
    let api = admin().await;
    let (code, plan) = api.get("/osd-replacements/plan?osd_id=3").await;
    assert_eq!(code, 200, "{plan}");
    assert_eq!(plan["host"], "node02");
    assert_eq!(plan["devices"], json!(["nvme1n1"]));
    assert_eq!(api.get("/osd-replacements/plan?osd_id=99").await.0, 404);

    let wrong = json!({ "osd_id": 3, "confirm": "yes" });
    assert_eq!(api.post("/osd-replacements", wrong).await.0, 400);
    assert_eq!(api.start(3, "node02").await.0, 201);
    assert_eq!(api.start(2, "node02").await.0, 409);
}

#[tokio::test]
async fn an_osd_that_is_not_ok_to_stop_is_not_marked_out() {
    let _turn = STEPS.lock().await;
    let api = admin().await;
    let (code, r) = api.start(0, "node01").await;
    assert_eq!(code, 201, "{r}");
    let id = r["id"].as_str().unwrap();
    assert_eq!(api.advance(id, "mark_out", "out osd.0").await, 409);
    let (_, now) = api.get(&format!("/osd-replacements/{id}")).await;
    assert_eq!(now["stage"], "mark_out");
    assert_eq!(now["check"]["ready"], false);
}

#[tokio::test]
async fn an_osd_that_is_still_up_never_reaches_the_purge() {
    let _turn = STEPS.lock().await;
    let api = admin().await;
    let (_, r) = api.start(2, "node02").await;
    let id = r["id"].as_str().unwrap();
    assert_eq!(api.advance(id, "mark_out", "out osd.2").await, 200);
    assert_eq!(api.advance(id, "drain", "").await, 200);
    assert_eq!(api.advance(id, "stop_daemons", "stopped osd.2").await, 409);
    // Skipping ahead is refused too.
    assert_eq!(api.advance(id, "purge", "purge osd.2").await, 409);
}

#[tokio::test]
async fn steps_run_in_order_with_their_phrases_until_a_new_disk_appears() {
    let _turn = STEPS.lock().await;
    let api = admin().await;
    let (_, r) = api.start(3, "node02").await;
    let id = r["id"].as_str().unwrap().to_string();
    assert_eq!(api.advance(&id, "mark_out", "out osd.2").await, 400);
    assert_eq!(api.advance(&id, "mark_out", "out osd.3").await, 200);
    // A repeated request does not run the next step.
    assert_eq!(api.advance(&id, "mark_out", "out osd.3").await, 409);
    assert_eq!(api.advance(&id, "drain", "").await, 200);
    assert_eq!(api.advance(&id, "stop_daemons", "stopped osd.3").await, 200);
    assert_eq!(api.advance(&id, "purge", "").await, 400);
    assert_eq!(api.advance(&id, "purge", "purge osd.3").await, 200);
    assert_eq!(api.advance(&id, "swap_disk", "swapped osd.3").await, 200);
    assert_eq!(api.advance(&id, "verify", "").await, 409);

    let abort = format!("/osd-replacements/{id}/abort");
    assert_eq!(api.post(&abort, json!({ "confirm": "no" })).await.0, 400);
    let (code, done) = api.post(&abort, json!({ "confirm": "abort osd.3" })).await;
    assert_eq!(code, 200, "{done}");
    assert_eq!(done["active"], false);
    assert_eq!(api.advance(&id, "verify", "").await, 409);
    // The slot is free again.
    assert_eq!(api.start(2, "node02").await.0, 201);
}

#[tokio::test]
async fn stop_commands_are_offered_and_destructive_steps_are_audited() {
    let _turn = STEPS.lock().await;
    let (addr, pool) = spawn_auth(SECRET).await;
    let api = Api {
        base: format!("http://{addr}/api/atlas/v1"),
        token: token("admin", "global"),
    };
    let (_, r) = api.start(3, "node02").await;
    let id = r["id"].as_str().unwrap();
    assert_eq!(api.advance(id, "mark_out", "out osd.3").await, 200);
    assert_eq!(api.advance(id, "drain", "").await, 200);
    let (_, now) = api.get(&format!("/osd-replacements/{id}")).await;
    assert_eq!(
        now["next"]["commands"].as_array().unwrap().len(),
        2,
        "{now}"
    );

    let started: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM storage_audit_logs
         WHERE action='ceph.osd.replace.mark_out' AND status='started'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(started, 1);
}
