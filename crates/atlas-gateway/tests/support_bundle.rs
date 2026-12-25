// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! `GET /api/atlas/v1/support-bundle`: admin only, and free of secrets.

use atlas_api_types::{BackendMode, BackendType, Capabilities, StorageBackend};
use atlas_common::config::Config;
use atlas_gateway::startup::{build_state, BuildOptions};
use atlas_gateway::{auth, routes};

const SECRET: &str = "support-bundle-test-signing-secret-0123456789";
const PASSWORD: &str = "console-password-9f3a1c";
const BOOTSTRAP: &str = "bootstrap-token-51cd77e0";

#[tokio::test]
async fn the_support_bundle_is_admin_only_and_redacted() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        database_url: format!("sqlite://{}?mode=rwc", dir.path().join("a.db").display()),
        jwt_secret: SECRET.into(),
        admin_password: PASSWORD.into(),
        bootstrap_admin_token: Some(BOOTSTRAP.into()),
        auth_required: true,
        ..Config::default()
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

    atlas_inventory::upsert_backend(
        &pool,
        &StorageBackend {
            id: "bkd_external".into(),
            name: "external".into(),
            backend_type: BackendType::Ceph,
            mode: BackendMode::External,
            status: "active".into(),
            capabilities: Capabilities::default(),
            connection_ref: Some("keyring=/etc/ceph/private.keyring".into()),
            cordoned: false,
        },
    )
    .await
    .unwrap();
    let error = format!(
        "connect postgres://app:db-pass-77aa@db/x failed, login {PASSWORD} refused, key = AQBsecretcephkey=="
    );
    sqlx::query(
        "INSERT INTO storage_jobs (id, tenant_id, job_type, state, requested_by, request, error)
         VALUES ('job_bad', 'tenant-a', 'volume.create', 'failed', 'someone', $1, $2)",
    )
    .bind(r#"{"password":"request-only-secret"}"#)
    .bind(&error)
    .execute(&pool)
    .await
    .unwrap();
    atlas_inventory::alerts::upsert_open(
        &pool,
        "alert_test",
        "warning",
        "monitor",
        "cluster",
        "c1",
        "Test alert",
        &format!("webhook https://hooks.example.com/services/T0/B0/hook-path-secret ({SECRET})"),
        &serde_json::json!({ "password": "evidence-only-secret" }),
    )
    .await
    .unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = routes::router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let url = format!("http://{addr}/api/atlas/v1/support-bundle");
    let client = reqwest::Client::new();

    assert_eq!(client.get(&url).send().await.unwrap().status(), 401);
    for (role, tenant) in [("viewer", "tenant-a"), ("operator", "global")] {
        let token = auth::mint_token(SECRET, "u", role, tenant, 600).unwrap().0;
        let resp = client.get(&url).bearer_auth(token).send().await.unwrap();
        assert_eq!(resp.status(), 403, "{role}");
    }

    let token = auth::mint_token(SECRET, "root", "admin", "global", 600)
        .unwrap()
        .0;
    let resp = client.get(&url).bearer_auth(&token).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    for leaked in [
        SECRET,
        PASSWORD,
        BOOTSTRAP,
        token.as_str(),
        "db-pass-77aa",
        "AQBsecretcephkey",
        "private.keyring",
        "request-only-secret",
        "hook-path-secret",
        "evidence-only-secret",
    ] {
        assert!(!text.contains(leaked), "the bundle contains {leaked}");
    }

    let bundle: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(bundle["failed_jobs"][0]["id"], "job_bad");
    assert_eq!(bundle["open_alerts"][0]["id"], "alert_test");
    assert_eq!(bundle["config"]["database"], "sqlite");
    assert!(bundle["versions"]["atlas"].is_string());
    assert!(bundle["doctor"]["checks"].is_array());
    assert!(bundle["health"]["components"].is_object());
}
