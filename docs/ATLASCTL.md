<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# `atlasctl` command reference

`atlasctl` is a thin REST client for the Atlas gateway (`crates/atlasctl`). Each subcommand maps to one REST call (a few to a short sequence), pretty-prints the JSON response and exits. This reference was written from the clap definitions and dispatch code in `crates/atlasctl/src/main.rs` and `checkpoint.rs`; the same operations are described endpoint-by-endpoint in [API.md](API.md). `atlasctl --help` and `atlasctl <command> --help` are authoritative for your build.

**142 commands** are listed here: 126 top-level commands, 15 `io` subcommands and `checkpoint seal`, which is every clap variant (the two wrapper commands `io` and `checkpoint` are not listed separately).

## Global flags

| Flag | Environment | Default | Meaning |
|---|---|---|---|
| `--base-url <URL>` | `ATLAS_BASE_URL` | `http://127.0.0.1:5110` | Gateway base URL (a trailing `/` is trimmed). |
| `--token <TOKEN>` | `ATLAS_TOKEN` | none | Bearer token, needed when the gateway runs with `ATLAS_AUTH_REQUIRED`. Treat as a secret: prefer the environment variable, since a flag is visible in `ps`. Mint one with `issue-token` (admin) or log in through the console. |
| `--wait-secs <N>` | `ATLAS_WAIT_SECS` | `30` | How long to follow a job the gateway queued (see below). `0` returns as soon as it is queued. |
| `--io-url <URL>` | `ATLAS_IO_URL` | `http://127.0.0.1:5111` | `atlas-io-agent` base URL, used only by `atlasctl io ...`. |

Path parameters are not URL-encoded by `atlasctl`; pass ids exactly as the API returns them. `{v1}` below stands for `/api/atlas/v1`.

`atlasctl --version` (`-V`) prints the version of the CLI itself; `atlasctl version` asks the gateway for its version.

## Queued jobs

Most writes are answered `202` with a `job_id`: the gateway has accepted the write, not done it. `atlasctl` prints that reply on stdout, then polls `GET {v1}/jobs/{job_id}` for up to `--wait-secs` and reports on stderr:

- `job <id> succeeded`: exit 0.
- `job <id> failed: <error>` (or `cancelled`): exit 1.
- `job <id> has NOT been confirmed finished (...)`: it was still queued or running when the time ran out, or its state could not be read. Exit 0; check it with `atlasctl jobs <id>`.

`dedup-estimate --background` returns at once.

## Output and exit codes

- The response body is printed to stdout (pretty-printed when it is JSON), including on an error status, so an error body is visible.
- **0**: success (HTTP 2xx), unless a followed job failed.
- **1**: any failure: a followed job that failed or was cancelled, a non-2xx response (`request failed: HTTP <status>` on stderr), a connection or file error (unreadable or invalid JSON file, a file over 4 MiB, unknown DataBridge stage), or a `checkpoint seal` precondition failure (volume not found or not a filesystem, bad flags).
- **2**: command-line usage error reported by clap (missing required argument, `--limit` outside 1-1000, conflicting flags).
- **3**: `checkpoint seal` only: the completion marker or preset check failed; nothing was created and a JSON `{"sealed": false, "refused": true, ...}` is printed.
- **4**: `checkpoint seal` only: the snapshot is sealed but pruning an older one failed for a reason other than a lock.
- Paged lists (`volumes`, `snapshots`, `jobs`) print `showing N of TOTAL` to stderr when the response has an `X-Total-Count` header.

The AI Ops Advisor, incidents, anomalies and what-if endpoints (`/ai/*`), workspaces beyond `workspace-changes`, native filesystem/replication administration and the other REST routes have no `atlasctl` subcommand: use the REST API ([API.md](API.md)) or the MCP tools ([MCP.md](MCP.md)).

## Health and inventory

Read-only. `discover` is the one write: it triggers a discovery pass.

