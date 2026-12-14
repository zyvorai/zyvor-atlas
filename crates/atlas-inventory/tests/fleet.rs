// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! The fleet overview: one row per cluster, with what each holds and which alerts name it.

use atlas_api_types::{
    BackendMode, BackendType, Capabilities, DiscoveryResult, Health, Osd, StorageBackend,
    StorageCluster, StorageHealth, StoragePool, StorageVolume, VolumeKind,
};
use serde_json::json;

async fn inventory(label: &str) -> sqlx::AnyPool {
    let path = std::env::temp_dir().join(format!("atlas-{label}-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let pool = atlas_inventory::connect(&url).await.unwrap();
    atlas_inventory::migrate(&pool, &url).await.unwrap();
    pool
}

fn backend(id: &str, kind: BackendType) -> StorageBackend {
    StorageBackend {
        id: id.into(),
        name: id.into(),
        backend_type: kind,
        mode: BackendMode::External,
        status: "active".into(),
        capabilities: Capabilities::default(),
        connection_ref: None,
        cordoned: false,
    }
}

fn volume(id: &str) -> StorageVolume {
    StorageVolume {
        id: id.into(),
        cluster_id: None,
        pool_id: None,
        name: id.into(),
        kind: VolumeKind::Block,
        backend_native_id: Some(format!("rbd:pool/{id}")),
        size_bytes: 1,
        used_bytes: None,
        state: "available".into(),
        health: Health::Ok,
        kubernetes_namespace: None,
        pvc_name: None,
        storage_class_name: None,
    }
}

/// A cluster with one pool and two OSDs (the second down) and the given volumes.
fn listing(
    backend_id: &str,
    cluster: &str,
    health: Health,
    volumes: Vec<StorageVolume>,
) -> DiscoveryResult {
    DiscoveryResult {
        cluster: StorageCluster {
            id: cluster.into(),
            backend_id: backend_id.into(),
            name: cluster.into(),
            native_fsid: None,
            health,
            raw_capacity_bytes: Some(1000),
            used_capacity_bytes: Some(250),
            available_capacity_bytes: Some(750),
        },
        pools: vec![StoragePool {
            id: format!("{cluster}_pool"),
            cluster_id: cluster.into(),
            name: "rbd".into(),
            kind: "rbd".into(),
            device_class: None,
            replica_size: Some(3),
            used_bytes: Some(1),
            max_bytes: Some(2),
            health: Health::Ok,
        }],
        osds: (0..2_i64)
            .map(|n| Osd {
                id: n,
                cluster_id: cluster.into(),
                up: n == 0,
                in_cluster: true,
                device_class: None,
                host: None,
                used_bytes: None,
                capacity_bytes: None,
            })
            .collect(),
        volumes,
        health: StorageHealth {
            status: health,
            summary: String::new(),
            raw_capacity_bytes: None,
            used_capacity_bytes: None,
            available_capacity_bytes: None,
            recovering: false,
            degraded_objects: 0,
        },
    }
}

async fn add(
    pool: &sqlx::AnyPool,
    b: &str,
    kind: BackendType,
    cluster: &str,
    health: Health,
    vols: Vec<StorageVolume>,
) {
    atlas_inventory::upsert_backend(pool, &backend(b, kind))
        .await
        .unwrap();
    atlas_inventory::upsert_discovery(pool, b, &listing(b, cluster, health, vols), true)
        .await
        .unwrap();
}

#[tokio::test]
async fn each_cluster_gets_its_own_row_with_its_own_counts() {
    let pool = inventory("fleet").await;
    add(
        &pool,
        "bkd_a",
        BackendType::Ceph,
        "alpha",
        Health::Ok,
        vec![volume("va1"), volume("va2")],
    )
    .await;
    add(
        &pool,
        "bkd_b",
        BackendType::Zfs,
        "beta",
        Health::Warn,
        vec![volume("vb1")],
    )
    .await;

    let rows = atlas_inventory::fleet(&pool, None).await.unwrap();
    assert_eq!(rows.len(), 2);
    let alpha = rows.iter().find(|r| r["name"] == "alpha").unwrap();
    let beta = rows.iter().find(|r| r["name"] == "beta").unwrap();
    assert_eq!(
        (alpha["volumes"].as_i64(), beta["volumes"].as_i64()),
        (Some(2), Some(1))
    );
    assert_eq!(
        (
            alpha["pools"].as_i64(),
            alpha["osds"].as_i64(),
            alpha["osds_up"].as_i64()
        ),
        (Some(1), Some(2), Some(1))
    );
    assert_eq!(beta["backend_type"], "zfs");
    assert_eq!(beta["raw_capacity_bytes"], 1000);
    assert_eq!(alpha["cordoned"], false);
}

#[tokio::test]
async fn alerts_count_only_for_the_cluster_they_name() {
    let pool = inventory("fleet-alerts").await;
    add(
        &pool,
        "bkd_a",
        BackendType::Ceph,
        "alpha",
        Health::Ok,
        vec![],
    )
    .await;
    add(&pool, "bkd_b", BackendType::Zfs, "beta", Health::Ok, vec![]).await;
    let raise = |id: &'static str, kind: &'static str, resource: &'static str| {
        let pool = pool.clone();
        async move {
            atlas_inventory::alerts::upsert_open(
                &pool,
                id,
                "warning",
                "monitor",
                kind,
                resource,
                "t",
                "d",
                &json!({}),
            )
            .await
            .unwrap();
        }
    };
    raise("a1", "cluster", "alpha").await;
    raise("a2", "pool", "alpha_pool").await;
    raise("alert_osd_down_alpha_1", "osd", "osd.1").await;
    // Same OSD number on another cluster: it must not count for alpha.
    raise("alert_osd_down_beta_1", "osd", "osd.1").await;
    raise("a4", "cluster", "capacity").await; // gateway-wide: counts for nobody

    let rows = atlas_inventory::fleet(&pool, None).await.unwrap();
    let count =
        |name: &str| rows.iter().find(|r| r["name"] == name).unwrap()["open_alerts"].as_i64();
    assert_eq!(count("alpha"), Some(3));
    assert_eq!(count("beta"), Some(1));

    atlas_inventory::alerts::resolve(&pool, "a1").await.unwrap();
    let rows = atlas_inventory::fleet(&pool, None).await.unwrap();
    assert_eq!(
        rows.iter().find(|r| r["name"] == "alpha").unwrap()["open_alerts"],
        2
    );
}

#[tokio::test]
async fn a_tenant_sees_only_clusters_that_hold_its_volumes() {
    let pool = inventory("fleet-tenant").await;
    atlas_inventory::upsert_backend(&pool, &backend("bkd_a", BackendType::Ceph))
        .await
        .unwrap();
    atlas_inventory::upsert_backend(&pool, &backend("bkd_b", BackendType::Zfs))
        .await
        .unwrap();
    let va = volume("va");
    let vb = volume("vb");
    let da = listing("bkd_a", "alpha", Health::Ok, vec![va.clone()]);
    let db = listing("bkd_b", "beta", Health::Ok, vec![vb.clone()]);
    atlas_inventory::upsert_discovery(&pool, "bkd_a", &da, true)
        .await
        .unwrap();
    atlas_inventory::upsert_discovery(&pool, "bkd_b", &db, true)
        .await
        .unwrap();
    atlas_inventory::upsert_volume(&pool, "bkd_a", "acme", &va, Some("alpha"))
        .await
        .unwrap();

    let rows = atlas_inventory::fleet(&pool, Some("acme")).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "alpha");
    assert_eq!(rows[0]["volumes"], 1);
    assert!(
        rows[0]["open_alerts"].is_null(),
        "alerts are not attributed per tenant"
    );
}

