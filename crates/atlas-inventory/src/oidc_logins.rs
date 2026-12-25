// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! SSO logins in progress (`migrations/0052_oidc_pending_logins.sql`), stored in the database so the
//! callback may reach any replica that shares it. A login is taken at most once and only before it
//! expires. Times are Unix seconds from the gateway's clock.

use anyhow::Result;
use sqlx::{AnyPool, Row};

/// What the callback needs to finish a login.
#[derive(Debug, PartialEq, Eq)]
pub struct PendingLogin {
    pub nonce: String,
    pub pkce_verifier: String,
}

/// Store a login under `state_hash` until `expires_at`, and drop rows already expired at `now`.
pub async fn stash(
    pool: &AnyPool,
    state_hash: &str,
    login: &PendingLogin,
    now: i64,
    expires_at: i64,
) -> Result<()> {
    sqlx::query("DELETE FROM oidc_pending_logins WHERE expires_at <= $1")
        .bind(now)
        .execute(pool)
        .await?;
    sqlx::query(
        "INSERT INTO oidc_pending_logins (state_hash, nonce, pkce_verifier, expires_at)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(state_hash)
    .bind(&login.nonce)
    .bind(&login.pkce_verifier)
    .bind(expires_at)
    .execute(pool)
    .await?;
    Ok(())
}

/// Remove and return the unexpired login stored under `state_hash`. One `DELETE ... RETURNING`, so
/// of two callbacks racing on the same state only one gets it.
pub async fn take(pool: &AnyPool, state_hash: &str, now: i64) -> Result<Option<PendingLogin>> {
    let rows = sqlx::query(
        "DELETE FROM oidc_pending_logins WHERE state_hash = $1 AND expires_at > $2
         RETURNING nonce, pkce_verifier",
    )
    .bind(state_hash)
    .bind(now)
    .fetch_all(pool)
    .await?;
    match rows.first() {
        Some(row) => Ok(Some(PendingLogin {
            nonce: row.try_get("nonce")?,
            pkce_verifier: row.try_get("pkce_verifier")?,
        })),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login(n: &str) -> PendingLogin {
        PendingLogin {
            nonce: format!("nonce-{n}"),
            pkce_verifier: format!("verifier-{n}"),
        }
    }

    #[tokio::test]
    async fn a_login_is_shared_between_pools_used_once_and_expires() {
        let db = format!(
            "{}/atlas-oidc-logins-{}.db",
            std::env::temp_dir().display(),
            std::process::id()
        );
        let _ = std::fs::remove_file(&db);
        let url = format!("sqlite://{db}?mode=rwc");
        let first = crate::connect(&url).await.unwrap();
        crate::migrate(&first, &url).await.unwrap();
        let second = crate::connect(&url).await.unwrap();

        stash(&first, "a", &login("a"), 100, 700).await.unwrap();
        assert_eq!(take(&second, "a", 200).await.unwrap(), Some(login("a")));
        assert_eq!(take(&first, "a", 200).await.unwrap(), None, "single use");
        assert_eq!(take(&second, "a", 200).await.unwrap(), None, "single use");

        stash(&first, "b", &login("b"), 100, 700).await.unwrap();
        assert_eq!(take(&second, "b", 700).await.unwrap(), None, "expired");
        assert_eq!(take(&second, "unknown", 100).await.unwrap(), None);

        // The next stash prunes the expired row.
        stash(&first, "c", &login("c"), 800, 1400).await.unwrap();
        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM oidc_pending_logins")
            .fetch_one(&first)
            .await
            .unwrap();
        assert_eq!(left, 1);
        let _ = std::fs::remove_file(&db);
    }
}