| Command | Arguments | REST call / notes |
|---|---|---|
| `atlasctl health` | - | GET `/health` |
| `atlasctl ready` | - | GET `/readyz` (deep check: DB, driver, k8s) |
| `atlasctl doctor` | - | GET `/doctor` (ready + inventory + alerts + jobs); with a token, `/api/atlas/v1/doctor` adds the install checks |
| `atlasctl support-bundle [--output FILE]` | admin | GET `/api/atlas/v1/support-bundle`: redacted diagnostics as one JSON document |
| `atlasctl version` | - | GET `/version` |
| `atlasctl backends` | - | GET `/api/atlas/v1/backends` |
| `atlasctl backends-summary` | - | GET `/api/atlas/v1/backends/summary` |
| `atlasctl discover` | `[backend] (default bkd_ceph_lab)` | POST `/api/atlas/v1/backends/{backend}/discover` |
| `atlasctl clusters` | - | GET `/api/atlas/v1/clusters` |
| `atlasctl pools` | - | GET `/api/atlas/v1/pools` |
| `atlasctl osds` | - | GET `/api/atlas/v1/osds` |
| `atlasctl osd-replace-plan` | `<OSD_ID>` | GET `/api/atlas/v1/osd-replacements/plan` |
| `atlasctl osd-replace-start` | `<OSD_ID> --confirm` | POST `/api/atlas/v1/osd-replacements` |
| `atlasctl osd-replacements` | - | GET `/api/atlas/v1/osd-replacements` |
| `atlasctl osd-replace-show` | `<ID>` | GET `/api/atlas/v1/osd-replacements/{id}` |
| `atlasctl osd-replace-advance` | `<ID> --step [--confirm]` | POST `/api/atlas/v1/osd-replacements/{id}/advance` |
| `atlasctl osd-replace-abort` | `<ID> --confirm` | POST `/api/atlas/v1/osd-replacements/{id}/abort` |
| `atlasctl storage-classes` | - | GET `/api/atlas/v1/storage-classes` (live from Kubernetes) |
| `atlasctl tenants` | - | GET `/api/atlas/v1/tenants` |
| `atlasctl policies` | - | GET `/api/atlas/v1/policies` |

## Volumes and labels

Paging: `--limit` is 1-1000 (rejected by clap outside that range); without it the whole list is returned. When the response carries `X-Total-Count`, a footer `showing N of TOTAL` is printed on stderr so stdout stays valid JSON.

| Command | Arguments | REST call / notes |
|---|---|---|
| `atlasctl volumes` | `[--limit 1-1000] [--offset N]` | GET `/api/atlas/v1/volumes` |
| `atlasctl create-volume` | `<name> [--size-gib N] (default 2) [--kind block\|filesystem] (default block) [--backend ID] [--policy P] (default database) [--namespace NS] (default default) [--tenant T] (default tenant_default)` | POST `/api/atlas/v1/volumes`; without `--backend` a Ceph-backed PVC is provisioned (`create_pvc: true`), with it the volume is created directly on that backend (e.g. `bkd_native`). `--size-gib` is sent as bytes |
| `atlasctl delete-volume` | `<id> [--yes]` | DELETE `/api/atlas/v1/volumes/{id}?confirm={yes}` (production-class volumes are refused without `--yes`) |
| `atlasctl volume-bindings` | `<id>` | GET `/api/atlas/v1/volumes/{id}/bindings` |
| `atlasctl volume-labels` | `<id>` | GET `/api/atlas/v1/volumes/{id}/labels` |
| `atlasctl set-volume-label` | `<id> --key K --value V (both required)` | PUT `/api/atlas/v1/volumes/{id}/labels` with `{K: V}` (merges one label) |
| `atlasctl owner-workflows` | `<id>` | GET `/api/atlas/v1/owners/{id}/workflows` |
| `atlasctl refresh-usage` | - | POST `/api/atlas/v1/rbd-usage/refresh` |
| `atlasctl orphans` | - | GET `/api/atlas/v1/maintenance/orphans` |

## Snapshots

Paging as for volumes. See [WORM.md](WORM.md) for locks.

