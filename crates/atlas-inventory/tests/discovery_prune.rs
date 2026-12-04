// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Which volumes a discovery pass removes once its backend stops listing them.

use atlas_api_types::{
    BackendMode, BackendType, Capabilities, DiscoveryResult, Health, StorageBackend,
    StorageCluster, StorageHealth, StorageVolume, VolumeKind,
};

const BACKEND: &str = "bkd_native";

fn filesystem(id: &str, native: &str) -> StorageVolume {
    StorageVolume {
        id: id.into(),
        cluster_id: None,
        pool_id: None,
        name: id.into(),
        kind: VolumeKind::Filesystem,
        backend_native_id: Some(native.into()),
        size_bytes: 1,
        used_bytes: None,
        state: "available".into(),
        health: Health::Ok,
        kubernetes_namespace: None,
        pvc_name: None,
        storage_class_name: None,
    }
}

fn listing(volumes: Vec<StorageVolume>) -> DiscoveryResult {
    DiscoveryResult {
        cluster: StorageCluster {
            id: "cls".into(),
            backend_id: BACKEND.into(),
            name: "cls".into(),
            native_fsid: None,
            health: Health::Ok,
            raw_capacity_bytes: None,
            used_capacity_bytes: None,
            available_capacity_bytes: None,
        },
        pools: vec![],
        osds: vec![],
        volumes,
        health: StorageHealth {
            status: Health::Ok,
            summary: String::new(),
            raw_capacity_bytes: None,
            used_capacity_bytes: None,
            available_capacity_bytes: None,
            recovering: false,
            degraded_objects: 0,
        },
    }
}

#[tokio::test]
async fn native_filesystems_deleted_outside_atlas_are_pruned() {
    let path = std::env::temp_dir().join(format!("atlas-prune-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let pool = atlas_inventory::connect(&url).await.unwrap();
    atlas_inventory::migrate(&pool, &url).await.unwrap();
    atlas_inventory::upsert_backend(
        &pool,
        &StorageBackend {
            id: BACKEND.into(),
            name: "native".into(),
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
    let gone = filesystem("vol_native_fs_gone", "fs:gone");
    let kept = filesystem("vol_native_fs_kept", "fs:kept");
    let claim = filesystem("vol_claim", "pvc/ns/claim");
    for v in [&gone, &kept, &claim] {
        atlas_inventory::upsert_volume(&pool, BACKEND, "global", v, None)
            .await
            .unwrap();
    }
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let listed_at = atlas_inventory::listing_mark();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    // Created while the backend was being listed, so absent from the listing.
    let new = filesystem("vol_native_fs_new", "fs:new");
    atlas_inventory::upsert_volume(&pool, BACKEND, "global", &new, None)
        .await
        .unwrap();

    atlas_inventory::upsert_discovery_since(&pool, BACKEND, &listing(vec![kept]), true, &listed_at)
        .await
        .unwrap();

    for (id, present) in [
        ("vol_native_fs_gone", false),
        ("vol_native_fs_kept", true),
        ("vol_native_fs_new", true),
        ("vol_claim", true),
    ] {
        let found = atlas_inventory::get_volume(&pool, id).await.unwrap();
        assert_eq!(found.is_some(), present, "{id}");
    }
}
