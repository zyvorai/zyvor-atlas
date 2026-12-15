// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Regression guard for the cross-tenant read-isolation fix: a viewer-role JWT scoped to one
//! tenant must never see another tenant's volumes/buckets via list, get, or CSV export, while
//! admin stays cross-tenant by design. Seeds two tenants' worth of resources directly into
//! inventory (bypassing the job engine — this test is about the *read* path, not provisioning).

use std::net::SocketAddr;

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};

mod common;

/// Spawn a gateway with auth enabled; returns its base URL and a handle to the inventory pool for
/// seeding fixtures directly.
async fn spawn_auth(secret: &str) -> (SocketAddr, sqlx::AnyPool) {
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
    let app = routes::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, pool)
}

async fn seed_volume(pool: &sqlx::AnyPool, id: &str, tenant_id: &str, name: &str) {
    let v = atlas_api_types::StorageVolume {
        id: id.into(),
        cluster_id: None,
        pool_id: None,
        name: name.into(),
        kind: atlas_api_types::VolumeKind::Block,
        backend_native_id: Some(format!("rbd:pool/{id}")),
        size_bytes: 1073741824,
        used_bytes: None,
        state: "bound".into(),
        health: atlas_api_types::Health::Ok,
        kubernetes_namespace: Some("default".into()),
        pvc_name: Some(name.into()),
        storage_class_name: Some("zyvor-rbd-prod".into()),
    };
    atlas_inventory::upsert_volume(pool, "bkd_ceph_lab", tenant_id, &v, None)
        .await
        .unwrap();
}

async fn seed_bucket(pool: &sqlx::AnyPool, id: &str, tenant_id: &str, name: &str) {
    atlas_inventory::buckets::insert_bucket(
        pool,
        id,
        tenant_id,
        name,
        "bkd_ceph_lab",
        "rook-ceph",
        name,
        "zyvor-rgw-bucket",
    )
    .await
    .unwrap();
}

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

