// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! External backup targets: who may register one, which endpoints are refused, tenant isolation,
//! and that unregistering only ever changes Atlas's own records. No cluster is attached, so a
//! request that passes every check stops where the Secret would be read.

use std::net::SocketAddr;

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};

mod common;

const SECRET: &str = "external-target-test-secret-32-bytes!!";

/// Spawn a gateway with auth enabled; returns its base URL and a handle to the inventory pool for
/// seeding fixtures directly.
async fn spawn_auth(secret: &str) -> (SocketAddr, sqlx::AnyPool) {
    let database_url = common::fresh_database_url("external-backup-target").await;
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
    atlas_gateway::auth::mint_token(SECRET, "someone", role, tenant, 3600)
        .unwrap()
        .0
}

async fn call(
    addr: SocketAddr,
    token: &str,
    method: Method,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = reqwest::Client::new()
        .request(method, format!("http://{addr}/api/atlas/v1{path}"))
        .bearer_auth(token);
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req.send().await.unwrap();
    let status = resp.status();
    (status, resp.json().await.unwrap_or(Value::Null))
}

fn target(endpoint: &str, allow_insecure: bool) -> Value {
    json!({
        "name": "offsite", "endpoint": endpoint, "bucket": "offsite-backups",
        "secret_namespace": "zyvor-system", "secret_name": "offsite-s3",
        "tenant_id": "tenant-a", "allow_insecure": allow_insecure,
    })
}

