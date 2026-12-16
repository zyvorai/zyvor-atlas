// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Console users with a tenant: `POST /auth/users` takes an optional `tenant_id`, login mints a
//! tenant-confined token for it. Auth on.

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};
use serde_json::Value;

mod common;

/// A password made up at run time, so none is written into the source.
fn admin_password() -> &'static str {
    static PASSWORD: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    PASSWORD.get_or_init(|| format!("{:032x}", rand::random::<u128>()))
}

async fn spawn_auth(secret: &str) -> String {
    let bootstrap: Option<&str> = None;
    let database_url = common::fresh_database_url("console_user_tenant").await;
    let config = Config {
        bind_addr: "127.0.0.1:0".into(),
        grpc_addr: "127.0.0.1:0".into(),
        database_url,
        ceph_driver_mode: CephDriverMode::Fake,
        kubeconfig_path: None,
        jwt_secret: secret.into(),
        jwt_secret_previous: None,
        auth_required: true,
        bootstrap_admin_token: bootstrap.map(|s| s.to_string()),
        admin_username: "admin".into(),
        admin_password: admin_password().into(),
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
    let app = routes::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

const SECRET: &str = "gov-test-secret-key-at-least-32-bytes!!";

struct Env {
    base: String,
    c: reqwest::Client,
    admin: String,
}

async fn env() -> Env {
    let base = format!("{}/api/atlas/v1", spawn_auth(SECRET).await);
    let c = reqwest::Client::new();
    let admin: Value = c
        .post(format!("{base}/auth/login"))
        .json(&serde_json::json!({ "username": "admin", "password": admin_password() }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let admin = admin["token"].as_str().unwrap().to_string();
    Env { base, c, admin }
}

impl Env {
    async fn create(&self, token: &str, body: Value) -> reqwest::Response {
        self.c
            .post(format!("{}/auth/users", self.base))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap()
    }
    async fn login(&self, user: &str, pass: &str) -> Value {
        self.c
            .post(format!("{}/auth/login", self.base))
            .json(&serde_json::json!({ "username": user, "password": pass }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }
    async fn get(&self, token: &str, path: &str) -> reqwest::Response {
        self.c
            .get(format!("{}{path}", self.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn tenant_user_gets_confined_session() {
    let e = env().await;
    let r = e
        .create(
            &e.admin,
            serde_json::json!({ "username": "acme-ops", "password": "Throwaway-1234", "role": "operator", "tenant_id": " acme " }),
        )
        .await;
    assert_eq!(r.status(), 201);
    let created: Value = r.json().await.unwrap();
    assert_eq!(created["tenant_id"], "acme");

    let listed: Value = e.get(&e.admin, "/auth/users").await.json().await.unwrap();
    assert!(listed
        .as_array()
        .unwrap()
        .iter()
        .any(|u| u["username"] == "acme-ops" && u["tenant_id"] == "acme"));

    let login = e.login("acme-ops", "Throwaway-1234").await;
    assert_eq!(login["tenant_id"], "acme");
    assert_eq!(login["role"], "operator");
    let tok = login["token"].as_str().unwrap();

    let clusters: Value = e.get(tok, "/clusters").await.json().await.unwrap();
    assert_eq!(clusters, serde_json::json!([]));
    assert_eq!(e.get(tok, "/ceph/status").await.status(), 403);
    // Admin still sees platform infrastructure.
    assert_eq!(e.get(&e.admin, "/ceph/status").await.status(), 200);
}

#[tokio::test]
async fn tenant_user_cannot_create_users() {
    let e = env().await;
    e.create(
        &e.admin,
        serde_json::json!({ "username": "acme-ops", "password": "Throwaway-1234", "role": "operator", "tenant_id": "acme" }),
    )
    .await;
    let tok = e.login("acme-ops", "Throwaway-1234").await["token"]
        .as_str()
        .unwrap()
        .to_string();
    let r = e
        .create(
            &tok,
            serde_json::json!({ "username": "x", "password": "Throwaway-1234", "tenant_id": "other" }),
        )
        .await;
    assert_eq!(r.status(), 403);
}

#[tokio::test]
async fn bad_tenant_id_is_rejected() {
    let e = env().await;
    for bad in ["has space", "a/b", "ten;ant", &"x".repeat(65)] {
        let r = e
            .create(
                &e.admin,
                serde_json::json!({ "username": "u1", "password": "Throwaway-1234", "tenant_id": bad }),
            )
            .await;
        assert_eq!(r.status(), 400, "tenant_id {bad:?}");
    }
    let listed: Value = e.get(&e.admin, "/auth/users").await.json().await.unwrap();
    assert!(!listed
        .as_array()
        .unwrap()
        .iter()
        .any(|u| u["username"] == "u1"));
}

#[tokio::test]
async fn default_tenant_is_global() {
    let e = env().await;
    for (name, body) in [
        (
            "g1",
            serde_json::json!({ "username": "g1", "password": "Throwaway-1234", "role": "operator" }),
        ),
        (
            "g2",
            serde_json::json!({ "username": "g2", "password": "Throwaway-1234", "role": "operator", "tenant_id": "" }),
        ),
    ] {
        let r = e.create(&e.admin, body).await;
        assert_eq!(r.status(), 201);
        let login = e.login(name, "Throwaway-1234").await;
        assert_eq!(login["tenant_id"], "global");
        let tok = login["token"].as_str().unwrap();
        assert_eq!(e.get(tok, "/ceph/status").await.status(), 200);
    }
}
