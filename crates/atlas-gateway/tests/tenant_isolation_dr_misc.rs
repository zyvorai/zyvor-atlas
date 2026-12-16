// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Tenant confinement of the DR, ZFS, macOS, StorageClass and alert-evaluate reads, and of the gRPC
//! `ListClusters`: a tenant-confined token must not receive the fleet's infrastructure data.

use std::net::SocketAddr;

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};

mod common;

/// Spawn a gateway with auth enabled; returns its base URL and a handle to the inventory pool for
/// seeding fixtures directly.
async fn spawn_auth(secret: &str) -> (SocketAddr, SocketAddr, sqlx::AnyPool) {
    let database_url = common::fresh_database_url("tenant-isolation").await;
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
    let grpc_state = state.clone();
    let app = routes::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let gl = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let gaddr = gl.local_addr().unwrap();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(atlas_gateway::grpc::service(grpc_state))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(gl))
            .await
            .unwrap();
    });
    (addr, gaddr, pool)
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

fn token(secret: &str, user: &str, role: &str, tenant: &str) -> String {
    atlas_gateway::auth::mint_token(secret, user, role, tenant, 3600)
        .unwrap()
        .0
}

async fn status(c: &reqwest::Client, url: String, t: String) -> u16 {
    c.get(url)
        .bearer_auth(t)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

const SECRET: &str = "tenant-iso-test-secret-key-32-bytes!!";

/// Peers stay visible by name to operators (they pick one when enabling mirroring), but the cluster
/// fsid is platform-only and the bootstrap secret reference is admin-only. The pool mirroring read,
/// ZFS/macOS device reads and the StorageClass list are platform-operator only.
#[tokio::test]
async fn dr_and_host_reads_are_platform_only() {
    let (addr, _g, pool) = spawn_auth(SECRET).await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = reqwest::Client::new();
    atlas_inventory::dr::register_peer(
        &pool,
        "drp_x",
        "site-b",
        Some("fsid-1234"),
        "rx-tx",
        Some("ns/secret-name"),
    )
    .await
    .unwrap();

    let peers = |t: String| {
        let c = c.clone();
        let u = format!("{base}/dr/peers");
        async move {
            c.get(u)
                .bearer_auth(t)
                .send()
                .await
                .unwrap()
                .json::<serde_json::Value>()
                .await
                .unwrap()
        }
    };
    let tenant_op = peers(token(SECRET, "o", "operator", "tenant-a")).await;
    assert_eq!(tenant_op[0]["name"], "site-b");
    assert!(tenant_op[0]["cluster_fsid"].is_null(), "{tenant_op}");
    assert!(
        tenant_op[0]["bootstrap_secret_ref"].is_null(),
        "{tenant_op}"
    );
    let platform_op = peers(token(SECRET, "o", "operator", "global")).await;
    assert_eq!(platform_op[0]["cluster_fsid"], "fsid-1234");
    assert!(platform_op[0]["bootstrap_secret_ref"].is_null());
    let admin = peers(token(SECRET, "a", "admin", "global")).await;
    assert_eq!(admin[0]["bootstrap_secret_ref"], "ns/secret-name");

    // Readiness gets the same redacted rows and still scores (a peer exists).
    let r = c
        .get(format!("{base}/dr/readiness"))
        .bearer_auth(token(SECRET, "o", "operator", "tenant-a"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // Infrastructure reads: viewer 403, tenant operator 403, platform operator 200.
    for path in [
        "/dr/pools/rbd/mirroring",
        "/zfs/devices",
        "/storage-classes",
        "/macos/devices",
        "/macos/snapshots",
    ] {
        for (role, tenant) in [
            ("viewer", "global"),
            ("viewer", "tenant-a"),
            ("operator", "tenant-a"),
        ] {
            assert_eq!(
                status(
                    &c,
                    format!("{base}{path}"),
                    token(SECRET, "u", role, tenant)
                )
                .await,
                403,
                "{role}/{tenant} {path}"
            );
        }
        let s = status(
            &c,
            format!("{base}{path}"),
            token(SECRET, "p", "operator", "global"),
        )
        .await;
        assert_ne!(s, 403, "platform operator {path}");
        assert_ne!(s, 401, "platform operator {path}");
    }
    assert_eq!(
        status(
            &c,
            format!("{base}/zfs/devices"),
            token(SECRET, "p", "operator", "global")
        )
        .await,
        200
    );
    assert_eq!(
        status(
            &c,
            format!("{base}/dr/pools/rbd/mirroring"),
            token(SECRET, "p", "operator", "global")
        )
        .await,
        200
    );
}

/// `POST /alerts/evaluate` needs the operator role, and a tenant operator is told only its own
/// open-alert count, not the fleet's.
#[tokio::test]
async fn alert_evaluate_is_operator_only_and_count_is_confined() {
    let (addr, _g, pool) = spawn_auth(SECRET).await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = reqwest::Client::new();
    atlas_inventory::alerts::upsert_open(
        &pool,
        "alr_other",
        "critical",
        "test",
        "volume",
        "vol_nobody",
        "t",
        "d",
        &serde_json::json!({}),
    )
    .await
    .unwrap();
    let post = |t: String| {
        let c = c.clone();
        let u = format!("{base}/alerts/evaluate");
        async move { c.post(u).bearer_auth(t).send().await.unwrap() }
    };
    assert_eq!(
        post(token(SECRET, "v", "viewer", "tenant-a"))
            .await
            .status(),
        403
    );
    let mine: serde_json::Value = post(token(SECRET, "o", "operator", "tenant-a"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(mine["open_alerts"], 0, "{mine}");
    let all: serde_json::Value = post(token(SECRET, "a", "admin", "global"))
        .await
        .json()
        .await
        .unwrap();
    assert!(all["open_alerts"].as_i64().is_some());
}

/// gRPC `ListClusters` applies the REST `GET /clusters` rule.
#[tokio::test]
async fn grpc_list_clusters_is_tenant_confined() {
    use atlas_gateway::proto::atlas_storage_client::AtlasStorageClient;
    use atlas_gateway::proto::Empty;
    let (_a, gaddr, pool) = spawn_auth(SECRET).await;
    seed_cluster(&pool, "bkd_g_a", "g-a").await;
    seed_cluster(&pool, "bkd_g_b", "g-b").await;
    let v = atlas_api_types::StorageVolume {
        id: "vol_g_a".into(),
        cluster_id: Some("g-a".into()),
        pool_id: None,
        name: "ga".into(),
        kind: atlas_api_types::VolumeKind::Block,
        backend_native_id: Some("rbd:pool/vol_g_a".into()),
        size_bytes: 1,
        used_bytes: None,
        state: "bound".into(),
        health: atlas_api_types::Health::Ok,
        kubernetes_namespace: None,
        pvc_name: None,
        storage_class_name: None,
    };
    atlas_inventory::upsert_volume(&pool, "bkd_g_a", "tenant-a", &v, None)
        .await
        .unwrap();
    let client = AtlasStorageClient::connect(format!("http://{gaddr}"))
        .await
        .unwrap();
    let list = |t: String| {
        let mut client = client.clone();
        async move {
            let mut r = tonic::Request::new(Empty {});
            r.metadata_mut()
                .insert("authorization", format!("Bearer {t}").parse().unwrap());
            let mut ids: Vec<String> = client
                .list_clusters(r)
                .await
                .unwrap()
                .into_inner()
                .clusters
                .into_iter()
                .map(|c| c.id)
                .collect();
            ids.sort();
            ids
        }
    };
    assert_eq!(
        list(token(SECRET, "v", "viewer", "tenant-a")).await,
        ["g-a"]
    );
    assert_eq!(
        list(token(SECRET, "o", "operator", "tenant-a")).await,
        ["g-a"]
    );
    assert!(list(token(SECRET, "v", "viewer", "tenant-c"))
        .await
        .is_empty());
    let all = list(token(SECRET, "a", "admin", "global")).await;
    assert!(all.contains(&"g-a".to_string()) && all.contains(&"g-b".to_string()));
    let all = list(token(SECRET, "p", "operator", "global")).await;
    assert!(all.contains(&"g-b".to_string()));
}
