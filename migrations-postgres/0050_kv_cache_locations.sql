-- Copyright (c) 2026 ZyvorAI Labs Private Limited.
-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
-- KV-cache locations (docs/AI_INFERENCE.md): a key prefix inside a registered bucket that holds an
-- inference engine's cold tier, with its retention policy. 0 means no limit.
CREATE TABLE IF NOT EXISTS kv_cache_locations (
    id           TEXT PRIMARY KEY,
    tenant_id    TEXT NOT NULL,
    name         TEXT NOT NULL,
    bucket_id    TEXT NOT NULL,
    prefix       TEXT NOT NULL,
    max_bytes    BIGINT NOT NULL DEFAULT 0,
    max_age_secs BIGINT NOT NULL DEFAULT 0,
    metrics_url  TEXT NOT NULL DEFAULT '',
    created_by   TEXT NOT NULL,
    created_at   TEXT NOT NULL DEFAULT (to_char(now() AT TIME ZONE 'utc', 'YYYY-MM-DD"T"HH24:MI:SS.MS"Z"')),
    UNIQUE(bucket_id, prefix),
    UNIQUE(tenant_id, name)
);