/// Two tenants, one volume + one bucket each; a viewer scoped to tenant A must only ever see
/// tenant A's resources across list/get/CSV, an explicit `?tenant=` override must not escape the
/// scope, and admin must see both tenants regardless.
#[tokio::test]
async fn viewer_is_scoped_to_own_tenant() {
    let secret = "tenant-iso-test-secret-key-32-bytes!!";
    let (addr, pool) = spawn_auth(secret).await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = client();

    seed_volume(&pool, "vol_tenant_a", "tenant-a", "a-vol").await;
    seed_volume(&pool, "vol_tenant_b", "tenant-b", "b-vol").await;
    seed_bucket(&pool, "bkt_tenant_a", "tenant-a", "a-bucket").await;
    seed_bucket(&pool, "bkt_tenant_b", "tenant-b", "b-bucket").await;

    let (viewer_a, _, _) =
        atlas_gateway::auth::mint_token(secret, "alice", "viewer", "tenant-a", 3600).unwrap();
    let (viewer_b, _, _) =
        atlas_gateway::auth::mint_token(secret, "bob", "viewer", "tenant-b", 3600).unwrap();
    let (admin, _, _) =
        atlas_gateway::auth::mint_token(secret, "root", "admin", "global", 3600).unwrap();

    // --- list_volumes ---
    let vols_a: Vec<serde_json::Value> = c
        .get(format!("{base}/volumes"))
        .bearer_auth(&viewer_a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        vols_a.len(),
        1,
        "tenant A viewer should see exactly 1 volume"
    );
    assert_eq!(vols_a[0]["id"], "vol_tenant_a");

    let vols_b: Vec<serde_json::Value> = c
        .get(format!("{base}/volumes"))
        .bearer_auth(&viewer_b)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        vols_b.len(),
        1,
        "tenant B viewer should see exactly 1 volume"
    );
    assert_eq!(vols_b[0]["id"], "vol_tenant_b");

    let vols_admin: Vec<serde_json::Value> = c
        .get(format!("{base}/volumes"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        vols_admin.len(),
        2,
        "admin should see both tenants' volumes"
    );

    // --- explicit ?tenant= override attempt must not escape scope ---
    let vols_a_probe: Vec<serde_json::Value> = c
        .get(format!("{base}/volumes?tenant=tenant-b"))
        .bearer_auth(&viewer_a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        vols_a_probe.len(),
        1,
        "tenant A viewer passing ?tenant=tenant-b must still only see tenant A's own volume"
    );
    assert_eq!(vols_a_probe[0]["id"], "vol_tenant_a");

    // --- get_volume: cross-tenant fetch by id is 404, not the resource ---
    let cross = c
        .get(format!("{base}/volumes/vol_tenant_b"))
        .bearer_auth(&viewer_a)
        .send()
        .await
        .unwrap();
    assert_eq!(
        cross.status(),
        404,
        "tenant A viewer must not fetch tenant B's volume by id"
    );

    let own = c
        .get(format!("{base}/volumes/vol_tenant_a"))
        .bearer_auth(&viewer_a)
        .send()
        .await
        .unwrap();
    assert_eq!(
        own.status(),
        200,
        "tenant A viewer must fetch their own volume"
    );

    let admin_cross = c
        .get(format!("{base}/volumes/vol_tenant_b"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap();
    assert_eq!(
        admin_cross.status(),
        200,
        "admin must fetch any tenant's volume"
    );

    // --- volumes.csv must not leak the other tenant's row ---
    let csv_a = c
        .get(format!("{base}/volumes.csv"))
        .bearer_auth(&viewer_a)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        csv_a.contains("vol_tenant_a"),
        "CSV must contain the caller's own volume"
    );
    assert!(
        !csv_a.contains("vol_tenant_b"),
        "CSV must not leak another tenant's volume row"
    );

    // --- list_buckets / get_bucket, same shape ---
    let bkts_a: Vec<serde_json::Value> = c
        .get(format!("{base}/buckets"))
        .bearer_auth(&viewer_a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(bkts_a.len(), 1);
    assert_eq!(bkts_a[0]["id"], "bkt_tenant_a");

    let bkt_cross = c
        .get(format!("{base}/buckets/bkt_tenant_b"))
        .bearer_auth(&viewer_a)
        .send()
        .await
        .unwrap();
    assert_eq!(
        bkt_cross.status(),
        404,
        "tenant A viewer must not fetch tenant B's bucket by id"
    );

    let bkts_admin: Vec<serde_json::Value> = c
        .get(format!("{base}/buckets"))
        .bearer_auth(&admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        bkts_admin.len(),
        2,
        "admin should see both tenants' buckets"
    );
}

/// Regression guard for the cross-tenant *write* gap found while adding this file's coverage:
/// `expand_volume`/`create_snapshot`/etc. loaded a resource by id and mutated it with no tenant
/// check at all (unlike the read handlers above), and `create_volume` never checked that a
/// caller-supplied `tenant_id` in the request body matched the caller's own tenant. A
/// tenant-scoped operator must be rejected on both fronts; same-tenant operations must still work.
#[tokio::test]
async fn operator_cannot_write_across_tenants() {
    let secret = "tenant-iso-write-test-secret-32b!!";
    let (addr, pool) = spawn_auth(secret).await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = client();

    seed_volume(&pool, "vol_tenant_a_w", "tenant-a", "a-vol-w").await;
    seed_volume(&pool, "vol_tenant_b_w", "tenant-b", "b-vol-w").await;
    seed_bucket(&pool, "bkt_tenant_a_w", "tenant-a", "a-bucket-w").await;
    seed_bucket(&pool, "bkt_tenant_b_w", "tenant-b", "b-bucket-w").await;

    let (operator_a, _, _) =
        atlas_gateway::auth::mint_token(secret, "alice-op", "operator", "tenant-a", 3600).unwrap();

    // --- create_volume: caller-supplied tenant_id must match the actor's own tenant ---
    let spoofed_create = c
        .post(format!("{base}/volumes"))
        .bearer_auth(&operator_a)
        .json(&serde_json::json!({
            "tenant_id": "tenant-b", "name": "spoofed-vol", "size_bytes": 1073741824i64,
            "policy": "database", "kubernetes": { "namespace": "default" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        spoofed_create.status(),
        403,
        "tenant A operator must not create a volume attributed to tenant B"
    );

    let own_create = c
        .post(format!("{base}/volumes"))
        .bearer_auth(&operator_a)
        .json(&serde_json::json!({
            "tenant_id": "tenant-a", "name": "own-vol", "size_bytes": 1073741824i64,
            "policy": "database", "kubernetes": { "namespace": "default" }
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        own_create.status(),
        202,
        "tenant A operator must still be able to create a volume for their own tenant"
    );

    // --- expand_volume: an existing cross-tenant resource must not be mutable ---
    let cross_expand = c
        .post(format!("{base}/volumes/vol_tenant_b_w/expand"))
        .bearer_auth(&operator_a)
        .json(&serde_json::json!({ "new_size_bytes": 2147483648i64 }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        cross_expand.status(),
        404,
        "tenant A operator must not expand tenant B's volume"
    );

    let own_expand = c
        .post(format!("{base}/volumes/vol_tenant_a_w/expand"))
        .bearer_auth(&operator_a)
        .json(&serde_json::json!({ "new_size_bytes": 2147483648i64 }))
        .send()
        .await
        .unwrap();
    assert_eq!(
        own_expand.status(),
        202,
        "tenant A operator must still be able to expand their own tenant's volume"
    );

    // --- delete_bucket: same shape, different resource type + gateway module ---
    let cross_delete = c
        .delete(format!("{base}/buckets/bkt_tenant_b_w"))
        .bearer_auth(&operator_a)
        .send()
        .await
        .unwrap();
    assert_eq!(
        cross_delete.status(),
        404,
        "tenant A operator must not delete tenant B's bucket"
    );
}

/// Seed a backend with one cluster (no pools, OSDs or volumes of its own).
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

/// `GET /fleet`: operator-only, a viewer is refused, an operator sees every cluster, and a
/// tenant-confined operator sees only the clusters that hold its volumes, with no alert count.
#[tokio::test]
async fn fleet_is_operator_only_and_tenant_confined() {
    let secret = "tenant-iso-test-secret-key-32-bytes!!";
    let (addr, pool) = spawn_auth(secret).await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = client();

    seed_cluster(&pool, "bkd_fleet_a", "fleet-a").await;
    seed_cluster(&pool, "bkd_fleet_b", "fleet-b").await;
    let mut va = atlas_api_types::StorageVolume {
        id: "vol_fleet_a".into(),
        cluster_id: Some("fleet-a".into()),
        pool_id: None,
        name: "fa".into(),
        kind: atlas_api_types::VolumeKind::Block,
        backend_native_id: Some("rbd:pool/vol_fleet_a".into()),
        size_bytes: 1,
        used_bytes: None,
        state: "bound".into(),
        health: atlas_api_types::Health::Ok,
        kubernetes_namespace: None,
        pvc_name: None,
        storage_class_name: None,
    };
    atlas_inventory::upsert_volume(&pool, "bkd_fleet_a", "tenant-a", &va, None)
        .await
        .unwrap();
    va.id = "vol_fleet_b".into();
    va.cluster_id = Some("fleet-b".into());
    va.backend_native_id = Some("rbd:pool/vol_fleet_b".into());
    atlas_inventory::upsert_volume(&pool, "bkd_fleet_b", "tenant-b", &va, None)
        .await
        .unwrap();

    let token = |user: &str, role: &str, tenant: &str| {
        atlas_gateway::auth::mint_token(secret, user, role, tenant, 3600)
            .unwrap()
            .0
    };
    let get = |t: String| {
        let c = c.clone();
        let url = format!("{base}/fleet");
        async move { c.get(url).bearer_auth(t).send().await.unwrap() }
    };

    assert_eq!(
        get(token("v", "viewer", "global")).await.status(),
        403,
        "the fleet is operator-only"
    );

    let all: serde_json::Value = get(token("op", "operator", "global"))
        .await
        .json()
        .await
        .unwrap();
    let names: Vec<_> = all["clusters"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap().to_string())
        .collect();
    assert!(
        names.contains(&"fleet-a".to_string()) && names.contains(&"fleet-b".to_string()),
        "{names:?}"
    );

    let mine: serde_json::Value = get(token("op-a", "operator", "tenant-a"))
        .await
        .json()
        .await
        .unwrap();
    let rows = mine["clusters"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{mine}");
    assert_eq!(rows[0]["name"], "fleet-a");
    assert_eq!(rows[0]["volumes"], 1);
    assert!(rows[0]["open_alerts"].is_null());
}

/// `GET /clusters`, `/clusters/{id}/health` and `/clusters/{id}/capabilities`: a tenant-confined
/// caller (any role) sees only the clusters that hold its volumes and gets 404 for any other, while
/// a platform (`global`) operator and an admin still see every cluster.
#[tokio::test]
async fn clusters_are_tenant_confined() {
    let secret = "tenant-iso-test-secret-key-32-bytes!!";
    let (addr, pool) = spawn_auth(secret).await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = client();

    seed_cluster(&pool, "bkd_cl_a", "cl-a").await;
    seed_cluster(&pool, "bkd_cl_b", "cl-b").await;
    let mut v = atlas_api_types::StorageVolume {
        id: "vol_cl_a".into(),
        cluster_id: Some("cl-a".into()),
        pool_id: None,
        name: "ca".into(),
        kind: atlas_api_types::VolumeKind::Block,
        backend_native_id: Some("rbd:pool/vol_cl_a".into()),
        size_bytes: 1,
        used_bytes: None,
        state: "bound".into(),
        health: atlas_api_types::Health::Ok,
        kubernetes_namespace: None,
        pvc_name: None,
        storage_class_name: None,
    };
    atlas_inventory::upsert_volume(&pool, "bkd_cl_a", "tenant-a", &v, None)
        .await
        .unwrap();
    v.id = "vol_cl_b".into();
    v.cluster_id = Some("cl-b".into());
    v.backend_native_id = Some("rbd:pool/vol_cl_b".into());
    atlas_inventory::upsert_volume(&pool, "bkd_cl_b", "tenant-b", &v, None)
        .await
        .unwrap();

    let token = |user: &str, role: &str, tenant: &str| {
        atlas_gateway::auth::mint_token(secret, user, role, tenant, 3600)
            .unwrap()
            .0
    };
    let get = |path: &'static str, t: String| {
        let c = c.clone();
        let url = format!("{base}{path}");
        async move { c.get(url).bearer_auth(t).send().await.unwrap() }
    };
    let ids = |v: &serde_json::Value| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|r| r["id"].as_str().unwrap().to_string())
            .collect()
    };

    // Tenant-confined callers, viewer and operator alike, see only their own cluster.
    for (user, role) in [("va", "viewer"), ("oa", "operator")] {
        let mine: serde_json::Value = get("/clusters", token(user, role, "tenant-a"))
            .await
            .json()
            .await
            .unwrap();
        assert_eq!(ids(&mine), ["cl-a"], "{role}: {mine}");
        assert_eq!(
            get("/clusters/cl-a/health", token(user, role, "tenant-a"))
                .await
                .status(),
            200
        );
        for path in ["/clusters/cl-b/health", "/clusters/cl-b/capabilities"] {
            assert_eq!(
                get(path, token(user, role, "tenant-a")).await.status(),
                404,
                "{role} {path}: another tenant's cluster must look absent"
            );
        }
    }

    // A tenant with no volumes sees no clusters.
    let none: serde_json::Value = get("/clusters", token("vc", "viewer", "tenant-c"))
        .await
        .json()
        .await
        .unwrap();
    assert!(none.as_array().unwrap().is_empty(), "{none}");

    // Platform operators and admins are unconfined.
    for (user, role, tenant) in [("op", "operator", "global"), ("ad", "admin", "tenant-a")] {
        let all: serde_json::Value = get("/clusters", token(user, role, tenant))
            .await
            .json()
            .await
            .unwrap();
        let got = ids(&all);
        assert!(
            got.contains(&"cl-a".to_string()) && got.contains(&"cl-b".to_string()),
            "{role}: {got:?}"
        );
        assert_eq!(
            get("/clusters/cl-b/health", token(user, role, tenant))
                .await
                .status(),
            200
        );
    }
}

/// `GET /backends` and `/backends/summary` are infrastructure data. A viewer is refused the list; a
/// tenant-confined operator gets only the backends holding its volumes, without `connection_ref`,
/// and is refused the fleet-wide summary; a platform operator sees every backend but not
/// `connection_ref`, which only an admin sees.
#[tokio::test]
async fn backends_are_operator_only_and_tenant_confined() {
    let secret = "tenant-iso-test-secret-key-32-bytes!!";
    let (addr, pool) = spawn_auth(secret).await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = client();

    seed_cluster(&pool, "bkd_bk_a", "bk-a").await;
    seed_cluster(&pool, "bkd_bk_b", "bk-b").await;
    for id in ["bkd_bk_a", "bkd_bk_b"] {
        let mut b = atlas_inventory::get_backend(&pool, id)
            .await
            .unwrap()
            .unwrap();
        b.connection_ref = Some("mon=10.9.9.9:6789;keyring=/etc/ceph/secret.keyring".into());
        atlas_inventory::upsert_backend(&pool, &b).await.unwrap();
    }
    let v = atlas_api_types::StorageVolume {
        id: "vol_bk_a".into(),
        cluster_id: Some("bk-a".into()),
        pool_id: None,
        name: "ba".into(),
        kind: atlas_api_types::VolumeKind::Block,
        backend_native_id: Some("rbd:pool/vol_bk_a".into()),
        size_bytes: 1,
        used_bytes: None,
        state: "bound".into(),
        health: atlas_api_types::Health::Ok,
        kubernetes_namespace: None,
        pvc_name: None,
        storage_class_name: None,
    };
    atlas_inventory::upsert_volume(&pool, "bkd_bk_a", "tenant-a", &v, None)
        .await
        .unwrap();

    let token = |user: &str, role: &str, tenant: &str| {
        atlas_gateway::auth::mint_token(secret, user, role, tenant, 3600)
            .unwrap()
            .0
    };
    let get = |path: &'static str, t: String| {
        let c = c.clone();
        let url = format!("{base}{path}");
        async move { c.get(url).bearer_auth(t).send().await.unwrap() }
    };
    let ids = |v: &serde_json::Value| -> Vec<String> {
        v.as_array()
            .unwrap()
            .iter()
            .map(|b| b["id"].as_str().unwrap().to_string())
            .collect()
    };

    // A tenant viewer is refused the list and the summary.
    assert_eq!(
        get("/backends", token("v", "viewer", "tenant-a"))
            .await
            .status(),
        403
    );
    assert_eq!(
        get("/backends/summary", token("v", "viewer", "tenant-a"))
            .await
            .status(),
        403
    );
    // A platform viewer is refused the list (operator-only) but keeps the summary.
    assert_eq!(
        get("/backends", token("v", "viewer", "global"))
            .await
            .status(),
        403
    );
    assert_eq!(
        get("/backends/summary", token("v", "viewer", "global"))
            .await
            .status(),
        200
    );
    // A tenant operator is refused the fleet-wide summary.
    assert_eq!(
        get("/backends/summary", token("op-a", "operator", "tenant-a"))
            .await
            .status(),
        403
    );

    // A tenant operator sees only its own backend, with no connection_ref.
    let mine: serde_json::Value = get("/backends", token("op-a", "operator", "tenant-a"))
        .await
        .json()
        .await
        .unwrap();
    assert_eq!(ids(&mine), vec!["bkd_bk_a".to_string()], "{mine}");
    assert!(mine[0]["connection_ref"].is_null(), "{mine}");
    let none: serde_json::Value = get("/backends", token("op-z", "operator", "tenant-z"))
        .await
        .json()
        .await
        .unwrap();
    assert!(none.as_array().unwrap().is_empty(), "{none}");

    // A platform operator sees both backends, without connection_ref; an admin sees it.
    let op: serde_json::Value = get("/backends", token("op", "operator", "global"))
        .await
        .json()
        .await
        .unwrap();
    let op_ids = ids(&op);
    assert!(op_ids.contains(&"bkd_bk_a".to_string()) && op_ids.contains(&"bkd_bk_b".to_string()));
    assert!(op
        .as_array()
        .unwrap()
        .iter()
        .all(|b| b["connection_ref"].is_null()));
    let admin: serde_json::Value = get("/backends", token("ad", "admin", "global"))
        .await
        .json()
        .await
        .unwrap();
    assert!(
        admin.as_array().unwrap().iter().any(|b| b["connection_ref"]
            .as_str()
            .is_some_and(|s| s.contains("10.9.9.9"))),
        "{admin}"
    );
    let sum = get("/backends/summary", token("op", "operator", "global")).await;
    assert_eq!(sum.status(), 200);
}

/// `GET /kubernetes/pvcs` and `/pvs` list the whole cluster, so they are platform-operator only:
/// a viewer and a tenant-confined operator are refused; a platform operator is let through to the
/// driver (502 here, since no cluster is attached in tests).
#[tokio::test]
async fn kubernetes_lists_are_platform_operator_only() {
    let secret = "tenant-iso-test-secret-key-32-bytes!!";
    let (addr, _pool) = spawn_auth(secret).await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = client();
    for path in ["kubernetes/pvcs", "kubernetes/pvs"] {
        for (user, role, tenant, want) in [
            ("v", "viewer", "global", 403),
            ("op-a", "operator", "tenant-a", 403),
            ("op", "operator", "global", 502),
        ] {
            let t = atlas_gateway::auth::mint_token(secret, user, role, tenant, 3600)
                .unwrap()
                .0;
            let r = c
                .get(format!("{base}/{path}"))
                .bearer_auth(t)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), want, "{path} as {role}/{tenant}");
        }
    }
}

/// `GET /rbd-images` and `GET /rbd-images/{pool}/{image}/snapshots`: a tenant-confined caller lists
/// only the images of its own volumes and reads snapshots of those alone (an unowned or another
/// tenant's image is a 404); the owner and a platform (`global`) operator still can.
#[tokio::test]
async fn rbd_image_reads_are_tenant_confined() {
    let secret = "tenant-iso-test-secret-key-32-bytes!!";
    let (addr, pool) = spawn_auth(secret).await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = client();

    seed_cluster(&pool, "bkd_rbd_a", "rbd-a").await;
    let mut v = atlas_api_types::StorageVolume {
        id: "vol_rbdp_img-a".into(),
        cluster_id: Some("rbd-a".into()),
        pool_id: None,
        name: "img-a".into(),
        kind: atlas_api_types::VolumeKind::Block,
        backend_native_id: Some("rbd:rbdp/img-a".into()),
        size_bytes: 1,
        used_bytes: None,
        state: "bound".into(),
        health: atlas_api_types::Health::Ok,
        kubernetes_namespace: None,
        pvc_name: None,
        storage_class_name: None,
    };
    atlas_inventory::upsert_volume(&pool, "bkd_rbd_a", "tenant-a", &v, None)
        .await
        .unwrap();
    v.id = "vol_rbdp_img-b".into();
    v.name = "img-b".into();
    v.backend_native_id = Some("rbd:rbdp/img-b".into());
    atlas_inventory::upsert_volume(&pool, "bkd_rbd_a", "tenant-b", &v, None)
        .await
        .unwrap();
    for img in ["img-a", "img-b", "orphan"] {
        atlas_inventory::rbd_snapshots::create(&pool, "rbdp", img, "s1")
            .await
            .unwrap();
    }

    let token = |user: &str, role: &str, tenant: &str| {
        atlas_gateway::auth::mint_token(secret, user, role, tenant, 3600)
            .unwrap()
            .0
    };
    let get = |t: String, path: &'static str| {
        let c = c.clone();
        let url = format!("{base}{path}");
        async move { c.get(url).bearer_auth(t).send().await.unwrap() }
    };
    let images = |t: String| {
        let r = get(t, "/rbd-images?pool=rbdp");
        async move {
            let r = r.await;
            assert_eq!(r.status(), 200);
            let b: serde_json::Value = r.json().await.unwrap();
            let mut n: Vec<String> = b["images"]
                .as_array()
                .unwrap()
                .iter()
                .map(|x| x.as_str().unwrap().to_string())
                .collect();
            n.sort();
            n
        }
    };

    // Listing: a tenant (any role) sees its own images only; a platform operator sees the pool.
    assert_eq!(images(token("va", "viewer", "tenant-a")).await, ["img-a"]);
    assert_eq!(images(token("oa", "operator", "tenant-b")).await, ["img-b"]);
    assert_eq!(
        images(token("op", "operator", "global")).await,
        ["img-a", "img-b"]
    );
    assert_eq!(
        images(token("ad", "admin", "tenant-a")).await,
        ["img-a", "img-b"]
    );

    // Snapshots: owner and platform operator read; another tenant and an unowned image are 404.
    let snaps = |t: &str, p: &'static str| get(token("u", "viewer", t), p);
    assert_eq!(
        snaps("tenant-a", "/rbd-images/rbdp/img-a/snapshots")
            .await
            .status(),
        200
    );
    assert_eq!(
        snaps("tenant-a", "/rbd-images/rbdp/img-b/snapshots")
            .await
            .status(),
        404
    );
    assert_eq!(
        snaps("tenant-a", "/rbd-images/rbdp/orphan/snapshots")
            .await
            .status(),
        404
    );
    assert_eq!(
        snaps("global", "/rbd-images/rbdp/orphan/snapshots")
            .await
            .status(),
        200
    );
    let r = get(
        token("ad", "admin", "tenant-a"),
        "/rbd-images/rbdp/img-b/snapshots",
    )
    .await;
    assert_eq!(r.status(), 200);
    let b: serde_json::Value = r.json().await.unwrap();
    assert_eq!(b["snapshots"], serde_json::json!(["s1"]));
}
