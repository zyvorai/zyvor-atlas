-- Copyright (c) 2026 ZyvorAI Labs Private Limited.
-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
-- SSO logins in progress, shared by every replica so the callback may reach any of them (docs/HA.md).
-- `state_hash` is the SHA-256 (hex) of the OAuth `state`; the value itself is not stored. A row is
-- deleted by the callback that uses it (single use) and is dead after `expires_at` (Unix seconds).
CREATE TABLE IF NOT EXISTS oidc_pending_logins (
    state_hash    TEXT PRIMARY KEY,
    nonce         TEXT NOT NULL,
    pkce_verifier TEXT NOT NULL,
    expires_at    BIGINT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_oidc_pending_logins_expires ON oidc_pending_logins (expires_at);