/// A backend with two clusters: a volume that names its cluster is counted there only, and one that
/// names none is not counted in both (it belongs to no row), while on a single-cluster backend it
/// still counts for that cluster.
#[tokio::test]
async fn a_volume_is_never_counted_in_two_clusters_of_one_backend() {
    let pool = inventory("fleet-two-clusters").await;
    atlas_inventory::upsert_backend(&pool, &backend("bkd_multi", BackendType::Ceph))
        .await
        .unwrap();
    atlas_inventory::upsert_backend(&pool, &backend("bkd_solo", BackendType::Zfs))
        .await
        .unwrap();
    for cluster in ["x", "y"] {
        let d = listing("bkd_multi", cluster, Health::Ok, vec![]);
        atlas_inventory::upsert_discovery(&pool, "bkd_multi", &d, false)
            .await
            .unwrap();
    }
    let d = listing("bkd_solo", "solo", Health::Ok, vec![]);
    atlas_inventory::upsert_discovery(&pool, "bkd_solo", &d, false)
        .await
        .unwrap();

    let mut named = volume("v_named");
    named.cluster_id = Some("x".into());
    let loose = volume("v_loose"); // cluster_id None
    atlas_inventory::upsert_volume(&pool, "bkd_multi", "acme", &named, None)
        .await
        .unwrap();
    atlas_inventory::upsert_volume(&pool, "bkd_multi", "acme", &loose, None)
        .await
        .unwrap();
    atlas_inventory::upsert_volume(&pool, "bkd_solo", "acme", &volume("v_solo"), None)
        .await
        .unwrap();

    let rows = atlas_inventory::fleet(&pool, None).await.unwrap();
    assert_eq!(rows.len(), 3, "{rows:?}");
    let count = |name: &str| rows.iter().find(|r| r["name"] == name).unwrap()["volumes"].as_i64();
    assert_eq!(count("x"), Some(1), "only the volume that names x");
    assert_eq!(count("y"), Some(0), "the loose volume is not counted in y");
    assert_eq!(
        count("solo"),
        Some(1),
        "a single-cluster backend keeps its loose volume"
    );

    // A tenant whose only volume is the loose one sees no multi-cluster row for it.
    let rows = atlas_inventory::fleet(&pool, Some("acme")).await.unwrap();
    let names: Vec<_> = rows.iter().map(|r| r["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["solo", "x"]);
}
