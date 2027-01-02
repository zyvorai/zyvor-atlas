-- Copyright (c) 2026 ZyvorAI Labs Private Limited.
-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
-- When the newest ready snapshot of a group schedule was requested, for the overdue alert.
-- Kubernetes is the only record of the snapshots, so the scheduler notes it here.
ALTER TABLE group_snapshot_schedules ADD COLUMN last_success_at TEXT;