| Command | Arguments | REST call / notes |
|---|---|---|
| `atlasctl snapshots` | `[--limit 1-1000] [--offset N]` | GET `/api/atlas/v1/snapshots` |
| `atlasctl snapshot-volume` | `<volume_id> [--name N]` | POST `/api/atlas/v1/volumes/{volume_id}/snapshots` |
| `atlasctl clone-snapshot` | `<snapshot_id> --name N [--namespace NS]` | POST `/api/atlas/v1/snapshots/{snapshot_id}/clone` |
| `atlasctl restore-snapshot` | `<snapshot_id> [--name N]` | POST `/api/atlas/v1/snapshots/{snapshot_id}/restore` |
| `atlasctl delete-snapshot` | `<id> [--force]` | DELETE `/api/atlas/v1/snapshots/{id}?force=<bool>` |
| `atlasctl lock-snapshot` | `<id> --retain-secs N (required)` | POST `/api/atlas/v1/snapshots/{id}/lock` (extend-only retention lock; atlas-native) |
| `atlasctl snapshot-hygiene` | `[--stale-days N] [--max-per-volume N] [--lock-warn-days N] [--stuck-minutes N]` | GET `/api/atlas/v1/snapshots/hygiene` (read-only findings) |
| `atlasctl schedule-snapshots` | `<volume_id> --interval-secs N (required) [--keep N] (default 0)` | POST `/api/atlas/v1/volumes/{volume_id}/schedule` with `{interval_secs, keep}` |
| `atlasctl schedule-backups` | `<volume_id> --bucket-id B --interval-secs N (both required) [--keep N] (default 0) [--mode M] (default manifest)` | POST `/api/atlas/v1/volumes/{volume_id}/schedule` with `kind: backup` |
| `atlasctl schedules` | `[--volume-id V]` | GET `/api/atlas/v1/schedules` |
| `atlasctl delete-schedule` | `<id>` | DELETE `/api/atlas/v1/schedules/{id}` |
| `atlasctl schedule-coverage` | `[--min-keep N] [--overdue-intervals N]` | GET `/api/atlas/v1/schedules/coverage` |

## Jobs

| Command | Arguments | REST call / notes |
|---|---|---|
| `atlasctl jobs` | `[id] [--state queued\|running\|succeeded\|failed\|cancelled] [--limit 1-1000] [--offset N]` | GET `/api/atlas/v1/jobs` (newest first, 100 by default server-side) or GET `/api/atlas/v1/jobs/{id}` when an id is given (the filters are then ignored) |
| `atlasctl cancel-job` | `<id>` | POST `/api/atlas/v1/jobs/{id}/cancel` (admin; 409 if the job is already terminal) |

## Buckets, backups and restore

Ceph RGW buckets by default; see [RUSTFS.md](RUSTFS.md) for bring-your-own S3.

| Command | Arguments | REST call / notes |
|---|---|---|
| `atlasctl buckets` | - | GET `/api/atlas/v1/buckets` |
| `atlasctl create-bucket` | `<name> [--namespace NS] [--max-objects N] [--max-size S] (e.g. 2G)` | POST `/api/atlas/v1/buckets` |
| `atlasctl delete-bucket` | `<id> [--force]` | DELETE `/api/atlas/v1/buckets/{id}?force=<bool>` (`--force` if it still holds backups) |
| `atlasctl bucket-stats` | `<id>` | GET `/api/atlas/v1/buckets/{id}/stats` |
| `atlasctl bucket-objects` | `<id> [--prefix P]` | GET `/api/atlas/v1/buckets/{id}/objects` |
| `atlasctl backup-volume` | `<volume_id> --bucket-id B (required) [--mode manifest\|data] (default manifest) [--keep N] (default 0 = config default) [--max-age-secs N] (default 0 = config default)` | POST `/api/atlas/v1/backup-jobs` |
| `atlasctl backups` | - | GET `/api/atlas/v1/backups` |
| `atlasctl delete-backup` | `<id>` | DELETE `/api/atlas/v1/backups/{id}` |
| `atlasctl backup-download` | `<id> [--what data\|manifest] (default manifest)` | GET `/api/atlas/v1/backups/{id}/download` (presigned URL) |
| `atlasctl restore-backup` | `<backup_id> [--name N] [--mode snapshot\|data] [--namespace NS] [--size-bytes N]` (mode default: snapshot, or data for an imported backup) | POST `/api/atlas/v1/restore-jobs` |
| `atlasctl import-backups` | `<bucket_id> [--dry-run]` | POST `/api/atlas/v1/backup-targets/{id}/import` |

## Ceph (live)

Need a real Ceph driver or Rook CRs; see [ARCHITECTURE.md](ARCHITECTURE.md), [NVME.md](NVME.md).

