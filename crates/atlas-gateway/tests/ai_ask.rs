// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! `POST /ai/ask`: the read-only data assistant, against a mock OpenAI-compatible endpoint. The
//! tests set process-wide `ATLAS_AI_*` variables, so they serialize on one mutex.

use std::{net::SocketAddr, sync::Arc};

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};
use axum::{extract::State, http::HeaderMap, http::StatusCode, routing::post, Json, Router};
use serde_json::{json, Value};
use tokio::sync::Mutex;

mod common;

static ENV_LOCK: Mutex<()> = Mutex::const_new(());
const SECRET: &str = "ask-test-secret-key-at-least-32-bytes!";
const API_KEY: &str = "mock-provider-key-0123456789";

async fn spawn(auth_required: bool) -> (SocketAddr, sqlx::AnyPool) {
    let database_url = common::fresh_database_url("ai-ask").await;
    let config = Config {
        bind_addr: "127.0.0.1:0".into(),
        grpc_addr: "127.0.0.1:0".into(),
        database_url,
        ceph_driver_mode: CephDriverMode::Fake,
        kubeconfig_path: None,
        jwt_secret: SECRET.into(),
        jwt_secret_previous: None,
        auth_required,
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
            initial_discovery: true,
            enable_monitor: false,
        },
    )
    .await
    .expect("build_state");
    let pool = state.pool.clone();
    let app = routes::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, pool)
}

/// Requests the mock received: the Authorization header and the JSON body.
type Seen = Arc<Mutex<Vec<(String, Value)>>>;

async fn spawn_mock(status: StatusCode) -> (String, Seen) {
    async fn handler(
        State((seen, status)): State<(Seen, StatusCode)>,
        headers: HeaderMap,
        Json(body): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        let auth = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        seen.lock().await.push((auth, body));
        let reply = json!({ "choices": [{ "message": { "content": "Two volumes." } }] });
        (status, Json(reply))
    }
    let seen: Seen = Arc::default();
    let app = Router::new()
        .route("/chat/completions", post(handler))
        .with_state((seen.clone(), status));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), seen)
}

fn set_env(base_url: &str, ask_enabled: bool) {
    std::env::set_var("ATLAS_AI_BASE_URL", base_url);
    std::env::set_var("ATLAS_AI_MODEL", "mock-model");
    std::env::set_var("ATLAS_AI_API_KEY", API_KEY);
    std::env::remove_var("ATLAS_IO_AGENT_URL");
    if ask_enabled {
        std::env::set_var("ATLAS_AI_ASK_ENABLED", "1");
    } else {
        std::env::remove_var("ATLAS_AI_ASK_ENABLED");
    }
}

async fn seed_volume(pool: &sqlx::AnyPool, id: &str, tenant: &str, name: &str) {
    sqlx::query(
        "INSERT INTO storage_volumes (id, tenant_id, backend_id, name, kind, size_bytes, state, backend_native_id)
         VALUES ($1, $2, 'bkd_ceph_lab', $3, 'block', 1073741824, 'available', $4)",
    )
    .bind(id)
    .bind(tenant)
    .bind(name)
    .bind(format!("native-handle-{id}"))
    .execute(pool)
    .await
    .unwrap();
}

async fn ask(addr: SocketAddr, token: Option<&str>, question: &str) -> reqwest::Response {
    let mut r = reqwest::Client::new()
        .post(format!("http://{addr}/api/atlas/v1/ai/ask"))
        .json(&json!({ "question": question }));
    if let Some(t) = token {
        r = r.bearer_auth(t);
    }
    r.send().await.unwrap()
}

fn token(role: &str, tenant: &str) -> String {
    atlas_gateway::auth::mint_token(SECRET, role, role, tenant, 600)
        .unwrap()
        .0
}

#[tokio::test]
async fn off_without_the_opt_in_or_a_provider() {
    let _g = ENV_LOCK.lock().await;
    let (addr, _) = spawn(false).await;
    let (mock, seen) = spawn_mock(StatusCode::OK).await;

    set_env(&mock, false);
    assert_eq!(ask(addr, None, "how many volumes?").await.status(), 503);

    set_env(&mock, true);
    std::env::remove_var("ATLAS_AI_BASE_URL");
    assert_eq!(ask(addr, None, "how many volumes?").await.status(), 503);

    assert!(seen.lock().await.is_empty());
}

