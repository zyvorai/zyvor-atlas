// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Per-tenant storage quotas + live usage (PDF §14 multi-tenancy). Usage is computed from the live
//! `storage_volumes` rows for the tenant, so it always reflects what is currently provisioned.

use anyhow::Result;
use atlas_api_types::{TenantPolicy, TenantQuota};
use sqlx::{AnyPool, Row};

use crate::now_rfc3339;

/// Overview of every tenant that owns volumes or has a quota: usage + limits, one row each.
pub async fn list_overview(pool: &AnyPool) -> Result<Vec<TenantQuota>> {
    let ids: Vec<String> = sqlx::query_scalar(
        "SELECT tenant_id FROM storage_volumes
         UNION SELECT tenant_id FROM storage_tenant_quotas
         ORDER BY tenant_id",
    )
    .fetch_all(pool)
    .await?;
    let mut out = Vec::with_capacity(ids.len());
    for id in ids {
        out.push(get_quota(pool, &id).await?);
    }
    Ok(out)
}

/// Current usage for a tenant: total provisioned volume bytes and volume count. The sum is
/// computed here and saturates: SQLite's `SUM` fails with "integer overflow" instead.
pub async fn usage(pool: &AnyPool, tenant_id: &str) -> Result<(i64, i64)> {
    let sizes: Vec<i64> =
        sqlx::query_scalar("SELECT size_bytes FROM storage_volumes WHERE tenant_id = $1")
            .bind(tenant_id)
            .fetch_all(pool)
            .await?;
    let used = sizes.iter().fold(0i64, |a, b| a.saturating_add(*b));
    Ok((used, sizes.len() as i64))
}

/// Fetch a tenant's quota (with current usage). Returns unlimited (0/0) limits if none is set.
pub async fn get_quota(pool: &AnyPool, tenant_id: &str) -> Result<TenantQuota> {
    let row = sqlx::query(
        "SELECT max_bytes, max_volumes FROM storage_tenant_quotas WHERE tenant_id = $1",
    )
    .bind(tenant_id)
    .fetch_optional(pool)
    .await?;
    let (max_bytes, max_volumes) = match row {
        Some(r) => (r.get::<i64, _>("max_bytes"), r.get::<i64, _>("max_volumes")),
        None => (0, 0),
    };
    let (used_bytes, volume_count) = usage(pool, tenant_id).await?;
    Ok(TenantQuota {
        tenant_id: tenant_id.to_string(),
        max_bytes,
        max_volumes,
        used_bytes,
        volume_count,
    })
}

/// Set (upsert) a tenant's quota. `0` for a limit means unlimited.
pub async fn set_quota(
    pool: &AnyPool,
    tenant_id: &str,
    max_bytes: i64,
    max_volumes: i64,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO storage_tenant_quotas (tenant_id, max_bytes, max_volumes)
         VALUES ($1, $2, $3)
         ON CONFLICT(tenant_id) DO UPDATE SET
            max_bytes = excluded.max_bytes,
            max_volumes = excluded.max_volumes,
            updated_at = $4",
    )
    .bind(tenant_id)
    .bind(max_bytes)
    .bind(max_volumes)
    .bind(now_rfc3339(chrono::Utc::now()))
    .execute(pool)
    .await?;
    Ok(())
}

fn row_to_policy(r: sqlx::any::AnyRow) -> TenantPolicy {
    TenantPolicy {
        tenant_id: r.get("tenant_id"),
        intent: r.get("intent"),
        storage_class: r.get("storage_class"),
        access_mode: r.get("access_mode"),
        volume_mode: r.get("volume_mode"),
    }
}

/// Fetch a tenant's override for one intent, if any.
pub async fn get_policy(
    pool: &AnyPool,
    tenant_id: &str,
    intent: &str,
) -> Result<Option<TenantPolicy>> {
    let row = sqlx::query(
        "SELECT tenant_id, intent, storage_class, access_mode, volume_mode
         FROM tenant_policies WHERE tenant_id = $1 AND intent = $2",
    )
    .bind(tenant_id)
    .bind(intent)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(row_to_policy))
}

/// List all of a tenant's policy overrides.
pub async fn list_policies(pool: &AnyPool, tenant_id: &str) -> Result<Vec<TenantPolicy>> {
    let rows = sqlx::query(
        "SELECT tenant_id, intent, storage_class, access_mode, volume_mode
         FROM tenant_policies WHERE tenant_id = $1 ORDER BY intent",
    )
    .bind(tenant_id)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(row_to_policy).collect())
}

/// Upsert a tenant's override for an intent.
pub async fn set_policy(
    pool: &AnyPool,
    tenant_id: &str,
    intent: &str,
    storage_class: &str,
    access_mode: &str,
    volume_mode: &str,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO tenant_policies (tenant_id, intent, storage_class, access_mode, volume_mode)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT(tenant_id, intent) DO UPDATE SET
            storage_class = excluded.storage_class,
            access_mode = excluded.access_mode,
            volume_mode = excluded.volume_mode,
            updated_at = $6",
    )
    .bind(tenant_id)
    .bind(intent)
    .bind(storage_class)
    .bind(access_mode)
    .bind(volume_mode)
    .bind(now_rfc3339(chrono::Utc::now()))
    .execute(pool)
    .await?;
    Ok(())
}

