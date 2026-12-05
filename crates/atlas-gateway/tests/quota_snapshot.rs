// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Quota admission against work that finishes while usage is being read.
//!
//! Finishing work records the volume and then gives back its claim, without waiting for admissions.
//! The interleaving is forced here: the admission is held in the middle of reading the tenant's
//! volumes while the other request finishes. It needs Postgres (`ATLAS_TEST_DATABASE_URL`); on
//! SQLite an admission holds the database's write lock throughout, so nothing can finish meanwhile.

use std::time::Duration;

use atlas_api_types::{
    BackendMode, BackendType, Capabilities, Health, StorageBackend, StorageVolume, VolumeKind,
};
use atlas_inventory::tenants::{self, Claim, QuotaCheck};
use sqlx::AnyPool;

mod common;

const BACKEND: &str = "bkd_ceph_lab";
const TENANT: &str = "ten-a";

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

async fn run(pool: &AnyPool, sql: &'static str) {
    sqlx::query(sql).execute(pool).await.unwrap();
}

/// A database where `ten-a` has one volume of 1 byte, `vol_new` is listed but not yet its own, and
/// reading any of `ten-a`'s volumes waits while advisory lock 42 is held. `None` on SQLite.
async fn gated_database(max_bytes: i64, max_volumes: i64) -> Option<AnyPool> {
    if !std::env::var("ATLAS_TEST_DATABASE_URL").is_ok_and(|v| !v.trim().is_empty()) {
        return None;
    }
    let url = common::fresh_database_url("quota-snapshot").await;
    let pool = atlas_inventory::connect(&url).await.unwrap();
    atlas_inventory::migrate(&pool, &url).await.unwrap();
    atlas_inventory::upsert_backend(
        &pool,
        &StorageBackend {
            id: BACKEND.into(),
            name: "ceph".into(),
            backend_type: BackendType::Ceph,
            mode: BackendMode::ManagedRook,
            status: "active".into(),
            capabilities: Capabilities::default(),
            connection_ref: None,
            cordoned: false,
        },
    )
    .await
    .unwrap();
    tenants::set_quota(&pool, TENANT, max_bytes, max_volumes)
        .await
        .unwrap();
    for (id, tenant) in [("vol_old", TENANT), ("vol_new", "global")] {
        atlas_inventory::upsert_volume(&pool, BACKEND, tenant, &volume(id), None)
            .await
            .unwrap();
    }
    run(&pool, "ALTER TABLE storage_volumes RENAME TO volumes_real").await;
    run(
        &pool,
        "CREATE FUNCTION quota_gate(t TEXT) RETURNS BOOLEAN LANGUAGE plpgsql VOLATILE AS $$
         BEGIN
             IF t = 'ten-a' THEN PERFORM pg_advisory_xact_lock_shared(42); END IF;
             RETURN TRUE;
         END $$",
    )
    .await;
    run(
        &pool,
        "CREATE VIEW storage_volumes AS SELECT * FROM volumes_real WHERE quota_gate(tenant_id)",
    )
    .await;
    Some(pool)
}

async fn admit(pool: &AnyPool, id: &str, volume_id: &str, target_bytes: i64) -> QuotaCheck {
    let claim = Claim {
        id,
        volume_id,
        target_bytes,
    };
    tenants::admit(pool, TENANT, claim).await.unwrap()
}

/// Admit a second request, and let the first one record its result (`record`, then releasing
/// `claim`) while the second is part-way through reading the tenant's volumes.
async fn admit_while_finishing(
    pool: &AnyPool,
    record: &'static str,
    claim: &str,
    second_volume: &'static str,
    second_bytes: i64,
) -> QuotaCheck {
    let mut gate = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM pg_advisory_xact_lock(42)")
        .execute(&mut *gate)
        .await
        .unwrap();
    let second = {
        let pool = pool.clone();
        tokio::spawn(async move { admit(&pool, "second", second_volume, second_bytes).await })
    };
    let mut waiting = 0_i64;
    for _ in 0..200 {
        waiting = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pg_locks
              WHERE locktype = 'advisory' AND NOT granted
                AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(waiting, 1, "the second admission never reached the volumes");
    run(pool, record).await;
    tenants::release_claim(pool, claim).await.unwrap();
    gate.commit().await.unwrap();
    second.await.unwrap()
}

#[tokio::test]
async fn a_create_that_finishes_during_an_admission_still_counts() {
    let Some(pool) = gated_database(0, 2).await else {
        return;
    };
    assert!(matches!(
        admit(&pool, "first", "first", 1).await,
        QuotaCheck::Ok
    ));
    tenants::claim_volume(&pool, "first", "vol_new")
        .await
        .unwrap();
    let second = admit_while_finishing(
        &pool,
        "UPDATE volumes_real SET tenant_id = 'ten-a' WHERE id = 'vol_new'",
        "first",
        "second",
        1,
    )
    .await;
    assert!(
        matches!(
            second,
            QuotaCheck::Count {
                limit: 2,
                current: 2
            }
        ),
        "a third volume was admitted under a limit of two"
    );
}

#[tokio::test]
async fn an_expand_that_finishes_during_an_admission_still_counts() {
    let Some(pool) = gated_database(10, 0).await else {
        return;
    };
    assert!(matches!(
        admit(&pool, "first", "vol_old", 8).await,
        QuotaCheck::Ok
    ));
    let second = admit_while_finishing(
        &pool,
        "UPDATE volumes_real SET size_bytes = 8 WHERE id = 'vol_old'",
        "first",
        "second",
        5,
    )
    .await;
    assert!(
        matches!(
            second,
            QuotaCheck::Bytes {
                limit: 10,
                would_be: 13
            }
        ),
        "13 bytes were admitted under a limit of 10"
    );
}
