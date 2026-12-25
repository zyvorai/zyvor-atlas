-- Copyright (c) 2026 ZyvorAI Labs Private Limited.
-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
-- Schedules for Kubernetes VolumeGroupSnapshots. Separate from snapshot_schedules, which belong to
-- one Atlas volume; these select PVCs by label. The snapshots themselves are recorded only by
-- Kubernetes.

CREATE TABLE IF NOT EXISTS group_snapshot_schedules (
    id            TEXT PRIMARY KEY,
    tenant_id     TEXT NOT NULL DEFAULT 'global',
    namespace     TEXT NOT NULL,
    name          TEXT NOT NULL,                -- prefix of the snapshot names
    class         TEXT NOT NULL,
    match_labels  TEXT NOT NULL,                -- JSON object
    interval_secs INTEGER NOT NULL,
    keep          INTEGER NOT NULL DEFAULT 0,   -- ready snapshots of this schedule to retain (0 = all)
    enabled       INTEGER NOT NULL DEFAULT 1,
    last_run_at   TEXT,
    next_run_at   TEXT NOT NULL,
    created_at    TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);

CREATE INDEX IF NOT EXISTS idx_group_snapshot_schedules_due
    ON group_snapshot_schedules(enabled, next_run_at);
