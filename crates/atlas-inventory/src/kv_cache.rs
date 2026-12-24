// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Registered KV-cache locations: a key prefix in a bucket, and how much of it to keep.

use anyhow::Result;
use serde::Serialize;
use sqlx::{any::AnyRow, AnyPool, Row};

#[derive(Debug, Clone, Serialize)]
pub struct KvCacheLocation {
    pub id: String,
    pub tenant_id: String,
    pub name: String,
    pub bucket_id: String,
    pub prefix: String,
    /// Size target enforced by cleanup; 0 = none.
    pub max_bytes: i64,
    /// Objects last written longer ago than this are evicted by cleanup; 0 = none.
    pub max_age_secs: i64,
    /// Whether Atlas runs cleanup on a schedule. Off unless someone turns it on.
    pub auto_cleanup: bool,
    /// Least time between two scheduled runs.
    pub cleanup_interval_secs: i64,
    /// When the schedule was switched on or last claimed a run; empty = never.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub schedule_anchor_at: String,
    /// Engine Prometheus endpoint, for the hit-rate view; empty = not configured.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub metrics_url: String,
    pub created_by: String,
    pub created_at: String,
}

fn from_row(r: AnyRow) -> KvCacheLocation {
    KvCacheLocation {
        id: r.get("id"),
        tenant_id: r.get("tenant_id"),
        name: r.get("name"),
        bucket_id: r.get("bucket_id"),
        prefix: r.get("prefix"),
        max_bytes: r.get("max_bytes"),
        max_age_secs: r.get("max_age_secs"),
        auto_cleanup: r.get::<i64, _>("auto_cleanup") != 0,
        cleanup_interval_secs: r.get("cleanup_interval_secs"),
        schedule_anchor_at: r.get("schedule_anchor_at"),
        metrics_url: r.get("metrics_url"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
    }
}

/// Insert a location. `false` when the name or the (bucket, prefix) pair is already taken.
pub async fn insert(pool: &AnyPool, l: &KvCacheLocation) -> Result<bool> {
    let done = sqlx::query(
        "INSERT INTO kv_cache_locations
            (id, tenant_id, name, bucket_id, prefix, max_bytes, max_age_secs, metrics_url, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(&l.id)
    .bind(&l.tenant_id)
    .bind(&l.name)
    .bind(&l.bucket_id)
    .bind(&l.prefix)
    .bind(l.max_bytes)
    .bind(l.max_age_secs)
    .bind(&l.metrics_url)
    .bind(&l.created_by)
    .execute(pool)
    .await;
    match done {
        Ok(_) => Ok(true),
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub async fn get(pool: &AnyPool, id: &str) -> Result<Option<KvCacheLocation>> {
    let row = sqlx::query(
        "SELECT id, tenant_id, name, bucket_id, prefix, max_bytes, max_age_secs, metrics_url,
                created_by, created_at,
                auto_cleanup, cleanup_interval_secs, schedule_anchor_at
         FROM kv_cache_locations WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(from_row))
}

pub async fn list(pool: &AnyPool) -> Result<Vec<KvCacheLocation>> {
    let rows = sqlx::query(
        "SELECT id, tenant_id, name, bucket_id, prefix, max_bytes, max_age_secs, metrics_url,
                created_by, created_at,
                auto_cleanup, cleanup_interval_secs, schedule_anchor_at
         FROM kv_cache_locations ORDER BY created_at DESC, id",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(from_row).collect())
}

pub async fn set_policy(
    pool: &AnyPool,
    id: &str,
    max_bytes: i64,
    max_age_secs: i64,
    metrics_url: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE kv_cache_locations SET max_bytes=$1, max_age_secs=$2, metrics_url=$3 WHERE id=$4",
    )
    .bind(max_bytes)
    .bind(max_age_secs)
    .bind(metrics_url)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Switch scheduled cleanup on or off and set its interval. `anchor` restarts the schedule's clock.
pub async fn set_schedule(
    pool: &AnyPool,
    id: &str,
    auto_cleanup: bool,
    cleanup_interval_secs: i64,
    anchor: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE kv_cache_locations
         SET auto_cleanup=$1, cleanup_interval_secs=$2, schedule_anchor_at=$3 WHERE id=$4",
    )
    .bind(i64::from(auto_cleanup))
    .bind(cleanup_interval_secs)
    .bind(anchor)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Take the next scheduled run: moves the clock from `seen` to `now` if the location is still opted
/// in and nobody else moved it. `false` = do not run.
pub async fn claim_cleanup(pool: &AnyPool, id: &str, seen: &str, now: &str) -> Result<bool> {
    let done = sqlx::query(
        "UPDATE kv_cache_locations SET schedule_anchor_at=$1
         WHERE id=$2 AND auto_cleanup=1 AND schedule_anchor_at=$3",
    )
    .bind(now)
    .bind(id)
    .bind(seen)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Forget a location. The objects under it are not touched.
pub async fn delete(pool: &AnyPool, id: &str) -> Result<()> {
    sqlx::query("DELETE FROM kv_cache_locations WHERE id=$1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}
