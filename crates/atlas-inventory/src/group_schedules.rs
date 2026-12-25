// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Schedules of Kubernetes `VolumeGroupSnapshot`s, run by the same worker as the volume schedules
//! ([`crate::schedules`]).

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use atlas_api_types::GroupSnapshotSchedule;
use sqlx::{AnyPool, Row};

use crate::now_rfc3339;

// `tail` is only ever a string literal from this module; values go through `$N` binds.
fn select(tail: &str) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(format!(
        "SELECT id, tenant_id, namespace, name, class, match_labels, interval_secs, keep, enabled,
                last_run_at, next_run_at, created_at, last_success_at
         FROM group_snapshot_schedules {tail}"
    ))
}

fn row_to_schedule(r: sqlx::any::AnyRow) -> Result<GroupSnapshotSchedule> {
    Ok(GroupSnapshotSchedule {
        id: r.get("id"),
        tenant_id: r.get("tenant_id"),
        namespace: r.get("namespace"),
        name: r.get("name"),
        class: r.get("class"),
        match_labels: serde_json::from_str(r.get::<String, _>("match_labels").as_str())
            .context("stored match_labels")?,
        interval_secs: r.get("interval_secs"),
        keep: r.get("keep"),
        enabled: r.get::<i64, _>("enabled") != 0,
        last_run_at: r.get("last_run_at"),
        next_run_at: r.get("next_run_at"),
        created_at: r.get("created_at"),
        last_success_at: r.get("last_success_at"),
    })
}

pub struct NewSchedule<'a> {
    pub id: &'a str,
    pub tenant_id: &'a str,
    pub namespace: &'a str,
    pub name: &'a str,
    pub class: &'a str,
    pub match_labels: &'a BTreeMap<String, String>,
    pub interval_secs: i64,
    pub keep: i64,
}

/// The first run is one interval from now, as for volume schedules.
pub async fn insert(pool: &AnyPool, new: &NewSchedule<'_>) -> Result<GroupSnapshotSchedule> {
    let next = now_rfc3339(chrono::Utc::now() + chrono::Duration::seconds(new.interval_secs));
    sqlx::query(
        "INSERT INTO group_snapshot_schedules
            (id, tenant_id, namespace, name, class, match_labels, interval_secs, keep, next_run_at)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
    )
    .bind(new.id)
    .bind(new.tenant_id)
    .bind(new.namespace)
    .bind(new.name)
    .bind(new.class)
    .bind(serde_json::to_string(new.match_labels)?)
    .bind(new.interval_secs)
    .bind(new.keep)
    .bind(&next)
    .execute(pool)
    .await?;
    get(pool, new.id).await?.context("schedule just inserted")
}

pub async fn get(pool: &AnyPool, id: &str) -> Result<Option<GroupSnapshotSchedule>> {
    let row = sqlx::query(select("WHERE id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    row.map(row_to_schedule).transpose()
}

pub async fn list(pool: &AnyPool) -> Result<Vec<GroupSnapshotSchedule>> {
    let rows = sqlx::query(select("ORDER BY created_at DESC"))
        .fetch_all(pool)
        .await?;
    rows.into_iter().map(row_to_schedule).collect()
}

pub async fn delete(pool: &AnyPool, id: &str) -> Result<bool> {
    let res = sqlx::query("DELETE FROM group_snapshot_schedules WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

/// Record a run and advance `next_run_at` by the interval.
pub async fn mark_ran(pool: &AnyPool, schedule: &GroupSnapshotSchedule) -> Result<()> {
    let now = chrono::Utc::now();
    let next = now_rfc3339(now + chrono::Duration::seconds(schedule.interval_secs));
    sqlx::query(
        "UPDATE group_snapshot_schedules SET last_run_at = $1, next_run_at = $2 WHERE id = $3",
    )
    .bind(now_rfc3339(now))
    .bind(next)
    .bind(&schedule.id)
    .execute(pool)
    .await?;
    Ok(())
}

/// Note that a ready snapshot requested at `at` exists. An older one never moves it back.
pub async fn mark_succeeded(pool: &AnyPool, id: &str, at: &str) -> Result<()> {
    sqlx::query(
        "UPDATE group_snapshot_schedules SET last_success_at = $1
         WHERE id = $2 AND (last_success_at IS NULL OR last_success_at < $3)",
    )
    .bind(at)
    .bind(id)
    .bind(at)
    .execute(pool)
    .await?;
    Ok(())
}
