-- Copyright (c) 2026 ZyvorAI Labs Private Limited.
-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
-- A console user's sign-in tokens carry this stamp; it is replaced when the user's role, password
-- or disabled flag changes, which ends the sessions issued before the change.
ALTER TABLE console_users ADD COLUMN session_stamp TEXT NOT NULL DEFAULT '';
-- Operator switches that must survive a restart and apply to every replica (the job worker pause).
CREATE TABLE IF NOT EXISTS control_flags (
    name       TEXT PRIMARY KEY,
    value      TEXT NOT NULL,
    updated_by TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
