// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Databases created by published releases must keep opening. The fixtures are the
//! `version checksum` rows of `_sqlx_migrations` as the released SQLite gateways wrote them:
//! 0.13.0 (two licence headers mixed, 39 migrations) and 0.13.1 (the same 42 as up to 0.13.4).

use sqlx::migrate::Migrator;
use sqlx::{AnyPool, Row};

const RELEASE_0_13_0: &str = include_str!("fixtures/sqlite-0.13.0.checksums");
const RELEASE_0_13_1: &str = include_str!("fixtures/sqlite-0.13.1.checksums");

fn rows(fixture: &str) -> Vec<(i64, Vec<u8>)> {
    fixture
        .lines()
        .map(|line| {
            let (version, hex) = line.split_once(' ').unwrap();
            let checksum = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect();
            (version.parse().unwrap(), checksum)
        })
        .collect()
}

async fn recorded(pool: &AnyPool) -> Vec<(i64, Vec<u8>)> {
    sqlx::query("SELECT version, checksum FROM _sqlx_migrations ORDER BY version")
        .fetch_all(pool)
        .await
        .unwrap()
        .iter()
        .map(|row| (row.get(0), row.get(1)))
        .collect()
}

/// A database holding the schema and the recorded checksums of a release.
async fn released_database(name: &str, fixture: &str) -> (AnyPool, String, std::path::PathBuf) {
    let path = std::env::temp_dir().join(format!("atlas-{name}-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let pool = atlas_inventory::connect(&url).await.unwrap();
    let released = rows(fixture);
    let last = released.last().unwrap().0;
    let all = sqlx::migrate!("../../migrations");
    Migrator::with_migrations(all.iter().filter(|m| m.version <= last).cloned().collect())
        .run(&pool)
        .await
        .unwrap();
    for (version, checksum) in released {
        let done = sqlx::query("UPDATE _sqlx_migrations SET checksum = $1 WHERE version = $2")
            .bind(checksum)
            .bind(version)
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(done.rows_affected(), 1);
    }
    (pool, url, path)
}

async fn upgrades(name: &str, fixture: &str) {
    let (pool, url, path) = released_database(name, fixture).await;
    let released = rows(fixture);
    // Twice: the second start sees the old checksums again.
    atlas_inventory::migrate(&pool, &url).await.unwrap();
    atlas_inventory::migrate(&pool, &url).await.unwrap();
    let after = recorded(&pool).await;
    assert_eq!(
        after.len(),
        sqlx::migrate!("../../migrations").iter().count()
    );
    // What the release recorded is left alone, so it can still open the database.
    assert_eq!(&after[..released.len()], &released[..]);
    pool.close().await;
    let _ = std::fs::remove_file(path);
}

#[tokio::test]
async fn database_from_0_13_1_to_0_13_4_upgrades() {
    upgrades("upgrade-0-13-1", RELEASE_0_13_1).await;
}

#[tokio::test]
async fn database_from_0_13_0_upgrades() {
    upgrades("upgrade-0-13-0", RELEASE_0_13_0).await;
}

#[tokio::test]
async fn a_checksum_no_release_wrote_is_still_refused() {
    let (pool, url, path) = released_database("upgrade-tampered", RELEASE_0_13_1).await;
    sqlx::query("UPDATE _sqlx_migrations SET checksum = $1 WHERE version = 7")
        .bind(vec![0u8; 48])
        .execute(&pool)
        .await
        .unwrap();
    let error = atlas_inventory::migrate(&pool, &url).await.unwrap_err();
    assert!(
        error
            .to_string()
            .contains("migration 7 was previously applied"),
        "{error}"
    );
    pool.close().await;
    let _ = std::fs::remove_file(path);
}

/// What a rollback meets: the database has a migration the running build does not. It stays
/// refused, and the error says what to do about it.
#[tokio::test]
async fn a_database_upgraded_by_a_newer_build_is_refused_with_a_way_back() {
    let path = std::env::temp_dir().join(format!("atlas-newer-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let pool = atlas_inventory::connect(&url).await.unwrap();
    atlas_inventory::migrate(&pool, &url).await.unwrap();
    sqlx::query(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES (999999, 'from a newer build', TRUE, $1, 0)",
    )
    .bind(vec![0u8; 48])
    .execute(&pool)
    .await
    .unwrap();
    let before = recorded(&pool).await;
    let error = atlas_inventory::migrate(&pool, &url).await.unwrap_err();
    let error = format!("{error:#}");
    assert!(error.contains("migration 999999"), "{error}");
    assert!(error.contains("restore the database backup"), "{error}");
    assert_eq!(recorded(&pool).await, before);
    pool.close().await;
    let _ = std::fs::remove_file(path);
}
