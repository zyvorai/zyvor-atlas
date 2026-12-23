// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Catalog of application recovery points. The gateway does the Kubernetes work; this records it.
//! `manifests` and `volumes` are JSON documents owned by the gateway.

use anyhow::Result;
use sqlx::{any::AnyRow, AnyPool, Row};

#[derive(Debug, Clone)]
pub struct RecoveryPoint {
    pub id: String,
    pub tenant_id: String,
    pub name: String,
    pub namespace: String,
    pub status: String,
    pub manifests: String,
    pub volumes: String,
    pub error: Option<String>,
    pub created_by: String,
    pub created_at: String,
}

fn from_row(r: AnyRow) -> RecoveryPoint {
    RecoveryPoint {
        id: r.get("id"),
        tenant_id: r.get("tenant_id"),
        name: r.get("name"),
        namespace: r.get("namespace"),
        status: r.get("status"),
        manifests: r.get("manifests"),
        volumes: r.get("volumes"),
        error: r.get("error"),
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
    }
}

/// Insert a point in status `creating`.
pub async fn insert(pool: &AnyPool, p: &RecoveryPoint) -> Result<()> {
    sqlx::query(
        "INSERT INTO app_recovery_points
            (id, tenant_id, name, namespace, status, manifests, volumes, created_by)
         VALUES ($1, $2, $3, $4, 'creating', $5, $6, $7)",
    )
    .bind(&p.id)
    .bind(&p.tenant_id)
    .bind(&p.name)
    .bind(&p.namespace)
    .bind(&p.manifests)
    .bind(&p.volumes)
    .bind(&p.created_by)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn name_exists(pool: &AnyPool, tenant_id: &str, name: &str) -> Result<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM app_recovery_points WHERE tenant_id=$1 AND name=$2",
    )
    .bind(tenant_id)
    .bind(name)
    .fetch_one(pool)
    .await?;
    Ok(n > 0)
}

pub async fn get(pool: &AnyPool, id: &str) -> Result<Option<RecoveryPoint>> {
    let row = sqlx::query(
        "SELECT id, tenant_id, name, namespace, status, manifests, volumes, error, created_by,
                created_at
         FROM app_recovery_points WHERE id=$1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(from_row))
}

/// Newest first; `tenant_id` of `None` lists every tenant's points.
pub async fn list(pool: &AnyPool, tenant_id: Option<&str>) -> Result<Vec<RecoveryPoint>> {
    let rows = sqlx::query(
        "SELECT id, tenant_id, name, namespace, status, manifests, volumes, error, created_by,
                created_at
         FROM app_recovery_points
         WHERE $1 = 1 OR tenant_id = $2
         ORDER BY created_at DESC",
    )
    .bind(i64::from(tenant_id.is_none()))
    .bind(tenant_id.unwrap_or_default())
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(from_row).collect())
}

/// Record snapshot progress, status and the last error of a point.
pub async fn update(
    pool: &AnyPool,
    id: &str,
    status: &str,
    volumes: &str,
    error: Option<&str>,
) -> Result<()> {
    sqlx::query("UPDATE app_recovery_points SET status=$1, volumes=$2, error=$3 WHERE id=$4")
        .bind(status)
        .bind(volumes)
        .bind(error)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}
