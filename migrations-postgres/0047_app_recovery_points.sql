-- Copyright (c) 2026 ZyvorAI Labs Private Limited.
-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
-- Application recovery points (docs/APPLICATION_RECOVERY.md): a namespace's manifests (never
-- Secrets) and one CSI VolumeSnapshot per PVC, under one name.
CREATE TABLE IF NOT EXISTS app_recovery_points (
    id         TEXT PRIMARY KEY,
    tenant_id  TEXT NOT NULL,
    name       TEXT NOT NULL,
    namespace  TEXT NOT NULL,
    status     TEXT NOT NULL,                              -- creating | pending | ready | failed
    manifests  TEXT NOT NULL,
    volumes    TEXT NOT NULL,
    error      TEXT,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL DEFAULT (to_char(now() AT TIME ZONE 'utc', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')),
    UNIQUE(tenant_id, name)
);
