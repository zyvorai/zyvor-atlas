-- Copyright (c) 2026 ZyvorAI Labs Private Limited.
-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
-- Quota claims taken at admission time, so requests that are still in flight count against a
-- tenant's quota; tombstones that stop a discovery pass from re-inserting a volume deleted while
-- the pass was running; and the owning tenant for snapshots and backups that were recorded as 'global'.

CREATE TABLE IF NOT EXISTS storage_quota_claims (
    id            TEXT PRIMARY KEY,           -- the job id, or a request id for synchronous work
    tenant_id     TEXT NOT NULL,
    volume_id     TEXT NOT NULL,
    target_bytes  INTEGER NOT NULL,             -- size the volume will have once the work is done
    created_at    TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_quota_claims_tenant ON storage_quota_claims (tenant_id);

CREATE TABLE IF NOT EXISTS storage_volume_tombstones (
    volume_id          TEXT PRIMARY KEY,
    backend_native_id  TEXT,
    deleted_at         TEXT NOT NULL
);

UPDATE storage_snapshots
   SET tenant_id = (SELECT v.tenant_id FROM storage_volumes v WHERE v.id = storage_snapshots.volume_id)
 WHERE tenant_id = 'global'
   AND EXISTS (SELECT 1 FROM storage_volumes v WHERE v.id = storage_snapshots.volume_id);

UPDATE storage_backups
   SET tenant_id = (SELECT v.tenant_id FROM storage_volumes v WHERE v.id = storage_backups.volume_id)
 WHERE tenant_id = 'global'
   AND EXISTS (SELECT 1 FROM storage_volumes v WHERE v.id = storage_backups.volume_id);