| Command | Arguments | REST call / notes |
|---|---|---|
| `atlasctl ceph-status` | - | GET `/api/atlas/v1/ceph/status` |
| `atlasctl ceph-osd-tree` | - | GET `/api/atlas/v1/ceph/osd-tree` |
| `atlasctl ceph-osd-df` | - | GET `/api/atlas/v1/ceph/osd-df` |
| `atlasctl ceph-df` | - | GET `/api/atlas/v1/ceph/df` |
| `atlasctl ceph-devices` | - | GET `/api/atlas/v1/ceph/devices` |
| `atlasctl ceph-nvme` | - | GET `/api/atlas/v1/ceph/nvme` |
| `atlasctl ceph-nvmeof` | - | GET `/api/atlas/v1/ceph/nvmeof` |
| `atlasctl ceph-nvmeof-create` | `<name> --storage-class SC (required) [--size-gib N] (default 2) [--namespace NS] (default default) [--tenant T] (default tenant_default) [--yes]` | POST `/api/atlas/v1/ceph/nvmeof/namespaces` (admin; `--yes` sets `confirm: true`) |
| `atlasctl ceph-osd-objectstore` | - | GET `/api/atlas/v1/ceph/osd-objectstore` |
| `atlasctl ceph-sizing` | - | GET `/api/atlas/v1/ceph/sizing` |
| `atlasctl ceph-metrics` | `[--prefix P]` | GET `/api/atlas/v1/metrics/ceph` |
| `atlasctl ceph-health-explain` | `[--codes A,B] [--file F]` | With `--file` (JSON of `ceph health detail -f json` or `{"codes":[..]}`): POST `/api/atlas/v1/ceph/health-explain`. Otherwise GET `/api/atlas/v1/ceph/health-explain` with `?codes=` when given; with neither it lists the table |
| `atlasctl ceph-pools` | - | GET `/api/atlas/v1/ceph/pools` |
| `atlasctl create-ceph-pool` | `<name> [--namespace NS] [--storage-class SC] [--replicated-size N] [--failure-domain D] [--device-class C]` | POST `/api/atlas/v1/ceph/pools` |
| `atlasctl delete-ceph-pool` | `<name> [--force]` | DELETE `/api/atlas/v1/ceph/pools/{name}?force=<bool>` |
| `atlasctl ceph-filesystems` | - | GET `/api/atlas/v1/ceph/filesystems` |
| `atlasctl create-ceph-filesystem` | `<name> [--namespace NS] [--storage-class SC] [--data-pool-name P] [--replicated-size N]` | POST `/api/atlas/v1/ceph/filesystems` |
| `atlasctl delete-ceph-filesystem` | `<name> [--force]` | DELETE `/api/atlas/v1/ceph/filesystems/{name}?force=<bool>` |
| `atlasctl ceph-object-stores` | - | GET `/api/atlas/v1/ceph/object-stores` |
| `atlasctl create-ceph-object-store` | `<name> [--namespace NS] [--storage-class SC] [--replicated-size N] [--gateway-port N] [--gateway-instances N]` | POST `/api/atlas/v1/ceph/object-stores` |
| `atlasctl delete-ceph-object-store` | `<name> [--force]` | DELETE `/api/atlas/v1/ceph/object-stores/{name}?force=<bool>` |

## Raw RBD images

Direct RBD, bypassing CSI.

| Command | Arguments | REST call / notes |
|---|---|---|
| `atlasctl rbd-images` | `[--pool P]` | GET `/api/atlas/v1/rbd-images` |
| `atlasctl create-rbd-image` | `<name> [--size-gib N] (default 1) [--pool P]` | POST `/api/atlas/v1/rbd-images` |
| `atlasctl delete-rbd-image` | `<pool> <image>` | DELETE `/api/atlas/v1/rbd-images/{pool}/{image}` |
| `atlasctl clone-rbd-image` | `<pool> <image> --name N (required) [--snap S]` | POST `/api/atlas/v1/rbd-images/{pool}/{image}/clone` |
| `atlasctl resize-rbd-image` | `<pool> <image> --size-gib N (required)` | POST `/api/atlas/v1/rbd-images/{pool}/{image}/resize` (grow) |
| `atlasctl flatten-rbd-image` | `<pool> <image>` | POST `/api/atlas/v1/rbd-images/{pool}/{image}/flatten` |
| `atlasctl rbd-snaps` | `<pool> <image> [--name N]` | GET `/api/atlas/v1/rbd-images/{pool}/{image}/snapshots`; with `--name` POST to the same path to create a snapshot |
| `atlasctl rollback-rbd-image` | `<pool> <image> --snap S (required)` | POST `/api/atlas/v1/rbd-images/{pool}/{image}/rollback` with `{name: S}` |