#[tokio::test]
async fn answers_from_inventory_without_sending_secrets() {
    let _g = ENV_LOCK.lock().await;
    let (addr, pool) = spawn(false).await;
    seed_volume(&pool, "vol_ask_1", "global", "orders-db").await;
    let (mock, seen) = spawn_mock(StatusCode::OK).await;
    set_env(&mock, true);

    let question = format!("is orders-db ok? {SECRET} password=hunter2 {API_KEY}");
    let r = ask(addr, None, &question).await;
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["answer"], "Two volumes.", "{body}");
    assert_eq!(body["model"], "mock-model", "{body}");
    assert_eq!(body["scope"], "platform", "{body}");
    assert_eq!(body["can_execute"], false, "{body}");

    let seen = seen.lock().await;
    assert_eq!(seen.len(), 1);
    let (auth, request) = &seen[0];
    assert_eq!(auth, &format!("Bearer {API_KEY}"));
    let sent = request.to_string();
    for present in ["orders-db", "clusters", "pools", "osds", "gpu_telemetry"] {
        assert!(sent.contains(present), "missing {present}: {sent}");
    }
    for absent in [SECRET, API_KEY, "hunter2", "native-handle", "native_fsid"] {
        assert!(!sent.contains(absent), "leaked {absent}: {sent}");
    }
}

#[tokio::test]
async fn enforces_role_tenant_and_question_limits() {
    let _g = ENV_LOCK.lock().await;
    let (addr, pool) = spawn(true).await;
    seed_volume(&pool, "vol_ask_a", "team-a", "alpha-data").await;
    seed_volume(&pool, "vol_ask_b", "team-b", "bravo-data").await;
    let (mock, seen) = spawn_mock(StatusCode::OK).await;
    set_env(&mock, true);

    assert_eq!(ask(addr, None, "volumes?").await.status(), 401);
    let viewer = token("viewer", "global");
    assert_eq!(ask(addr, Some(&viewer), "volumes?").await.status(), 403);
    let operator = token("operator", "team-a");
    for bad in ["   ".to_string(), "x".repeat(513)] {
        let status = ask(addr, Some(&operator), &bad).await.status();
        assert!(status.is_client_error(), "{status}");
    }
    assert!(seen.lock().await.is_empty());

    let r = ask(addr, Some(&operator), "volumes?").await;
    assert_eq!(r.status(), 200);
    let body: Value = r.json().await.unwrap();
    assert_eq!(body["scope"], "tenant", "{body}");
    assert_eq!(body["sent"]["volumes_total"], 1, "{body}");

    let sent = seen.lock().await[0].1.to_string();
    assert!(sent.contains("alpha-data"), "{sent}");
    for absent in [
        "bravo-data",
        "clusters\\\":[",
        "osds",
        "pools",
        "gpu_telemetry",
    ] {
        assert!(!sent.contains(absent), "leaked {absent}: {sent}");
    }
}

#[tokio::test]
async fn provider_failure_is_a_503_that_hides_its_url() {
    let _g = ENV_LOCK.lock().await;
    let (addr, _) = spawn(false).await;
    let (mock, _) = spawn_mock(StatusCode::INTERNAL_SERVER_ERROR).await;
    set_env(&mock, true);

    let r = ask(addr, None, "how many volumes?").await;
    assert_eq!(r.status(), 503);
    let text = r.text().await.unwrap();
    assert!(!text.contains(&mock), "{text}");
}

/// A TLS mock whose certificate chains to a throwaway CA; returns its base URL and the CA PEM.
async fn spawn_tls_mock() -> (String, String) {
    #[allow(deprecated)] // rustls 0.23: ring provider has no post-quantum kx
    let _ = rustls::crypto::ring::default_provider().install_default();
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca = rcgen::CertificateParams::new(Vec::new()).unwrap();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca_pem = ca.self_signed(&ca_key).unwrap().pem();
    let issuer = rcgen::Issuer::new(ca, ca_key);
    let key = rcgen::KeyPair::generate().unwrap();
    let leaf = rcgen::CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .signed_by(&key, &issuer)
        .unwrap();
    let tls = axum_server::tls_rustls::RustlsConfig::from_pem(
        leaf.pem().into_bytes(),
        key.serialize_pem().into_bytes(),
    )
    .await
    .unwrap();
    let app = Router::new().route(
        "/chat/completions",
        post(|| async { Json(json!({ "choices": [{ "message": { "content": "Over TLS." } }] })) }),
    );
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = axum_server::from_tcp_rustls(listener, tls).unwrap();
    tokio::spawn(async move { server.serve(app.into_make_service()).await.unwrap() });
    (format!("https://localhost:{port}"), ca_pem)
}

#[tokio::test]
async fn private_ca_provider_is_trusted_only_with_ai_ca_cert() {
    let _g = ENV_LOCK.lock().await;
    let (addr, _) = spawn(false).await;
    let (mock, ca_pem) = spawn_tls_mock().await;
    set_env(&mock, true);
    let dir = tempfile::tempdir().unwrap();
    let ca_path = dir.path().join("ca.crt");
    std::fs::write(&ca_path, ca_pem).unwrap();

    std::env::remove_var("ATLAS_AI_CA_CERT");
    assert_eq!(ask(addr, None, "volumes?").await.status(), 503);

    std::env::set_var("ATLAS_AI_CA_CERT", &ca_path);
    let r = ask(addr, None, "volumes?").await;
    let status = r.status();
    let body: Value = r.json().await.unwrap();
    std::env::remove_var("ATLAS_AI_CA_CERT");
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["answer"], "Over TLS.", "{body}");
}
