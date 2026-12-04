// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Console users for username/password sign-in (admin-managed, role = privilege level).

use anyhow::{bail, Result};
use serde::Serialize;
use sqlx::{AnyPool, Row};

use crate::now_rfc3339;

#[derive(Debug, Clone, Serialize)]
pub struct ConsoleUser {
    pub username: String,
    pub role: String,
    /// Tenant this user is scoped to on read endpoints (ignored for `role = "admin"`, which stays
    /// cross-tenant regardless of this value). Defaults to `"global"`.
    pub tenant_id: String,
    pub disabled: bool,
    pub created_by: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

fn map_row(r: sqlx::any::AnyRow) -> ConsoleUser {
    ConsoleUser {
        username: r.get("username"),
        role: r.get("role"),
        tenant_id: r.get("tenant_id"),
        disabled: r.get::<i64, _>("disabled") != 0,
        created_by: r.get("created_by"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
    }
}

pub async fn list(pool: &AnyPool) -> Result<Vec<ConsoleUser>> {
    // `lower(username)`, not `COLLATE NOCASE` (SQLite-only) — portable on both backends. Both
    // migrations/ and migrations-postgres/ carry a matching `lower(username)` expression index.
    let rows = sqlx::query(
        "SELECT username, role, tenant_id, disabled, created_by, created_at, updated_at \
         FROM console_users ORDER BY lower(username)",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(map_row).collect())
}

pub async fn get(pool: &AnyPool, username: &str) -> Result<Option<ConsoleUser>> {
    let row = sqlx::query(
        "SELECT username, role, tenant_id, disabled, created_by, created_at, updated_at \
         FROM console_users WHERE lower(username) = lower($1)",
    )
    .bind(username)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(map_row))
}

/// What password sign-in needs to know about a console user.
#[derive(Debug, Clone)]
pub struct Credentials {
    pub password_hash: String,
    pub role: String,
    pub tenant_id: String,
    pub disabled: bool,
    /// Replaced whenever the role, password or disabled flag changes; a session token carries the
    /// value it was issued under and stops working once the two differ.
    pub session_stamp: String,
}

async fn credentials(pool: &AnyPool, username: &str) -> Result<Option<Credentials>> {
    let row = sqlx::query(
        "SELECT password_hash, role, tenant_id, disabled, session_stamp FROM console_users \
         WHERE lower(username) = lower($1)",
    )
    .bind(username)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| Credentials {
        password_hash: r.get("password_hash"),
        role: r.get("role"),
        tenant_id: r.get("tenant_id"),
        disabled: r.get::<i64, _>("disabled") != 0,
        session_stamp: r.get("session_stamp"),
    }))
}

/// Credentials for login. Returns None when the user is missing or disabled.
pub async fn credentials_for_login(pool: &AnyPool, username: &str) -> Result<Option<Credentials>> {
    Ok(credentials(pool, username).await?.filter(|c| !c.disabled))
}

/// Whether a session issued to `username` with this role, tenant and stamp still stands: the user
/// exists, is enabled, and none of them has changed since.
pub async fn session_is_current(
    pool: &AnyPool,
    username: &str,
    role: &str,
    tenant_id: &str,
    session_stamp: &str,
) -> Result<bool> {
    Ok(credentials(pool, username).await?.is_some_and(|c| {
        !c.disabled
            && c.role == role
            && c.tenant_id == tenant_id
            && c.session_stamp == session_stamp
    }))
}

/// The stamp of `username`'s admin grant, or `None` unless the user exists, is enabled and is an
/// admin. Tokens the user mints carry it; it is replaced when the user is demoted or disabled (a
/// deleted and recreated user gets a new one), so enabling or promoting again revives nothing.
pub async fn admin_grant(pool: &AnyPool, username: &str) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT issuer_stamp FROM console_users \
         WHERE lower(username) = lower($1) AND role = 'admin' AND disabled = 0",
    )
    .bind(username)
    .fetch_optional(pool)
    .await?)
}

/// Store a stronger hash of the same password. Sessions are left alone, and nothing happens if the
/// password changed since `old_hash` was read.
pub async fn rehash_password(
    pool: &AnyPool,
    username: &str,
    old_hash: &str,
    new_hash: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE console_users SET password_hash = $1 \
         WHERE lower(username) = lower($2) AND password_hash = $3",
    )
    .bind(new_hash)
    .bind(username)
    .bind(old_hash)
    .execute(pool)
    .await?;
    Ok(())
}

fn new_session_stamp() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}

pub async fn create(
    pool: &AnyPool,
    username: &str,
    password_hash: &str,
    role: &str,
    tenant_id: &str,
    created_by: &str,
) -> Result<ConsoleUser> {
    let res = sqlx::query(
        "INSERT INTO console_users \
         (username, password_hash, role, tenant_id, created_by, session_stamp, issuer_stamp) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(username)
    .bind(password_hash)
    .bind(role)
    .bind(tenant_id)
    .bind(created_by)
    .bind(new_session_stamp())
    .bind(new_session_stamp())
    .execute(pool)
    .await;
    match res {
        Ok(_) => {}
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            bail!("user '{username}' already exists");
        }
        Err(e) => return Err(e.into()),
    }
    get(pool, username)
        .await?
        .ok_or_else(|| anyhow::anyhow!("user created but not found"))
}

pub async fn update(
    pool: &AnyPool,
    username: &str,
    role: Option<&str>,
    password_hash: Option<&str>,
    disabled: Option<bool>,
) -> Result<Option<ConsoleUser>> {
    if role.is_none() && password_hash.is_none() && disabled.is_none() {
        return get(pool, username).await;
    }
    let Some(existing) = get(pool, username).await? else {
        return Ok(None);
    };
    // A change to what a session was granted on ends the sessions issued before it.
    let ends_sessions = password_hash.is_some()
        || role.is_some_and(|r| r != existing.role)
        || disabled.is_some_and(|d| d != existing.disabled);
    // Losing the standing to mint tokens also ends the tokens minted with it. A password change
    // does not: it must be possible to rotate one without cutting off every integration.
    let ends_issued = existing.role == "admin"
        && !existing.disabled
        && (role.is_some_and(|r| r != "admin") || disabled == Some(true));
    sqlx::query(
        "UPDATE console_users SET \
            role = COALESCE($1, role), \
            password_hash = COALESCE($2, password_hash), \
            disabled = COALESCE($3, disabled), \
            updated_at = $4, \
            session_stamp = COALESCE($6, session_stamp), \
            issuer_stamp = COALESCE($7, issuer_stamp) \
         WHERE lower(username) = lower($5)",
    )
    .bind(role)
    .bind(password_hash)
    .bind(disabled.map(|d| if d { 1i64 } else { 0 }))
    .bind(now_rfc3339(chrono::Utc::now()))
    .bind(username)
    .bind(ends_sessions.then(new_session_stamp))
    .bind(ends_issued.then(new_session_stamp))
    .execute(pool)
    .await?;
    get(pool, username).await
}

pub async fn delete(pool: &AnyPool, username: &str) -> Result<bool> {
    let res = sqlx::query("DELETE FROM console_users WHERE lower(username) = lower($1)")
        .bind(username)
        .execute(pool)
        .await?;
    Ok(res.rows_affected() > 0)
}

pub async fn count_admins(pool: &AnyPool) -> Result<i64> {
    let n: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM console_users WHERE role = 'admin' AND disabled = 0",
    )
    .fetch_one(pool)
    .await?;
    Ok(n)
}
