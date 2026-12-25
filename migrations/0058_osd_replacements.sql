-- Copyright (c) 2026 ZyvorAI Labs Private Limited.
-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
-- Guided failed-disk replacement (docs/OSD_REPLACEMENT.md). active_slot is 1 while a replacement
-- is running and NULL once it ends, so the unique constraint allows only one at a time.
CREATE TABLE IF NOT EXISTS osd_replacements (
    id          TEXT PRIMARY KEY,
    osd_id      INTEGER NOT NULL,
    host        TEXT NOT NULL,
    devices     TEXT NOT NULL,                              -- JSON array of device names
    device_ids  TEXT NOT NULL,                              -- JSON array of Ceph device ids
    baseline    TEXT NOT NULL,                              -- JSON array of OSD ids at the start
    stage       TEXT NOT NULL,
    active_slot INTEGER UNIQUE,
    created_by  TEXT NOT NULL,
    created_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    updated_at  TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now'))
);
