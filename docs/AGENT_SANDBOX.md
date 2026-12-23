<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Agent storage sandbox

Status: **stage 1 (submit, review, publish) is implemented; not verified on real infrastructure.** Stages 2 and 3 are design only.

## Goal

An agent works on a copy of real data. It cannot change the original. When it is done, a person
sees exactly what it changed and decides whether to keep it.

## Today

[Agent workspaces](NATIVE_FS.md#agent-workspaces) already give most of the first half:

| Need | Exists |
|---|---|
| Instant copy, source never written | `POST /workspaces` (snapshot and clone) |
| Lifetime, size admission, per-tenant and per-owner limits | TTL, `max_bytes`, `ATLAS_WORKSPACE_*`, token `workspace_bytes` |
| Undo and discard | `reset`, `DELETE`, expiry GC |
| Limited agent credentials, call budgets, audit | scoped MCP tokens ([MCP.md](MCP.md#agent-identity-and-guardrails)) |
| What changed | `GET /workspaces/{id}/changes` (paths and metadata, filesystems only) |

Missing: a frozen result to review, an approval by someone other than the agent, and a way to keep
the result.

`tools/atlas_data` has its own review and publish flow over a virtual file manifest
([AI_DATA_SERVICES.md](AI_DATA_SERVICES.md)). This design is for real filesystems that a process
mounts. The two stay separate.

## Flow

```
create -> active --submit--> submitted --approve--> approved --publish--> published
            ^                    |
            +------ reject ------+
```

1. An orchestrator creates a workspace and mounts it into the agent's runtime.
2. The agent works, then calls `submit_workspace` with a short summary.
3. Atlas snapshots the workspace (the **sealed snapshot**). Later writes do not affect the review.
4. A reviewer reads the change list, base against sealed. For file contents they mount both
   read-only (`<fs>@<snap>`).
5. The reviewer approves or rejects. Rejecting returns the workspace to `active`.
6. Publish keeps the approved result.

A submission records what was flushed to the cluster. The orchestrator should have the agent close
its files, or unmount, before submitting.

## Keeping the result, in three stages

| Stage | What "keep" means | Engine work | Conflicts |
|---|---|---|---|
| 1. Publish | The sealed snapshot becomes a new, independent filesystem. The source is untouched. | None beyond the diff below | Impossible |
| 2. Fast-forward | The source adopts the sealed tree, only if the source has not changed since the fork | One atomic catalog command | Refused, not merged |
| 3. Merge | Selected paths apply to a source that has moved on | Three-way compare, object ids unique across filesystems | Reported and chosen by a person |

Build stage 1 first. It delivers review and approval without ever writing to real data. Stage 3 is
the hard case listed under [What changed](NATIVE_FS.md#what-changed) and should wait for demand.

For stage 2 the catalog needs a per-filesystem change sequence, recorded at fork time and checked
inside the apply command, so the check and the write cannot be separated by another writer. It also
needs its own snapshot of the source taken first, so an apply can be undone.

## Changes needed for stage 1

**Engine** (`atlas-native`): compare two snapshots. `fs_changes` compares the live tree with the
base snapshot; it must also accept the sealed snapshot as the newer side. Inode numbers are kept
across clone and snapshot, so rename detection is unchanged.

**Database** (next migration, SQLite and Postgres): `workspace_submissions` with `id`,
`workspace_id`, `tenant_id`, `sealed_snapshot_id`, `summary`, `state`, `submitted_by`,
`decided_by`, `decision_reason`, `published_volume_id` and timestamps.

**REST**

```
POST /workspaces/{id}/submit            {"summary": "..."}
GET  /workspaces/{id}/submissions
GET  /submissions/{id}/changes          paged, same shape as /changes
POST /submissions/{id}/approve          {"reason": "..."}
POST /submissions/{id}/reject           {"reason": "..."}
POST /submissions/{id}/publish          {"name": "..."}
```

**MCP**: `submit_workspace` (guarded write) and `get_submission` (read). There is deliberately no
approve, reject or publish tool.

**Console**: a Reviews page with the summary, counts, the path list, warnings, and Approve or Reject.

## Rules

- The approver must not be the submitter or the workspace owner.
- Approval applies to one sealed snapshot. Changing anything means a new submission.
- A submitted workspace is not discarded by TTL. It gets a review deadline
  (`ATLAS_WORKSPACE_REVIEW_TTL_SECS`, default 7 days) so abandoned ones still go.
- Reset is refused while a submission is pending.
- Every step is audited: `workspace.submit`, `.approve`, `.reject`, `.publish`.
- The review page warns on mass deletion, on many rewritten files, and on changes under paths the
  operator marks sensitive. These are hints for the reviewer and block nothing.

## Security boundary

**A workspace isolates data, not the agent.** atlas-native uses one shared API token
([NATIVE_VS_CEPH.md](NATIVE_VS_CEPH.md), O4). A process that holds it can reach the source
directly and every control above is bypassed. Therefore:

- The agent runtime gets a mounted filesystem and a scoped MCP token, and **no** storage cluster
  credential. The orchestrator or CSI node plugin does the mounting.
- Network policy must stop the agent reaching the native cluster API.
- Scoped native-cluster credentials are needed before anyone calls this safe against a hostile agent.

Process, network and tool sandboxing of the agent are outside Atlas.

## Limits carried over

- `max_bytes` is checked when the workspace is created, not enforced on writes. The tenant quota
  bounds growth.
- The change list is refused, never truncated, above its limits (1,000,000 inodes, 100,000
  changes, 8 s). A submission over them cannot be reviewed. None of these has been measured on
  large trees.
- Block volumes have no paths, so they can be reset and discarded but not reviewed.

## Done when (stage 1)

- A write made after submit does not appear in the review or the published filesystem.
- The submitter cannot approve their own submission, over REST or MCP.
- Publishing leaves the source byte-for-byte unchanged, checked against live native nodes.
- Expiry does not remove a submitted workspace before its review deadline.
- A real agent has run create, work, submit; a person has approved and published it on the lab.

## Open questions

- Can the CSI driver mount a workspace volume that it did not provision? If not, that is stage 1 work.
- Should approval need two people for sources marked sensitive? The two-operator proposal flow
  already exists and could be reused.
