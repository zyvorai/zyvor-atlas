// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Workspace submissions (migration 0046): the sealed snapshot a workspace was submitted with and the
//! decision on it. Every state change that touches a submission and its workspace is one transaction
//! whose updates are compare-and-set, so of two racing callers exactly one proceeds.

use anyhow::Result;
use sqlx::{any::AnyRow, AnyPool, Row};

use crate::workspaces;

/// Being sealed: the row exists but the snapshot may not. Internal; never listed or served.
pub const SUBMITTING: &str = "submitting";
pub const SUBMITTED: &str = "submitted";
pub const APPROVED: &str = "approved";
pub const REJECTED: &str = "rejected";
pub const PUBLISHED: &str = "published";

#[derive(Debug, Clone)]
pub struct Submission {
    pub id: String,
    pub workspace_id: String,
    pub workspace_name: String,
    pub workspace_owner: String,
    pub tenant_id: String,
    pub base_snapshot_id: String,
    pub sealed_snapshot_id: String,
    pub summary: String,
    pub state: String,
    pub submitted_by: String,
    pub decided_by: Option<String>,
    pub decision_reason: Option<String>,
    pub published_volume_id: Option<String>,
    pub created_at_unix: i64,
    pub decided_at_unix: Option<i64>,
}

const COLS: &str =
    "id, workspace_id, workspace_name, workspace_owner, tenant_id, base_snapshot_id, \
                    sealed_snapshot_id, summary, state, submitted_by, decided_by, decision_reason, \
                    published_volume_id, created_at_unix, decided_at_unix";

fn row(r: AnyRow) -> Submission {
    Submission {
        id: r.get("id"),
        workspace_id: r.get("workspace_id"),
        workspace_name: r.get("workspace_name"),
        workspace_owner: r.get("workspace_owner"),
        tenant_id: r.get("tenant_id"),
        base_snapshot_id: r.get("base_snapshot_id"),
        sealed_snapshot_id: r.get("sealed_snapshot_id"),
        summary: r.get("summary"),
        state: r.get("state"),
        submitted_by: r.get("submitted_by"),
        decided_by: r.get("decided_by"),
        decision_reason: r.get("decision_reason"),
        published_volume_id: r.get("published_volume_id"),
        created_at_unix: r.get("created_at_unix"),
        decided_at_unix: r.get("decided_at_unix"),
    }
}

/// Insert a new submission in [`SUBMITTING`].
pub async fn insert(pool: &AnyPool, s: &Submission) -> Result<()> {
    sqlx::query(
        "INSERT INTO workspace_submissions (id, workspace_id, workspace_name, workspace_owner,
             tenant_id, base_snapshot_id, sealed_snapshot_id, summary, state, submitted_by,
             created_at_unix)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)",
    )
    .bind(&s.id)
    .bind(&s.workspace_id)
    .bind(&s.workspace_name)
    .bind(&s.workspace_owner)
    .bind(&s.tenant_id)
    .bind(&s.base_snapshot_id)
    .bind(&s.sealed_snapshot_id)
    .bind(&s.summary)
    .bind(SUBMITTING)
    .bind(&s.submitted_by)
    .bind(s.created_at_unix)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn get(pool: &AnyPool, id: &str) -> Result<Option<Submission>> {
    // `COLS` is a const column list; the id goes through a bind.
    let q = sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM workspace_submissions WHERE id = $1"
    ));
    Ok(sqlx::query(q).bind(id).fetch_optional(pool).await?.map(row))
}

/// Every submission of a workspace, [`SUBMITTING`] ones included.
pub async fn for_workspace(pool: &AnyPool, workspace_id: &str) -> Result<Vec<Submission>> {
    // Const column list; the id goes through a bind.
    let q = sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM workspace_submissions WHERE workspace_id = $1
         ORDER BY created_at_unix DESC, id"
    ));
    let rows = sqlx::query(q).bind(workspace_id).fetch_all(pool).await?;
    Ok(rows.into_iter().map(row).collect())
}

/// Submissions newest first, without [`SUBMITTING`] ones; `tenant`, `state` and `workspace_id` narrow
/// the list (`None` = all).
pub async fn list(
    pool: &AnyPool,
    tenant: Option<&str>,
    state: Option<&str>,
    workspace_id: Option<&str>,
) -> Result<Vec<Submission>> {
    // Const column list; every value is a bind.
    let q = sqlx::AssertSqlSafe(format!(
        "SELECT {COLS} FROM workspace_submissions
         WHERE state <> $1
           AND ($2 IS NULL OR tenant_id = $3)
           AND ($4 IS NULL OR state = $5)
           AND ($6 IS NULL OR workspace_id = $7)
         ORDER BY created_at_unix DESC, id"
    ));
    let rows = sqlx::query(q)
        .bind(SUBMITTING)
        .bind(tenant)
        .bind(tenant)
        .bind(state)
        .bind(state)
        .bind(workspace_id)
        .bind(workspace_id)
        .fetch_all(pool)
        .await?;
    Ok(rows.into_iter().map(row).collect())
}

