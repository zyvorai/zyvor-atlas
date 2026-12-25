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

/// Remove a point from the catalog.
pub async fn delete(pool: &AnyPool, id: &str) -> Result<()> {
    sqlx::query("DELETE FROM app_recovery_points WHERE id=$1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// The post hooks a capture still owes its namespace. `owner` holds it until `lease_until`.
#[derive(Debug, Clone)]
pub struct HookRun {
    pub namespace: String,
    pub recovery_point_id: String,
    pub tenant_id: String,
    pub actor_id: String,
    /// JSON owned by the gateway.
    pub targets: String,
    pub owner: String,
    pub lease_until: i64,
    pub attempts: i64,
}

fn run_from_row(r: AnyRow) -> HookRun {
    HookRun {
        namespace: r.get("namespace"),
        recovery_point_id: r.get("recovery_point_id"),
        tenant_id: r.get("tenant_id"),
        actor_id: r.get("actor_id"),
        targets: r.get("targets"),
        owner: r.get("owner"),
        lease_until: r.get("lease_until"),
        attempts: r.get("attempts"),
    }
}

/// Take the namespace. `false` when another run holds it.
pub async fn claim_hook_run(pool: &AnyPool, run: &HookRun) -> Result<bool> {
    let done = sqlx::query(
        "INSERT INTO app_recovery_hook_runs
            (namespace, recovery_point_id, tenant_id, actor_id, targets, owner, lease_until,
             attempts)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (namespace) DO NOTHING",
    )
    .bind(&run.namespace)
    .bind(&run.recovery_point_id)
    .bind(&run.tenant_id)
    .bind(&run.actor_id)
    .bind(&run.targets)
    .bind(&run.owner)
    .bind(run.lease_until)
    .bind(run.attempts)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Extend the lease. `false` when `owner` no longer holds the run.
pub async fn renew_hook_run(
    pool: &AnyPool,
    namespace: &str,
    owner: &str,
    lease_until: i64,
) -> Result<bool> {
    let done = sqlx::query(
        "UPDATE app_recovery_hook_runs SET lease_until=$1 WHERE namespace=$2 AND owner=$3",
    )
    .bind(lease_until)
    .bind(namespace)
    .bind(owner)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Record what is still to be thawed. `false` when `owner` no longer holds the run.
pub async fn set_hook_targets(
    pool: &AnyPool,
    namespace: &str,
    owner: &str,
    targets: &str,
) -> Result<bool> {
    let done =
        sqlx::query("UPDATE app_recovery_hook_runs SET targets=$1 WHERE namespace=$2 AND owner=$3")
            .bind(targets)
            .bind(namespace)
            .bind(owner)
            .execute(pool)
            .await?;
    Ok(done.rows_affected() == 1)
}

/// Runs whose holder stopped renewing before `now`.
pub async fn expired_hook_runs(pool: &AnyPool, now: i64) -> Result<Vec<HookRun>> {
    let rows = sqlx::query(
        "SELECT namespace, recovery_point_id, tenant_id, actor_id, targets, owner, lease_until,
                attempts
         FROM app_recovery_hook_runs WHERE lease_until < $1",
    )
    .bind(now)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(run_from_row).collect())
}

/// Take over an expired run, counting the attempt. `false` when somebody else got there first.
pub async fn take_over_hook_run(
    pool: &AnyPool,
    run: &HookRun,
    owner: &str,
    now: i64,
    lease_until: i64,
) -> Result<bool> {
    let done = sqlx::query(
        "UPDATE app_recovery_hook_runs SET owner=$1, lease_until=$2, attempts=attempts+1
         WHERE namespace=$3 AND owner=$4 AND lease_until < $5",
    )
    .bind(owner)
    .bind(lease_until)
    .bind(&run.namespace)
    .bind(&run.owner)
    .bind(now)
    .execute(pool)
    .await?;
    Ok(done.rows_affected() == 1)
}

/// Whether a capture of this point is running its hooks now.
pub async fn hook_run_active(pool: &AnyPool, recovery_point_id: &str, now: i64) -> Result<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM app_recovery_hook_runs
         WHERE recovery_point_id=$1 AND lease_until >= $2",
    )
    .bind(recovery_point_id)
    .bind(now)
    .fetch_one(pool)
    .await?;
    Ok(n > 0)
}

/// Drop the run, if `owner` still holds it.
pub async fn release_hook_run(pool: &AnyPool, namespace: &str, owner: &str) -> Result<()> {
    sqlx::query("DELETE FROM app_recovery_hook_runs WHERE namespace=$1 AND owner=$2")
        .bind(namespace)
        .bind(owner)
        .execute(pool)
        .await?;
    Ok(())
}

/// Drop the run once no post hook is left to run.
pub async fn finish_hook_run(pool: &AnyPool, namespace: &str, owner: &str) -> Result<()> {
    sqlx::query(
        "DELETE FROM app_recovery_hook_runs WHERE namespace=$1 AND owner=$2 AND targets='[]'",
    )
    .bind(namespace)
    .bind(owner)
    .execute(pool)
    .await?;
    Ok(())
}
