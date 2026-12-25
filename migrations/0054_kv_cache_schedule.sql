-- Copyright (c) 2026 ZyvorAI Labs Private Limited.
-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
-- Scheduled KV-cache cleanup (docs/AI_INFERENCE.md), opt-in per location and off by default.
-- schedule_anchor_at is when the schedule was switched on or last claimed a run; '' = never.
ALTER TABLE kv_cache_locations ADD COLUMN auto_cleanup INTEGER NOT NULL DEFAULT 0;
ALTER TABLE kv_cache_locations ADD COLUMN cleanup_interval_secs INTEGER NOT NULL DEFAULT 3600;
ALTER TABLE kv_cache_locations ADD COLUMN schedule_anchor_at TEXT NOT NULL DEFAULT '';
