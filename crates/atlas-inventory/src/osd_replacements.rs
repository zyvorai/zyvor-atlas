// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! State of guided OSD replacements. The gateway decides when a stage may advance; this records it.
//! `devices`, `device_ids` and `baseline` are JSON arrays owned by the gateway.

use anyhow::Result;
use sqlx::{any::AnyRow, AnyPool, Row};

#[derive(Debug, Clone)]
pub struct Replacement {
    pub id: String,
    pub osd_id: i64,
    pub host: String,
    pub devices: String,
    pub device_ids: String,
    pub baseline: String,
    pub stage: String,
    pub active: bool,
    pub created_by: String,
    pub created_at: String,
    pub updated_at: String,
}

fn from_row(r: AnyRow) -> Replacement {
    Replacement {
        id: r.get("id"),
        osd_id: r.get("osd_id"),
        host: r.get("host"),
        devices: r.get("devices"),
        device_ids: r.get("device_ids"),
        baseline: r.get("baseline"),
        stage: r.get("stage"),
        active: r.get::<Option<i64>, _>("active_slot").is_some(),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

/// Insert a running replacement. `false` when another one is already running.
pub async fn insert(pool: &AnyPool, p: &Replacement) -> Result<bool> {
    let done = sqlx::query(
        "INSERT INTO osd_replacements
            (id, osd_id, host, devices, device_ids, baseline, stage, active_slot, created_by)
         VALUES ($1, $2, $3, $4, $5, $6, $7, 1, $8)
         ON CONFLICT (active_slot) DO NOTHING",
    )
    .bind(&p.id)
    .bind(p.osd_id)
    .bind(&p.host)
    .bind(&p.devices)
    .bind(&p.device_ids)
    .bind(&p.baseline)
    .bind(&p.stage)
    .bind(&p.created_by)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

pub async fn get(pool: &AnyPool, id: &str) -> Result<Option<Replacement>> {
    let row = sqlx::query(
        "SELECT id, osd_id, host, devices, device_ids, baseline, stage, active_slot, created_by,
                created_at, updated_at
         FROM osd_replacements WHERE id=$1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(from_row))
}

/// Newest first, at most 100.
pub async fn list(pool: &AnyPool) -> Result<Vec<Replacement>> {
    let rows = sqlx::query(
        "SELECT id, osd_id, host, devices, device_ids, baseline, stage, active_slot, created_by,
                created_at, updated_at
         FROM osd_replacements ORDER BY created_at DESC LIMIT 100",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(from_row).collect())
}

/// Move a running replacement from stage `from` to `to`; `finished` frees the single slot.
/// `false` when it is no longer at `from`.
pub async fn set_stage(
    pool: &AnyPool,
    id: &str,
    from: &str,
    to: &str,
    finished: bool,
) -> Result<bool> {
    let done = sqlx::query(
        "UPDATE osd_replacements
         SET stage=$1, updated_at=$2,
             active_slot=CASE WHEN $3 = 1 THEN NULL ELSE active_slot END
         WHERE id=$4 AND stage=$5 AND active_slot IS NOT NULL",
    )
    .bind(to)
    .bind(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
    .bind(i64::from(finished))
    .bind(id)
    .bind(from)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}
