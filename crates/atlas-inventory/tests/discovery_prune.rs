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

fn block(id: &str) -> StorageVolume {
    StorageVolume {
        kind: VolumeKind::Block,
        backend_native_id: Some(format!("rbd:pool/{id}")),
        ..filesystem(id, id)
    }
}

/// A fresh SQLite inventory with the backend registered.
async fn inventory(label: &str) -> sqlx::AnyPool {
    let path = std::env::temp_dir().join(format!("atlas-{label}-{}.db", std::process::id()));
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
    pool
}

async fn record(pool: &sqlx::AnyPool, v: &StorageVolume) {
    atlas_inventory::upsert_volume(pool, BACKEND, "global", v, None)
        .await
        .unwrap();
}

/// Take a listing mark, strictly between the writes before it and those after it.
async fn mark() -> String {
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let listed_at = atlas_inventory::listing_mark();
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    listed_at
}

#[tokio::test]
async fn native_filesystems_deleted_outside_atlas_are_pruned() {
    let pool = inventory("prune").await;
    let gone = filesystem("vol_native_fs_gone", "fs:gone");
    let kept = filesystem("vol_native_fs_kept", "fs:kept");
    let claim = filesystem("vol_claim", "pvc/ns/claim");
    let gone_block = block("vol_block_gone");
    for v in [&gone, &kept, &claim, &gone_block] {
        record(&pool, v).await;
    }
    let listed_at = mark().await;
    // Created while the backend was being listed, so absent from the listing.
    record(&pool, &filesystem("vol_native_fs_new", "fs:new")).await;
    record(&pool, &block("vol_block_new")).await;

    atlas_inventory::upsert_discovery_since(&pool, BACKEND, &listing(vec![kept]), true, &listed_at)
        .await
        .unwrap();

    for (id, present) in [
        ("vol_native_fs_gone", false),
        ("vol_native_fs_kept", true),
        ("vol_native_fs_new", true),
        ("vol_claim", true),
        ("vol_block_gone", false),
        ("vol_block_new", true),
    ] {
        let found = atlas_inventory::get_volume(&pool, id).await.unwrap();
        assert_eq!(found.is_some(), present, "{id}");
    }
}

async fn size_of(pool: &sqlx::AnyPool, id: &str) -> i64 {
    let found = atlas_inventory::get_volume(pool, id).await.unwrap();
    found.expect("still listed").size_bytes
}

#[tokio::test]
async fn a_listing_taken_before_a_resize_does_not_undo_it() {
    let pool = inventory("resize").await;
    let disk = block("vol_block_disk");
    record(&pool, &disk).await;
    let listed_at = mark().await;
    atlas_inventory::set_volume_size(&pool, &disk.id, 5)
        .await
        .unwrap();

    let stale = listing(vec![disk.clone()]);
    atlas_inventory::upsert_discovery_since(&pool, BACKEND, &stale, true, &listed_at)
        .await
        .unwrap();
    assert_eq!(size_of(&pool, &disk.id).await, 5);

    // A listing taken afterwards is believed.
    let listed_at = mark().await;
    atlas_inventory::upsert_discovery_since(&pool, BACKEND, &stale, true, &listed_at)
        .await
        .unwrap();
    assert_eq!(size_of(&pool, &disk.id).await, 1);
}

#[tokio::test]
async fn a_claim_waiting_to_bind_is_not_pruned_and_takes_over_the_discovered_image() {
    let pool = inventory("pending").await;
    let waiting = StorageVolume {
        state: "creating".into(),
        backend_native_id: Some("pvc/ns/waiting".into()),
        ..block("vol_waiting")
    };
    record(&pool, &waiting).await;
    let listed_at = mark().await;
    atlas_inventory::upsert_discovery_since(&pool, BACKEND, &listing(vec![]), true, &listed_at)
        .await
        .unwrap();
    assert!(atlas_inventory::get_volume(&pool, "vol_waiting")
        .await
        .unwrap()
        .is_some());

    // Discovery lists the image before the claim's own record names it.
    record(&pool, &block("vol_pool_img")).await;
    let bound = StorageVolume {
        state: "bound".into(),
        backend_native_id: Some("rbd:pool/vol_pool_img".into()),
        ..waiting
    };
    record(&pool, &bound).await;
    assert!(atlas_inventory::get_volume(&pool, "vol_pool_img")
        .await
        .unwrap()
        .is_none());
    let kept = atlas_inventory::get_volume(&pool, "vol_waiting")
        .await
        .unwrap()
        .expect("kept under its own id");
    assert_eq!(kept.backend_native_id, bound.backend_native_id);
}

#[tokio::test]
async fn an_unmeasured_listing_keeps_the_last_usage() {
    let pool = inventory("usage").await;
    let disk = block("vol_block_used");
    record(&pool, &disk).await;
    for (measured, expected) in [(Some(7), Some(7)), (None, Some(7)), (Some(0), Some(0))] {
        let listed = StorageVolume {
            used_bytes: measured,
            ..disk.clone()
        };
        atlas_inventory::upsert_discovery(&pool, BACKEND, &listing(vec![listed]), true)
            .await
            .unwrap();
        let found = atlas_inventory::get_volume(&pool, &disk.id).await.unwrap();
        assert_eq!(found.expect("still listed").used_bytes, expected);
    }
}

#[tokio::test]
async fn discovery_keeps_the_name_an_rbd_volume_was_created_under() {
    let pool = inventory("names").await;
    let mut created = block("img-1");
    created.id = "vol_created".into();
    created.name = "orders-db".into();
    record(&pool, &created).await;

    let listed_at = mark().await;
    atlas_inventory::upsert_discovery_since(
        &pool,
        BACKEND,
        &listing(vec![block("img-1")]),
        true,
        &listed_at,
    )
    .await
    .unwrap();

    let names: Vec<String> = sqlx::query_scalar("SELECT name FROM storage_volumes")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(names, vec!["orders-db".to_string()]);
}

#[tokio::test]
async fn discovery_does_not_unbind_a_volume_it_knows_nothing_about() {
    let pool = inventory("bound").await;
    let mut created = block("img-1");
    created.state = "bound".into();
    created.kubernetes_namespace = Some("default".into());
    created.pvc_name = Some("claim".into());
    record(&pool, &created).await;

    let mut plain = block("img-1");
    plain.state = "available".into();
    let mut released = plain.clone();
    released.kubernetes_namespace = Some("default".into());
    released.pvc_name = Some("claim".into());

    // No Kubernetes attribution keeps it bound; an unbound claim releases it.
    for (seen, expected) in [(plain, "bound"), (released, "available")] {
        let listed_at = mark().await;
        atlas_inventory::upsert_discovery_since(
            &pool,
            BACKEND,
            &listing(vec![seen]),
            true,
            &listed_at,
        )
        .await
        .unwrap();
        let state: String = sqlx::query_scalar("SELECT state FROM storage_volumes")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(state, expected);
    }
}