async fn register_row(pool: &sqlx::AnyPool, id: &str) -> bool {
    atlas_inventory::buckets::register_external(
        pool,
        id,
        "tenant-a",
        "offsite",
        "offsite-backups",
        "https://s3.example.com",
        "us-east-1",
        "zyvor-system",
        "offsite-s3",
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn registration_is_checked_before_any_credential_is_read() {
    let (addr, pool) = spawn_auth(SECRET).await;
    let admin = token("admin", "global");
    let post = |t: String, body: Value| async move {
        call(addr, &t, Method::POST, "/backup-targets", Some(body)).await
    };

    let ok_url = "https://10.1.2.3:9000";
    let (status, _) = post(token("operator", "tenant-a"), target(ok_url, false)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    for (endpoint, insecure) in [
        ("http://10.1.2.3:9000", false),
        ("https://127.0.0.1:9000", false),
        ("http://169.254.169.254", true),
        ("https://key:secret@10.1.2.3", false),
        ("https://atlas-gateway.zyvor-system.svc", false),
        ("file:///etc/passwd", true),
    ] {
        let (status, body) = post(admin.clone(), target(endpoint, insecure)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{endpoint}: {body}");
    }

    // Everything passes, so the next step is the Secret, which needs a cluster.
    for (endpoint, insecure) in [(ok_url, false), ("http://10.1.2.3:9000", true)] {
        let (status, body) = post(admin.clone(), target(endpoint, insecure)).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{endpoint}: {body}");
    }
    assert!(atlas_inventory::buckets::list_buckets(&pool)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn an_external_target_stays_inside_its_tenant_and_only_holds_backups() {
    let (addr, pool) = spawn_auth(SECRET).await;
    assert!(register_row(&pool, "bkt_ext").await);
    assert!(!register_row(&pool, "bkt_ext").await, "already registered");

    let other = token("operator", "tenant-b");
    let (status, _) = call(addr, &other, Method::GET, "/buckets/bkt_ext", None).await;
    assert!(status == StatusCode::FORBIDDEN || status == StatusCode::NOT_FOUND);
    let (_, listed) = call(addr, &other, Method::GET, "/buckets", None).await;
    assert_eq!(listed, json!([]));

    let owner = token("operator", "tenant-a");
    let (status, got) = call(addr, &owner, Method::GET, "/buckets/bkt_ext", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(got["external"], true);
    for (method, path) in [
        (Method::GET, "/buckets/bkt_ext/objects"),
        (Method::DELETE, "/buckets/bkt_ext/objects?key=backups/x"),
        (Method::DELETE, "/buckets/bkt_ext/subresource?lifecycle"),
    ] {
        let (status, body) = call(addr, &owner, method, path, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {body}");
    }
    // The tenant that uses a target does not get to remove its registration.
    let (status, _) = call(addr, &owner, Method::DELETE, "/buckets/bkt_ext", None).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn unregistering_keeps_the_catalogued_backups() {
    let (addr, pool) = spawn_auth(SECRET).await;
    let admin = token("admin", "global");
    register_row(&pool, "bkt_ext").await;
    atlas_inventory::backups::insert_backup(
        &pool,
        "bkp_1",
        "tenant-a",
        "vol_1",
        None,
        "bkt_ext",
        "backups/vol_1/bkp_1.manifest.json",
        "manifest-v1",
        &json!({}),
    )
    .await
    .unwrap();

    let delete = |path: &'static str| call(addr, &admin, Method::DELETE, path, None);
    let (status, _) = delete("/buckets/bkt_ext").await;
    assert_eq!(status, StatusCode::CONFLICT);
    let (status, body) = delete("/buckets/bkt_ext?force=true").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["backups_retained"], 1);

    let row = atlas_inventory::buckets::get_bucket(&pool, "bkt_ext")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(row.state, "unregistered");
    // Nothing contacts an unregistered target.
    let (status, _) = delete("/backups/bkp_1").await;
    assert_eq!(status, StatusCode::CONFLICT);

    assert!(register_row(&pool, "bkt_ext").await, "registers again");
    assert!(atlas_inventory::backups::get_backup(&pool, "bkp_1")
        .await
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn importing_is_a_platform_operation_on_a_registered_external_target() {
    let (addr, pool) = spawn_auth(SECRET).await;
    let admin = token("admin", "global");
    atlas_inventory::buckets::register_external(
        &pool,
        "bkt_ext",
        "tenant-a",
        "offsite",
        "offsite-backups",
        "https://10.1.2.3:9000",
        "us-east-1",
        "zyvor-system",
        "offsite-s3",
    )
    .await
    .unwrap();
    let import = |t: String, id: &'static str| async move {
        let path = format!("/backup-targets/{id}/import");
        call(
            addr,
            &t,
            Method::POST,
            &path,
            Some(json!({ "dry_run": true })),
        )
        .await
    };

    let (status, _) = import(token("operator", "tenant-a"), "bkt_ext").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = import(admin.clone(), "bkt_missing").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // Everything passes, so the next step is the Secret, which needs a cluster.
    let (status, body) = import(admin.clone(), "bkt_ext").await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{body}");

    atlas_inventory::buckets::set_unregistered(&pool, "bkt_ext")
        .await
        .unwrap();
    let (status, _) = import(admin, "bkt_ext").await;
    assert_eq!(status, StatusCode::CONFLICT);
}

#[tokio::test]
async fn an_imported_backup_restores_data_into_a_named_namespace() {
    let (addr, pool) = spawn_auth(SECRET).await;
    let admin = token("admin", "global");
    register_row(&pool, "bkt_ext").await;
    let record = atlas_api_types::BackupRecord {
        id: "bkp_1".into(),
        tenant_id: "tenant-a".into(),
        volume_id: "vol_gone".into(),
        snapshot_id: None,
        bucket_id: "bkt_ext".into(),
        object_key: "backups/vol_gone/bkp_1.manifest.json".into(),
        format: "rbd-export-diff".into(),
        checksum: Some("0".repeat(64)),
        state: "completed".into(),
        created_at: Some("2026-01-02T03:04:05.000Z".into()),
        parent_id: None,
    };
    let manifest = json!({
        "imported": true, "pvc": "kube-system/db", "volume": { "size_bytes": 1073741824 },
    });
    assert!(
        atlas_inventory::backups::insert_imported(&pool, &record, &manifest)
            .await
            .unwrap()
    );
    assert!(
        !atlas_inventory::backups::insert_imported(&pool, &record, &json!({}))
            .await
            .unwrap()
    );

    let restore = |body: Value| call(addr, &admin, Method::POST, "/restore-jobs", Some(body));
    // The manifest's namespace came out of a bucket, so it is never used unasked.
    for body in [
        json!({ "backup_id": "bkp_1" }),
        json!({ "backup_id": "bkp_1", "mode": "snapshot", "namespace": "apps" }),
        json!({ "backup_id": "bkp_1", "namespace": "apps", "size_bytes": 1024 }),
    ] {
        let (status, got) = restore(body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {got}");
    }
    let (status, body) = restore(json!({ "backup_id": "bkp_1", "namespace": "apps" })).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
}
