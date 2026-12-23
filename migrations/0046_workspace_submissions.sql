-- Copyright (c) 2026 ZyvorAI Labs Private Limited.
-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
-- Review and publish of agent workspaces (docs/AGENT_SANDBOX.md). A submission is one sealed snapshot
-- of a workspace with the decision made on it. Its row outlives the workspace, so the workspace's name,
-- owner and base snapshot are copied onto it. `state` is submitting (internal, not listed), submitted,
-- approved, rejected or published. Times are Unix seconds. `review_deadline_unix` is how long a
-- submitted or approved workspace is kept past its TTL (0 until it is submitted).
CREATE TABLE IF NOT EXISTS workspace_submissions (
    id                  TEXT PRIMARY KEY,
    workspace_id        TEXT NOT NULL,
    workspace_name      TEXT NOT NULL,
    workspace_owner     TEXT NOT NULL,
    tenant_id           TEXT NOT NULL,
    base_snapshot_id    TEXT NOT NULL,
    sealed_snapshot_id  TEXT NOT NULL DEFAULT '',
    summary             TEXT NOT NULL,
    state               TEXT NOT NULL,
    submitted_by        TEXT NOT NULL,
    decided_by          TEXT,
    decision_reason     TEXT,
    published_volume_id TEXT,
    created_at_unix     BIGINT NOT NULL,
    decided_at_unix     BIGINT
);
CREATE INDEX IF NOT EXISTS idx_workspace_submissions_tenant ON workspace_submissions (tenant_id);
CREATE INDEX IF NOT EXISTS idx_workspace_submissions_workspace ON workspace_submissions (workspace_id);
CREATE INDEX IF NOT EXISTS idx_workspace_submissions_snapshot ON workspace_submissions (sealed_snapshot_id);
ALTER TABLE agent_workspaces ADD COLUMN review_deadline_unix BIGINT NOT NULL DEFAULT 0;