/// True while `snapshot_id` is the sealed snapshot of a submission that is still to be decided or
/// published.
pub async fn seals_pending(pool: &AnyPool, snapshot_id: &str) -> Result<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM workspace_submissions
         WHERE sealed_snapshot_id = $1 AND state IN ($2, $3, $4)",
    )
    .bind(snapshot_id)
    .bind(SUBMITTING)
    .bind(SUBMITTED)
    .bind(APPROVED)
    .fetch_one(pool)
    .await?;
    Ok(n > 0)
}

pub async fn set_sealed(pool: &AnyPool, id: &str, snapshot_id: &str) -> Result<()> {
    sqlx::query("UPDATE workspace_submissions SET sealed_snapshot_id = $1 WHERE id = $2")
        .bind(snapshot_id)
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Remove a submission that never finished sealing.
pub async fn delete_if_submitting(pool: &AnyPool, id: &str) -> Result<()> {
    sqlx::query("DELETE FROM workspace_submissions WHERE id = $1 AND state = $2")
        .bind(id)
        .bind(SUBMITTING)
        .execute(pool)
        .await?;
    Ok(())
}

/// Submission `submitting` to `submitted` and its workspace `submitting` to `submitted` with the
/// review deadline. False (nothing changed) when either has moved on.
pub async fn finish_submit(
    pool: &AnyPool,
    id: &str,
    workspace_id: &str,
    review_deadline_unix: i64,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let ws = sqlx::query(
        "UPDATE agent_workspaces SET state = $1, review_deadline_unix = $2
         WHERE id = $3 AND state = $4",
    )
    .bind(workspaces::SUBMITTED)
    .bind(review_deadline_unix)
    .bind(workspace_id)
    .bind(workspaces::SUBMITTING)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    let sub =
        sqlx::query("UPDATE workspace_submissions SET state = $1 WHERE id = $2 AND state = $3")
            .bind(SUBMITTED)
            .bind(id)
            .bind(SUBMITTING)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    if ws != 1 || sub != 1 {
        tx.rollback().await?;
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}

/// Approve or reject: the submission moves from `submitted` to `to` and its workspace from `submitted`
/// to `workspace_to`. False (nothing changed) when either has moved on.
#[allow(clippy::too_many_arguments)]
pub async fn decide(
    pool: &AnyPool,
    id: &str,
    workspace_id: &str,
    to: &str,
    workspace_to: &str,
    decided_by: &str,
    reason: Option<&str>,
    now_unix: i64,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let ws = sqlx::query("UPDATE agent_workspaces SET state = $1 WHERE id = $2 AND state = $3")
        .bind(workspace_to)
        .bind(workspace_id)
        .bind(workspaces::SUBMITTED)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let sub = sqlx::query(
        "UPDATE workspace_submissions SET state = $1, decided_by = $2, decision_reason = $3,
             decided_at_unix = $4 WHERE id = $5 AND state = $6",
    )
    .bind(to)
    .bind(decided_by)
    .bind(reason)
    .bind(now_unix)
    .bind(id)
    .bind(SUBMITTED)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if ws != 1 || sub != 1 {
        tx.rollback().await?;
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}

/// Record the published volume: submission `approved` to `published`, workspace `publishing` to
/// `published`. False (nothing changed) when either has moved on.
pub async fn finish_publish(
    pool: &AnyPool,
    id: &str,
    workspace_id: &str,
    volume_id: &str,
) -> Result<bool> {
    let mut tx = pool.begin().await?;
    let ws = sqlx::query("UPDATE agent_workspaces SET state = $1 WHERE id = $2 AND state = $3")
        .bind(workspaces::PUBLISHED)
        .bind(workspace_id)
        .bind(workspaces::PUBLISHING)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    let sub = sqlx::query(
        "UPDATE workspace_submissions SET state = $1, published_volume_id = $2
         WHERE id = $3 AND state = $4",
    )
    .bind(PUBLISHED)
    .bind(volume_id)
    .bind(id)
    .bind(APPROVED)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if ws != 1 || sub != 1 {
        tx.rollback().await?;
        return Ok(false);
    }
    tx.commit().await?;
    Ok(true)
}

/// The workspace is going away: drop half-made submissions and close every undecided or unpublished one
/// as rejected, saying why.
pub async fn close_pending(
    pool: &AnyPool,
    workspace_id: &str,
    decided_by: &str,
    reason: &str,
    now_unix: i64,
) -> Result<()> {
    sqlx::query("DELETE FROM workspace_submissions WHERE workspace_id = $1 AND state = $2")
        .bind(workspace_id)
        .bind(SUBMITTING)
        .execute(pool)
        .await?;
    sqlx::query(
        "UPDATE workspace_submissions SET state = $1, decided_by = $2, decision_reason = $3,
             decided_at_unix = $4 WHERE workspace_id = $5 AND state IN ($6, $7)",
    )
    .bind(REJECTED)
    .bind(decided_by)
    .bind(reason)
    .bind(now_unix)
    .bind(workspace_id)
    .bind(SUBMITTED)
    .bind(APPROVED)
    .execute(pool)
    .await?;
    Ok(())
}
