// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Console sign-in sessions. A token from `POST /auth/login` carries a `session` claim naming the
//! account as it was at sign-in, and is honoured only while that still holds: disabling, deleting
//! or demoting a console user, or changing a password, ends the sessions issued before. A service
//! token minted by a console admin user carries an `issuer` claim instead, and ends when that user
//! is demoted, disabled or deleted, but not on a password change. Other service tokens, SSO and
//! identity-provider tokens carry neither: they are ended through the revocation list or by their
//! expiry.

use sha2::{Digest, Sha256};

use crate::auth::TokenIssuer;
use crate::state::AppState;

const USER: &str = "user:";
const BOOTSTRAP: &str = "bootstrap:";

/// Why a token with a stale `issuer` claim is refused.
pub(crate) const ISSUER_ENDED: &str =
    "the admin who issued this token no longer holds that role: issue a new one";

/// Whether a `session` claim is a console user's (as opposed to the bootstrap admin's).
pub(crate) fn is_user_session(session: &str) -> bool {
    session.starts_with(USER)
}

/// Whether the admin grant a token was minted on still stands. `Err` means it could not be read;
/// callers refuse the request.
pub(crate) async fn issuer_is_current(
    state: &AppState,
    issuer: &TokenIssuer,
) -> anyhow::Result<bool> {
    Ok(
        atlas_inventory::users::admin_grant(&state.pool, &issuer.user)
            .await?
            .is_some_and(|stamp| stamp == issuer.stamp),
    )
}

/// The claim for a console user whose row carries `stamp`.
pub(crate) fn user_session(stamp: &str) -> String {
    format!("{USER}{stamp}")
}

/// The claim for the bootstrap admin, which has no row: it changes with `ATLAS_ADMIN_PASSWORD`.
/// Keyed with the signing secret, so a token does not let its holder test password guesses.
pub(crate) fn bootstrap_session(secret: &str, username: &str, password: &str) -> String {
    let mut h = Sha256::new();
    h.update(b"atlas.console.bootstrap-session.v1\0");
    for part in [secret, username, password] {
        h.update((part.len() as u64).to_be_bytes());
        h.update(part.as_bytes());
    }
    let digest: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
    format!("{BOOTSTRAP}{digest}")
}

/// Whether the `session` claim of an otherwise valid token still stands. `Err` means the account
/// could not be read; callers refuse the request without ending the session.
pub(crate) async fn is_current(
    state: &AppState,
    subject: &str,
    role: &str,
    tenant_id: &str,
    session: &str,
) -> anyhow::Result<bool> {
    if let Some(stamp) = session.strip_prefix(USER) {
        return atlas_inventory::users::session_is_current(
            &state.pool,
            subject,
            role,
            tenant_id,
            stamp,
        )
        .await;
    }
    let c = &state.config;
    Ok(subject == c.admin_username
        && std::iter::once(&c.jwt_secret)
            .chain(c.jwt_secret_previous.as_ref())
            .any(|secret| {
                session == bootstrap_session(secret, &c.admin_username, &c.admin_password)
            }))
}
