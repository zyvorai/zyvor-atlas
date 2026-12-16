// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Tenant isolation for the core Ceph reads: `/ceph/status|osd-tree|df|osd-df|health-rollup|
//! rook-status`, `/nodes`, `/osds`, `/osds/ok-to-stop` are platform data (a tenant-confined caller
//! is refused), and `/pools` is confined to the clusters that hold the caller's volumes.

use std::net::SocketAddr;

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};

mod common;

/// Spawn a gateway with auth enabled; returns its base URL and a handle to the inventory pool for
/// seeding fixtures directly.
async fn spawn_auth(secret: &str) -> (SocketAddr, sqlx::AnyPool) {
    let database_url = common::fresh_database_url("tenant-isolation-ceph-core").await;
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

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

fn token(secret: &str, user: &str, role: &str, tenant: &str) -> String {
    atlas_gateway::auth::mint_token(secret, user, role, tenant, 3600)
        .unwrap()
        .0
}

/// Seed a backend and cluster with one pool and one OSD each.
async fn seed_cluster(pool: &sqlx::AnyPool, backend_id: &str, cluster: &str) {
    use atlas_api_types::{
        BackendMode, BackendType, Capabilities, DiscoveryResult, Health, Osd, StorageBackend,
        StorageCluster, StorageHealth, StoragePool,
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
        pools: vec![StoragePool {
            id: format!("pool_{cluster}"),
            cluster_id: cluster.into(),
            name: format!("pool-{cluster}"),
            kind: "rbd".into(),
            device_class: None,
            replica_size: Some(3),
            used_bytes: Some(1),
            max_bytes: Some(100),
            health: Health::Ok,
        }],
        osds: vec![Osd {
            id: 0,
            cluster_id: cluster.into(),
            up: true,
            in_cluster: true,
            device_class: None,
            host: Some(format!("host-{cluster}")),
            used_bytes: Some(1),
            capacity_bytes: Some(10),
        }],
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

async fn seed_volume(pool: &sqlx::AnyPool, backend: &str, cluster: &str, tenant: &str) {
    let v = atlas_api_types::StorageVolume {
        id: format!("vol_{tenant}"),
        cluster_id: Some(cluster.into()),
        pool_id: None,
        name: format!("v-{tenant}"),
        kind: atlas_api_types::VolumeKind::Block,
        backend_native_id: Some(format!("rbd:pool/vol_{tenant}")),
        size_bytes: 1,
        used_bytes: None,
        state: "bound".into(),
        health: atlas_api_types::Health::Ok,
        kubernetes_namespace: None,
        pvc_name: None,
        storage_class_name: None,
    };
    atlas_inventory::upsert_volume(pool, backend, tenant, &v, None)
        .await
        .unwrap();
}

/// Every core Ceph read is refused to a tenant-confined viewer or operator, while a
/// platform (`global`) operator and any admin are served. The operator-only reads also refuse a
/// platform viewer; the reads the dashboards and the header use stay open to a platform viewer.
#[tokio::test]
async fn core_ceph_reads_are_platform_only() {
    let secret = "tenant-iso-test-secret-key-32-bytes!!";
    let (addr, pool) = spawn_auth(secret).await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = client();
    seed_cluster(&pool, "bkd_cl_a", "cl-a").await;
    seed_volume(&pool, "bkd_cl_a", "cl-a", "tenant-a").await;

    let status = |path: &str, user: &str, role: &str, tenant: &str| {
        let req = c
            .get(format!("{base}{path}"))
            .bearer_auth(token(secret, user, role, tenant));
        async move { req.send().await.unwrap().status().as_u16() }
    };

    // Open to a platform viewer: the Overview, Simple, Observatory pages and the header read these.
    let viewer_ok = [
        "/ceph/df",
        "/ceph/osd-df",
        "/ceph/health-rollup",
        "/osds",
        "/nodes",
    ];
    // Operator-or-higher.
    let operator_only = [
        "/ceph/status",
        "/ceph/osd-tree",
        "/ceph/rook-status",
        "/osds/ok-to-stop?ids=0",
    ];
    for path in viewer_ok.iter().chain(operator_only.iter()) {
        for (user, role) in [("va", "viewer"), ("oa", "operator")] {
            assert_eq!(
                status(path, user, role, "tenant-a").await,
                403,
                "{path}: tenant-bound {role} must be refused"
            );
        }
        // An admin is never confined to a tenant.
        assert_ne!(
            status(path, "ad", "admin", "tenant-a").await,
            403,
            "{path}: admin must not be refused"
        );
        assert_ne!(
            status(path, "op", "operator", "global").await,
            403,
            "{path}: a platform operator must not be refused"
        );
    }
    for path in viewer_ok {
        let s = status(path, "pv", "viewer", "global").await;
        assert_ne!(
            s, 403,
            "{path}: a platform viewer keeps the dashboards working"
        );
    }
    for path in operator_only {
        assert_eq!(
            status(path, "pv", "viewer", "global").await,
            403,
            "{path}: a platform viewer is not an operator"
        );
    }
    // The fake driver answers these for the platform.
    for path in [
        "/ceph/status",
        "/ceph/osd-tree",
        "/ceph/df",
        "/ceph/osd-df",
        "/osds",
        "/nodes",
    ] {
        assert_eq!(
            status(path, "op", "operator", "global").await,
            200,
            "{path}"
        );
    }
}

/// `GET /pools`: a tenant-confined caller sees only the pools of the clusters holding its volumes;
/// platform callers see every pool, and `?kind=` still filters inside the confinement.
#[tokio::test]
async fn pools_are_tenant_confined() {
    let secret = "tenant-iso-test-secret-key-32-bytes!!";
    let (addr, pool) = spawn_auth(secret).await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = client();
    seed_cluster(&pool, "bkd_cl_a", "cl-a").await;
    seed_cluster(&pool, "bkd_cl_b", "cl-b").await;
    seed_volume(&pool, "bkd_cl_a", "cl-a", "tenant-a").await;
    seed_volume(&pool, "bkd_cl_b", "cl-b", "tenant-b").await;

    let names = |path: &'static str, role: &'static str, tenant: &'static str| {
        let req = c
            .get(format!("{base}{path}"))
            .bearer_auth(token(secret, "u", role, tenant));
        async move {
            let r = req.send().await.unwrap();
            assert_eq!(r.status(), 200, "{path} as {role}/{tenant}");
            let v: serde_json::Value = r.json().await.unwrap();
            let mut n: Vec<String> = v
                .as_array()
                .unwrap()
                .iter()
                .map(|p| p["name"].as_str().unwrap().to_string())
                .collect();
            n.sort();
            n
        }
    };

    for role in ["viewer", "operator"] {
        assert_eq!(
            names("/pools", role, "tenant-a").await,
            ["pool-cl-a"],
            "{role}"
        );
        assert_eq!(
            names("/pools?kind=rbd", role, "tenant-b").await,
            ["pool-cl-b"],
            "{role}"
        );
        assert!(names("/pools?kind=cephfs_data", role, "tenant-a")
            .await
            .is_empty());
        // A tenant with no volumes sees no pools.
        assert!(names("/pools", role, "tenant-c").await.is_empty(), "{role}");
    }
    for (role, tenant) in [
        ("viewer", "global"),
        ("operator", "global"),
        ("admin", "tenant-a"),
    ] {
        assert_eq!(
            names("/pools", role, tenant).await,
            ["pool-cl-a", "pool-cl-b"],
            "{role}/{tenant}"
        );
    }
}