## Monitoring, capacity and planning

Mostly read-only. `*-file` and `scrub-plan` read a JSON file (max 4 MiB) and POST it; they start nothing.

| Command | Arguments | REST call / notes |
|---|---|---|
| `atlasctl metrics` | - | GET `/api/atlas/v1/metrics/summary` |
| `atlasctl self-metrics` | - | GET `/metrics` (Prometheus text) |
| `atlasctl alerts` | `[--state open\|resolved]` | GET `/api/atlas/v1/alerts` |
| `atlasctl history` | `[--minutes N] (default 60)` | GET `/api/atlas/v1/metrics/history` |
| `atlasctl forecast` | `[--minutes N] (default 1440)` | GET `/api/atlas/v1/metrics/forecast` |
| `atlasctl capacity-forecast` | `[--minutes N] (default 10080)` | GET `/api/atlas/v1/capacity/forecast` |
| `atlasctl capacity-forecast-file` | `<file>` | POST `/api/atlas/v1/capacity/forecast` (usage samples as JSON) |
| `atlasctl quota-headroom` | `[--warn-percent F] [--critical-percent F]` | GET `/api/atlas/v1/tenants/quota-headroom` |
| `atlasctl scrub-plan` | `<file>` | POST `/api/atlas/v1/maintenance/scrub-plan` (dry run) |
| `atlasctl dedup-estimate` | `<pool_id> [--max-bytes N] [--max-secs N] [--background]` | Default GET `/api/atlas/v1/pools/{pool_id}/dedup-estimate` with the limits as query parameters (admin; reads data). With `--background` POST the same path with a JSON body, queueing a `dedup.estimate` job; poll it with `atlasctl jobs <id>`. See [DEDUP_ESTIMATE.md](DEDUP_ESTIMATE.md) |
| `atlasctl native-reduction` | - | GET `/api/atlas/v1/native/reduction` (see [NATIVE_DATA_REDUCTION.md](NATIVE_DATA_REDUCTION.md)) |
| `atlasctl native-health` | - | GET `/api/atlas/v1/native/health` (node, group and data-node health, stopped replicas with their reason, rebuild extents and limits; 404 when the native backend is not enabled; see [NATIVE_NODE.md](NATIVE_NODE.md)) |
| `atlasctl workspace-changes` | `<id> [--cursor C] [--limit 1-10000]` | GET `/api/atlas/v1/workspaces/{id}/changes` (metadata only; page with the previous `next_cursor`) |
| `atlasctl io-ai` | - | GET `/api/atlas/v1/io/ai` (via the gateway's atlas-io agent link) |
| `atlasctl io-gpu` | - | GET `/api/atlas/v1/io/gpu` (via the gateway's atlas-io agent link) |

## Tenants, quotas, policies and audit

| Command | Arguments | REST call / notes |
|---|---|---|
| `atlasctl tenant-policies` | `<tenant_id>` | GET `/api/atlas/v1/tenants/{tenant_id}/policies` |
| `atlasctl set-tenant-policy` | `<tenant_id> <intent> --storage-class SC (required) [--access-mode M] (default ReadWriteOnce) [--volume-mode M] (default Filesystem)` | PUT `/api/atlas/v1/tenants/{tenant_id}/policies/{intent}` (admin) |
| `atlasctl quota` | `<tenant_id>` | GET `/api/atlas/v1/tenants/{tenant_id}/quota` |
| `atlasctl set-quota` | `<tenant_id> [--max-bytes N] (default 0) [--max-volumes N] (default 0)` | PUT `/api/atlas/v1/tenants/{tenant_id}/quota` (0 = unlimited) |
| `atlasctl audit` | `[--actor A] [--action A] [--resource-type T] [--resource-id R] [--run-id R] [--limit N] (default 100)` | GET `/api/atlas/v1/audit`; `--run-id` filters on the `X-Atlas-Run-Id` an agent run used |

## Admin, auth and day-2 operations

See [DAY2.md](DAY2.md), [MCP.md](MCP.md).

| Command | Arguments | REST call / notes |
|---|---|---|
| `atlasctl issue-token` | `<subject> [--role R] (default viewer) [--ttl-secs N] (default 3600) [--tool T]... [--volume V]... [--snapshot S]... [--workspace W]... [--path P]... [--workspace-bytes N]` | POST `/api/atlas/v1/auth/tokens` (admin). Fields are sent only when given. Any `--tool` or resource scope (`--volume/--snapshot/--workspace/--path`; ids or globs) makes the token MCP-only |
| `atlasctl maintenance` | - | GET `/api/atlas/v1/maintenance` (worker pause flag) |
| `atlasctl set-maintenance` | `--paused <true\|false> (required)` | POST `/api/atlas/v1/maintenance` with `{paused}` |
| `atlasctl cordon-backend` | `<id>` | POST `/api/atlas/v1/backends/{id}/cordon` |
| `atlasctl uncordon-backend` | `<id>` | POST `/api/atlas/v1/backends/{id}/uncordon` |
| `atlasctl upgrade-preflight` | - | GET `/api/atlas/v1/upgrade/preflight` |

## Cross-cluster DR (RBD mirroring)

See [DR.md](DR.md). Planned failover and failback order, and why a non-forced promote can be refused, are described there.

| Command | Arguments | REST call / notes |
|---|---|---|
| `atlasctl dr-readiness` | `[--target-rpo-secs N] [--drill-max-age-days N]` | GET `/api/atlas/v1/dr/readiness` (read-only score and gaps) |
| `atlasctl dr-peers` | - | GET `/api/atlas/v1/dr/peers` |
| `atlasctl dr-register-peer` | `<name> [--cluster-fsid F] [--secret-ref R]` | POST `/api/atlas/v1/dr/peers` |
| `atlasctl dr-preflight` | - | GET `/api/atlas/v1/dr/preflight` |
| `atlasctl dr-status` | - | GET `/api/atlas/v1/dr/status` |
| `atlasctl dr-mirrors` | - | GET `/api/atlas/v1/dr/mirrors` |
| `atlasctl dr-mirror-status` | `<id>` | GET `/api/atlas/v1/dr/mirrors/{id}/status` (live `rbd mirror image status`; whether a promote is clean) |
| `atlasctl dr-pool-mirroring` | `<pool>` | GET `/api/atlas/v1/dr/pools/{pool}/mirroring` |
| `atlasctl dr-set-pool-mirroring` | `<pool> <mode> (image or pool)` | PUT `/api/atlas/v1/dr/pools/{pool}/mirroring` with `{mode}` |
| `atlasctl dr-promote` | `<id> [--force] [--peer-replayed]` | POST `/api/atlas/v1/dr/mirrors/{id}/promote?force=<bool>&peer_replayed=<bool>` (both always sent; `--peer-replayed` is for journal mode) |
| `atlasctl dr-demote` | `<id>` | POST `/api/atlas/v1/dr/mirrors/{id}/demote` |
| `atlasctl dr-failover` | `<mirror_id> [--yes] [--force] [--peer-replayed]` | POST `/api/atlas/v1/dr/failover` with `confirm: <yes>` (refused without `--yes`) |
| `atlasctl dr-set-rpo` | `<id> --rpo-seconds N (required)` | POST `/api/atlas/v1/dr/mirrors/{id}/rpo` |
| `atlasctl volume-mirror-enable` | `<id> --peer P (required) [--mode snapshot\|...] (default snapshot)` | POST `/api/atlas/v1/volumes/{id}/mirror?mode=M&peer=P` |
| `atlasctl volume-mirror-disable` | `<id>` | DELETE `/api/atlas/v1/volumes/{id}/mirror` |

## Volume groups (consistency groups)

Local multi-image `rbd group` snapshots for direct-RBD volumes; see [DR.md](DR.md).

| Command | Arguments | REST call / notes |
|---|---|---|
| `atlasctl volume-groups` | - | GET `/api/atlas/v1/volume-groups` |
| `atlasctl volume-group-create` | `<name> <volume_id>... (one or more)` | POST `/api/atlas/v1/volume-groups` |
| `atlasctl volume-group` | `<id>` | GET `/api/atlas/v1/volume-groups/{id}` |
| `atlasctl volume-group-delete` | `<id>` | DELETE `/api/atlas/v1/volume-groups/{id}` (member volumes stay) |
| `atlasctl volume-group-add-member` | `<id> <volume_id>` | POST `/api/atlas/v1/volume-groups/{id}/members` (admin; direct-RBD volume in no group; 409 while the group has snapshots) |
| `atlasctl volume-group-remove-member` | `<id> <volume_id>` | DELETE `/api/atlas/v1/volume-groups/{id}/members/{volume_id}` (admin; the volume stays; 409 while the group has snapshots or for the last member) |
| `atlasctl volume-group-snapshot` | `<id> <name>` | POST `/api/atlas/v1/volume-groups/{id}/snapshots` (crash-consistent, every member) |
| `atlasctl volume-group-snapshot-delete` | `<id> <name>` | DELETE `/api/atlas/v1/volume-groups/{id}/snapshots/{name}` |
| `atlasctl volume-group-rollback` | `<id> <name> [--yes]` | POST `/api/atlas/v1/volume-groups/{id}/snapshots/{name}/rollback` with `confirm: <yes>` (destructive; refused without `--yes`) |

## DataBridge

See [DATABRIDGE.md](DATABRIDGE.md).

| Command | Arguments | REST call / notes |
|---|---|---|
| `atlasctl databridge-sources` | - | GET `/api/atlas/v1/databridge/sources` |
| `atlasctl databridge-plans` | - | GET `/api/atlas/v1/databridge/plans` |
| `atlasctl databridge-stage` | `<plan_id> <stage>` | POST `/api/atlas/v1/databridge/plans/{plan_id}/{stage}` for `assess`, `provision`, `full-load` (alias `fullload`), `cdc-start`, `cdc-stop`, `cdc-restart` (also accepted as `cdc/start` etc.), `validate`, `cutover`, `rollback`. `rollback-drill` is a GET of `.../rollback-drill` that prints the reverse-cutover steps without running them. Any other stage is an error before any request is sent |

## Training checkpoints

Defined in `crates/atlasctl/src/checkpoint.rs`; see [CHECKPOINTS.md](CHECKPOINTS.md). Only filesystem volumes on atlas-native can be sealed.

| Command | Arguments | REST call / notes |
|---|---|---|
| `atlasctl checkpoint seal` | `--volume V --path P (both required) and exactly one of --marker FILE / --preset dcp\|megatron\|orbax / --assume-complete; --root DIR (required unless --assume-complete; conflicts with it) [--lock-days N] (default 7, max 3650, 0 = do not lock) [--keep-last N] (>= 1) [--run-id R] [--dry-run]` | Checks completeness through the local mount `--root`, then GET `/api/atlas/v1/volumes/{V}`, GET `/api/atlas/v1/snapshots`, POST `/api/atlas/v1/volumes/{V}/snapshots` (named `ckpt.<run>.<step>.<hash>`), POST `/api/atlas/v1/snapshots/{id}/lock`, and DELETE `/api/atlas/v1/snapshots/{id}` for older unlocked snapshots this command made. Exit codes 3 and 4, see below |

## I/O sensor (`atlasctl io ...`)

Talks to `atlas-io-agent` at `--io-url` (default `http://127.0.0.1:5111`), not to the gateway. GET only; the bearer token (if any) is sent to the agent. See [IO_EBPF.md](IO_EBPF.md), [GPU.md](GPU.md).

| Command | Arguments | REST call / notes |
|---|---|---|
| `atlasctl io health` | - | GET `/io/health` |
| `atlasctl io summary` | - | GET `/io/summary` |
| `atlasctl io histograms` | - | GET `/io/histograms` |
| `atlasctl io workloads` | - | GET `/io/workloads` |
| `atlasctl io rca` | `[--volume V]` | GET `/io/rca` (`?volume=V`) |
| `atlasctl io ai` | - | GET `/io/ai` |
| `atlasctl io gpu` | - | GET `/io/gpu` |
| `atlasctl io gpu-correlation` | - | GET `/io/gpu-correlation` |
| `atlasctl io gpu-health` | - | GET `/io/gpu-health` |
| `atlasctl io gpu-xid` | - | GET `/io/gpu-xid` |
| `atlasctl io gpu-what-if` | `--gpus N --per-gpu-mbps N --storage-mbps N (all required)` | GET `/io/gpu-whatif` |
| `atlasctl io coverage` | - | GET `/io/coverage` |
| `atlasctl io native` | - | GET `/io/native` |
| `atlasctl io leases` | - | GET `/io/leases` |
| `atlasctl io metrics` | - | GET `/metrics` on the agent |

Argument notation: `<x>` is a required positional, `[x]` optional, `--flag` forms are options (required unless shown in brackets or given a default). Sizes in `--size-gib` are sent to the API in bytes.
