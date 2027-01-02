-- Copyright (c) 2026 ZyvorAI Labs Private Limited.
-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
-- Incremental backups (docs/CHANGED_BLOCKS.md): the backup an incremental's RBD diff applies on
-- top of. NULL for full and manifest-only backups. Retention never deletes a referenced parent.
ALTER TABLE storage_backups ADD COLUMN parent_id TEXT;
CREATE INDEX IF NOT EXISTS idx_backups_parent ON storage_backups(parent_id);
