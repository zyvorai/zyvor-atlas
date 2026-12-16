// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! A tenant-confined token must not read fleet metrics, capacity history or forecasts, Ceph samples,
//! host I/O analysis, upgrade pre-flight or native-cluster health; the Overview endpoints degrade to
//! tenant-owned counts and empty series instead of failing. Platform tokens keep every route.

use std::net::SocketAddr;

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};

mod common;

/// Spawn a gateway with auth enabled; returns its base URL and a handle to the inventory pool for
/// seeding fixtures directly.
async fn spawn_auth(secret: &str) -> (SocketAddr, sqlx::AnyPool) {
    let database_url = common::fresh_database_url("tenant-isolation-metrics").await;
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

async fn seed_cluster(pool: &sqlx::AnyPool, backend_id: &str, cluster: &str) {
    use atlas_api_types::{
        BackendMode, BackendType, Capabilities, DiscoveryResult, Health, StorageBackend,
        StorageCluster, StorageHealth,
    };
    atlas_inventory::upsert_backend(
        pool,
        &StorageBackend {
            id: backend_id.into(),
            name: backend_id.into(),
            backend_type: BackendType::Ceph,
            mode: BackendMode::External,
            status: "active".into(),
            capabilities: Capabilities::default(),
            connection_ref: None,
            cordoned: false,
        },
    )
    .await
    .unwrap();
    let listing = DiscoveryResult {
        cluster: StorageCluster {
            id: cluster.into(),
            backend_id: backend_id.into(),
            name: cluster.into(),
            native_fsid: None,
            health: Health::Ok,
            raw_capacity_bytes: Some(1000),
            used_capacity_bytes: Some(250),
            available_capacity_bytes: Some(750),
        },
        pools: vec![],
        osds: vec![],
        volumes: vec![],
        health: StorageHealth {
            status: Health::Ok,
            summary: String::new(),
            raw_capacity_bytes: None,
            used_capacity_bytes: None,
            available_capacity_bytes: None,
            recovering: false,
            degraded_objects: 0,
        },
    };
    atlas_inventory::upsert_discovery(pool, backend_id, &listing, false)
        .await
        .unwrap();
}

async fn seed_volume(pool: &sqlx::AnyPool, id: &str, tenant_id: &str) {
    let v = atlas_api_types::StorageVolume {
        id: id.into(),
        cluster_id: Some("cl-m-a".into()),
        pool_id: None,
        name: id.into(),
        kind: atlas_api_types::VolumeKind::Block,
        backend_native_id: Some(format!("rbd:pool/{id}")),
        size_bytes: 1,
        used_bytes: None,
        state: "bound".into(),
        health: atlas_api_types::Health::Ok,
        kubernetes_namespace: None,
        pvc_name: None,
        storage_class_name: None,
    };
    atlas_inventory::upsert_volume(pool, "bkd_m_a", tenant_id, &v, None)
        .await
        .unwrap();
}

#[tokio::test]
async fn metrics_and_infrastructure_reads_are_confined() {
    let secret = "tenant-iso-test-secret-key-32-bytes!!";
    let (addr, pool) = spawn_auth(secret).await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = reqwest::Client::new();

    seed_cluster(&pool, "bkd_m_a", "cl-m-a").await;
    seed_volume(&pool, "vol_m_a1", "tenant-a").await;
    seed_volume(&pool, "vol_m_a2", "tenant-a").await;
    seed_volume(&pool, "vol_m_b1", "tenant-b").await;
    // Fleet history: one sample the tenant must never see.
    let summary = atlas_inventory::metrics_summary(&pool).await.unwrap();
    atlas_inventory::metrics::record_history(&pool, &summary, 0, 0)
        .await
        .unwrap();
    atlas_inventory::metrics::upsert(&pool, "ceph_osd_up", &Default::default(), 1.0)
        .await
        .unwrap();

    let token = |role: &str, tenant: &str| {
        atlas_gateway::auth::mint_token(secret, "u", role, tenant, 3600)
            .unwrap()
            .0
    };
    let status = |url: String, t: String| {
        let c = c.clone();
        async move { c.get(url).bearer_auth(t).send().await.unwrap() }
    };

    // /metrics/summary: a tenant viewer gets a 200 with its own counts and no fleet figures.
    let r = status(
        format!("{base}/metrics/summary"),
        token("viewer", "tenant-a"),
    )
    .await;
    assert_eq!(r.status(), 200);
    let v: serde_json::Value = r.json().await.unwrap();
    assert_eq!(v["volumes"], 2);
    assert_eq!(v["clusters"], 1);
    assert_eq!(v["raw_capacity_bytes"], 0);
    assert_eq!(v["pools"], 0);
    // A tenant with nothing sees zero clusters.
    let v: serde_json::Value = status(
        format!("{base}/metrics/summary"),
        token("viewer", "tenant-c"),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(v["volumes"], 0);
    assert_eq!(v["clusters"], 0);
    // A platform viewer still sees the fleet.
    let v: serde_json::Value = status(format!("{base}/metrics/summary"), token("viewer", "global"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(v["volumes"], 3);
    assert_eq!(v["raw_capacity_bytes"], 1000);

    // /metrics/history and /metrics/forecast: empty for a tenant, real for the platform.
    let h: serde_json::Value = status(
        format!("{base}/metrics/history"),
        token("viewer", "tenant-a"),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(h.as_array().unwrap().len(), 0);
    let h: serde_json::Value = status(format!("{base}/metrics/history"), token("viewer", "global"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(h.as_array().unwrap().len(), 1);
    let f: serde_json::Value = status(
        format!("{base}/metrics/forecast"),
        token("viewer", "tenant-a"),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(f["samples"], 0);
    assert_eq!(f["raw_capacity_bytes"], 0);
    let f: serde_json::Value = status(
        format!("{base}/metrics/forecast"),
        token("viewer", "global"),
    )
    .await
    .json()
    .await
    .unwrap();
    assert_eq!(f["samples"], 1);

    // Platform-only reads: a tenant token (even an operator) gets 403, the platform is let in.
    for path in [
        "/metrics/ceph",
        "/capacity/forecast",
        "/upgrade/preflight",
        "/io/ai",
        "/io/gpu",
        "/io/heatmap",
        "/ai/anomalies?minutes=60",
        "/native/health",
        "/native/reduction",
    ] {
        for role in ["viewer", "operator"] {
            let r = status(format!("{base}{path}"), token(role, "tenant-a")).await;
            assert_eq!(r.status(), 403, "{role}@tenant-a {path}");
        }
        let r = status(format!("{base}{path}"), token("operator", "global")).await;
        assert_ne!(r.status(), 403, "platform operator {path} must be allowed");
    }
    // The platform viewer keeps the viewer-level reads.
    for path in ["/metrics/ceph", "/io/heatmap"] {
        let r = status(format!("{base}{path}"), token("viewer", "global")).await;
        assert_eq!(r.status(), 200, "platform viewer {path}");
    }
    // /native/health for a platform viewer is not refused for tenancy (404: backend not enabled).
    let r = status(format!("{base}/native/health"), token("viewer", "global")).await;
    assert_ne!(r.status(), 403);

    // /metrics (Prometheus): platform operator/admin scrape; tenant tokens and platform viewers do not.
    let scrape = |t: String| {
        let c = c.clone();
        async move {
            c.get(format!("http://{addr}/metrics"))
                .bearer_auth(t)
                .send()
                .await
                .unwrap()
        }
    };
    assert_eq!(scrape(token("viewer", "tenant-a")).await.status(), 403);
    assert_eq!(scrape(token("admin", "tenant-a")).await.status(), 200);
    assert_eq!(scrape(token("operator", "tenant-a")).await.status(), 403);
    assert_eq!(scrape(token("viewer", "global")).await.status(), 403);
    let r = scrape(token("operator", "global")).await;
    assert_eq!(r.status(), 200);
    assert!(r.text().await.unwrap().contains("atlas_backend_volumes"));
}