/// Delete a tenant's override for an intent. Returns whether a row was removed.
pub async fn delete_policy(pool: &AnyPool, tenant_id: &str, intent: &str) -> Result<bool> {
    let res = sqlx::query("DELETE FROM tenant_policies WHERE tenant_id = $1 AND intent = $2")
        .bind(tenant_id)
        .bind(intent)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

/// Result of a quota admission check.
pub enum QuotaCheck {
    Ok,
    /// The additional bytes would exceed the tenant's byte quota (limit, would_be_used).
    Bytes {
        limit: i64,
        would_be: i64,
    },
    /// One more volume would exceed the tenant's volume-count quota (limit, current_count).
    Count {
        limit: i64,
        current: i64,
    },
}

/// How long a claim that has no job row is honoured: the gap between admission and enqueue, and
/// the length of a synchronous operation whose request was abandoned before releasing it.
const ORPHAN_CLAIM_SECS: i64 = 600;

/// Capacity a request is about to provision.
#[derive(Debug, Clone, Copy)]
pub struct Claim<'a> {
    /// The job id that will do the work (the claim lapses when that job reaches a terminal state),
    /// or a request id for synchronous work, which must [`release_claim`] it when done.
    pub id: &'a str,
    /// The volume being created or grown.
    pub volume_id: &'a str,
    /// The size the volume will have once the work is done.
    pub target_bytes: i64,
}

/// Check a create or a grow against the tenant's quota and, if it fits, record it as in flight so
/// that concurrent requests are checked against it too. A tenant without limits is always
/// admitted and records nothing.
///
/// Admissions of one tenant are serialised on its quota row, which works across gateway replicas.
/// Work that records its volume or releases its claim does not take that lock, so usage is read in
/// a single statement.
pub async fn admit(pool: &AnyPool, tenant_id: &str, claim: Claim<'_>) -> Result<QuotaCheck> {
    let mut tx = pool.begin().await?;
    // Write first: takes SQLite's write lock (and the row lock on Postgres) before any read.
    let locked = sqlx::query(
        "UPDATE storage_tenant_quotas SET updated_at = updated_at WHERE tenant_id = $1",
    )
    .bind(tenant_id)
    .execute(&mut *tx)
    .await?;
    if locked.rows_affected() == 0 {
        return Ok(QuotaCheck::Ok);
    }
    let row = sqlx::query(
        "SELECT max_bytes, max_volumes FROM storage_tenant_quotas WHERE tenant_id = $1",
    )
    .bind(tenant_id)
    .fetch_one(&mut *tx)
    .await?;
    let (max_bytes, max_volumes): (i64, i64) = (row.get("max_bytes"), row.get("max_volumes"));
    if max_bytes <= 0 && max_volumes <= 0 {
        return Ok(QuotaCheck::Ok);
    }

    // Drop claims whose work is over.
    let cutoff = now_rfc3339(chrono::Utc::now() - chrono::Duration::seconds(ORPHAN_CLAIM_SECS));
    sqlx::query(
        "DELETE FROM storage_quota_claims WHERE tenant_id = $1 AND (
             id IN (SELECT id FROM storage_jobs WHERE state IN ('succeeded', 'failed', 'cancelled'))
             OR (created_at < $2 AND id NOT IN (SELECT id FROM storage_jobs)))",
    )
    .bind(tenant_id)
    .bind(cutoff)
    .execute(&mut *tx)
    .await?;

    // Volumes and claims must be read by one statement. Finishing work records the volume and then
    // releases its claim without waiting for admissions, and on Postgres (READ COMMITTED) each
    // statement sees the commits made before it started: with two statements, work that finishes
    // between them is in neither, and its volume is not counted at all.
    // A volume counts at the larger of its recorded size and any claim on it.
    let mut sizes = std::collections::HashMap::<String, i64>::new();
    for r in sqlx::query(
        "SELECT id AS volume_id, size_bytes AS bytes FROM storage_volumes WHERE tenant_id = $1
         UNION ALL
         SELECT volume_id, target_bytes AS bytes FROM storage_quota_claims WHERE tenant_id = $2",
    )
    .bind(tenant_id)
    .bind(tenant_id)
    .fetch_all(&mut *tx)
    .await?
    {
        let size = sizes.entry(r.get("volume_id")).or_insert(0);
        *size = (*size).max(r.get("bytes"));
    }
    let count = sizes.len() as i64;
    let used = sizes.values().fold(0i64, |a, b| a.saturating_add(*b));
    let current = sizes.get(claim.volume_id).copied();
    let would_be = used.saturating_add(
        claim
            .target_bytes
            .saturating_sub(current.unwrap_or(0))
            .max(0),
    );
    if max_bytes > 0 && would_be > max_bytes {
        return Ok(QuotaCheck::Bytes {
            limit: max_bytes,
            would_be,
        });
    }
    if current.is_none() && max_volumes > 0 && count >= max_volumes {
        return Ok(QuotaCheck::Count {
            limit: max_volumes,
            current: count,
        });
    }
    sqlx::query(
        "INSERT INTO storage_quota_claims (id, tenant_id, volume_id, target_bytes, created_at)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(claim.id)
    .bind(tenant_id)
    .bind(claim.volume_id)
    .bind(claim.target_bytes)
    .bind(now_rfc3339(chrono::Utc::now()))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(QuotaCheck::Ok)
}

/// Name the volume a claim stands for, once synchronous work knows its id: from then on the
/// volume's own row and the claim count as one.
pub async fn claim_volume(pool: &AnyPool, claim_id: &str, volume_id: &str) -> Result<()> {
    sqlx::query("UPDATE storage_quota_claims SET volume_id = $1 WHERE id = $2")
        .bind(volume_id)
        .bind(claim_id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Give back a claim: the work was never enqueued, or a synchronous operation finished.
pub async fn release_claim(pool: &AnyPool, id: &str) -> Result<()> {
    sqlx::query("DELETE FROM storage_quota_claims WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}
