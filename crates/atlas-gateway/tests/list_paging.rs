// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! List paging: `?limit=&offset=` and `X-Total-Count` on /volumes, /snapshots and /jobs.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};
use serde_json::{json, Value};

static NEXT: AtomicU64 = AtomicU64::new(0);

async fn spawn() -> (SocketAddr, sqlx::AnyPool) {
    let db = format!(
        "{}/atlas-paging-{}-{}.db",
        std::env::temp_dir().display(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst),
    );
    let _ = std::fs::remove_file(&db);
    let config = Config {
        bind_addr: "127.0.0.1:0".into(),
        grpc_addr: "127.0.0.1:0".into(),
        database_url: format!("sqlite://{db}?mode=rwc"),
        ceph_driver_mode: CephDriverMode::Fake,
        kubeconfig_path: None,
        jwt_secret: "lifecycle-test-secret-at-least-32-bytes".into(),
        jwt_secret_previous: None,
        auth_required: false,
        bootstrap_admin_token: None,
        admin_username: "admin".into(),
        admin_password: "Admin@321".into(),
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


async fn total(r: &reqwest::Response) -> usize {
    r.headers()["x-total-count"].to_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn volumes_page_with_total_count() {
    let (addr, pool) = spawn().await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = reqwest::Client::new();
    for i in 0..5 {
        sqlx::query(
            "INSERT INTO storage_volumes (id, tenant_id, backend_id, name, kind, size_bytes, state)
             VALUES ($1, 't', 'bkd_ceph_lab', $2, 'block', 1073741824, 'bound')",
        )
        .bind(format!("pv{i}"))
        .bind(format!("pv{i}"))
        .execute(&pool)
        .await
        .unwrap();
    }
    let r = c.get(format!("{base}/volumes")).send().await.unwrap();
    assert_eq!(total(&r).await, 5);
    assert_eq!(r.json::<Vec<Value>>().await.unwrap().len(), 5);

    let r = c.get(format!("{base}/volumes?limit=2&offset=1")).send().await.unwrap();
    assert_eq!(total(&r).await, 5);
    assert_eq!(r.json::<Vec<Value>>().await.unwrap().len(), 2);

    let r = c.get(format!("{base}/volumes?limit=0")).send().await.unwrap();
    assert_eq!(r.status(), 400);
    let r = c.get(format!("{base}/volumes?offset=-1")).send().await.unwrap();
    assert_eq!(r.status(), 400);
}

#[tokio::test]
async fn snapshots_and_jobs_accept_paging() {
    let (addr, _pool) = spawn().await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = reqwest::Client::new();
    let r = c.get(format!("{base}/snapshots?limit=1")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(total(&r).await, 0);
    let r = c.get(format!("{base}/jobs?limit=5&state=succeeded")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.headers().contains_key("x-total-count"));
    let r = c.get(format!("{base}/jobs?limit=5000")).send().await.unwrap();
    assert_eq!(r.status(), 400);
}
