-- Copyright (c) 2026 ZyvorAI Labs Private Limited.
-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
-- Application snapshot hooks (docs/APPLICATION_RECOVERY.md): what still has to be thawed. One row
-- per namespace, so two captures never run its hooks at once. It outlives a gateway restart.
CREATE TABLE IF NOT EXISTS app_recovery_hook_runs (
    namespace         TEXT PRIMARY KEY,
    recovery_point_id TEXT NOT NULL,
    tenant_id         TEXT NOT NULL,
    actor_id          TEXT NOT NULL,
    targets           TEXT NOT NULL,                       -- post hooks still to run, JSON
    owner             TEXT NOT NULL,
    lease_until       BIGINT NOT NULL,                     -- unix seconds
    attempts          BIGINT NOT NULL DEFAULT 0
);
