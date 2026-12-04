// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Named operator switches kept in the database, so they survive a restart and apply to every
//! replica sharing it.

use anyhow::Result;
use sqlx::AnyPool;

use crate::now_rfc3339;

/// Whether the job workers are paused for maintenance (`"1"` or `"0"`).
pub const JOBS_PAUSED: &str = "jobs.paused";

pub async fn get(pool: &AnyPool, name: &str) -> Result<Option<String>> {
    Ok(
        sqlx::query_scalar("SELECT value FROM control_flags WHERE name = $1")
            .bind(name)
            .fetch_optional(pool)
            .await?,
    )
}

pub async fn set(pool: &AnyPool, name: &str, value: &str, by: &str) -> Result<()> {
    sqlx::query(
        "INSERT INTO control_flags (name, value, updated_by, updated_at) VALUES ($1, $2, $3, $4)
         ON CONFLICT(name) DO UPDATE SET value=excluded.value, updated_by=excluded.updated_by,
             updated_at=excluded.updated_at",
    )
    .bind(name)
    .bind(value)
    .bind(by)
    .bind(now_rfc3339(chrono::Utc::now()))
    .execute(pool)
    .await?;
    Ok(())
}
