// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Volume-full alerts and the usage refresh that feeds them.

use atlas_api_types::{
    BackendMode, BackendType, Capabilities, Health, StorageBackend, StorageVolume, VolumeKind,
};
use atlas_driver_ceph::FakeCephDriver;
use atlas_driver_core::StorageDriver;

const BACKEND: &str = "bkd_ceph_lab";

fn volume(id: &str, kind: VolumeKind, size: i64, used: Option<i64>) -> StorageVolume {
    StorageVolume {
        id: id.into(),
        cluster_id: None,
        pool_id: None,
        name: id.into(),
        kind,
        backend_native_id: Some(format!("rbd:pool/{id}")),
        size_bytes: size,
        used_bytes: used,
        state: "available".into(),
        health: Health::Ok,
        kubernetes_namespace: None,
        pvc_name: None,
        storage_class_name: None,
    }
}

async fn inventory(dir: &std::path::Path) -> sqlx::AnyPool {
    let url = format!("sqlite://{}?mode=rwc", dir.join("a.db").display());
    let pool = atlas_inventory::connect(&url).await.unwrap();
    atlas_inventory::migrate(&pool, &url).await.unwrap();
    atlas_inventory::upsert_backend(
        &pool,
        &StorageBackend {
            id: BACKEND.into(),
            name: "ceph".into(),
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
    pool
}

async fn put(pool: &sqlx::AnyPool, v: StorageVolume) {
    atlas_inventory::upsert_volume(pool, BACKEND, "tenant-a", &v, None)
        .await
        .unwrap();
}

/// `(volume id, severity)` of the open volume alerts.
async fn open(pool: &sqlx::AnyPool) -> Vec<(String, String)> {
    atlas_monitor::evaluate(pool).await.unwrap();
    let mut out: Vec<_> = atlas_inventory::alerts::list(pool, Some("open"))
        .await
        .unwrap()
        .into_iter()
        .filter(|a| a.resource_type == "volume")
        .map(|a| (a.resource_id, a.severity))
        .collect();
    out.sort();
    out
}

#[tokio::test]
async fn volume_alerts_follow_usage_and_clear_on_recovery_or_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let pool = inventory(dir.path()).await;
    let block = VolumeKind::Block;
    put(&pool, volume("ok", block, 100, Some(50))).await;
    put(&pool, volume("warn", block, 100, Some(85))).await;
    put(&pool, volume("crit", block, 100, Some(99))).await;
    put(&pool, volume("unsized", block, 0, Some(99))).await;
    // Its size is its current usage, not a limit.
    let fs = VolumeKind::Filesystem;
    put(&pool, volume("vol_native_fs_1", fs, 100, Some(100))).await;

    let both = vec![
        ("crit".to_string(), "critical".to_string()),
        ("warn".to_string(), "warning".to_string()),
    ];
    assert_eq!(open(&pool).await, both);

    // An unmeasured volume keeps its alert.
    put(&pool, volume("warn", block, 100, None)).await;
    assert_eq!(open(&pool).await, both);

    put(&pool, volume("warn", block, 200, Some(85))).await;
    assert_eq!(open(&pool).await, both[..1].to_vec());

    sqlx::query("DELETE FROM storage_volumes WHERE id='crit'")
        .execute(&pool)
        .await
        .unwrap();
    assert!(open(&pool).await.is_empty());
}

#[tokio::test]
async fn a_usage_refresh_updates_known_volumes_only() {
    let dir = tempfile::tempdir().unwrap();
    let pool = inventory(dir.path()).await;
    let driver = FakeCephDriver::new(BACKEND);
    let listed = driver
        .discover()
        .await
        .unwrap()
        .volumes
        .into_iter()
        .find(|v| v.used_bytes.is_some() && v.backend_native_id.is_some())
        .unwrap();
    let mut known = volume("known", VolumeKind::Block, 100, None);
    known.backend_native_id = listed.backend_native_id.clone();
    put(&pool, known).await;

    let updated = atlas_monitor::volumes::refresh_usage(&pool, &driver)
        .await
        .unwrap();
    assert_eq!(updated, 1);
    let all = atlas_inventory::list_volumes(&pool).await.unwrap();
    assert_eq!(all.len(), 1, "a refresh adds no volume");
    assert_eq!(all[0].used_bytes, listed.used_bytes);
    assert_eq!(all[0].size_bytes, 100, "a refresh resizes no volume");
}
