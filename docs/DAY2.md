<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Atlas Day-2 Operations

Atlas is an *operable* control plane, not just observe-and-provision. This is the operator runbook for
the day-2 capabilities; see `docs/API.md` for full request/response detail. Everything below is
fake-first tested + CI-green; where a capability needs real infra to fully verify, it's called out.

## Control-plane durability & health
- **Survives restarts**: on boot the job engine recovers — an interrupted `running` job is failed-safe
  (never stuck), `queued`/`pending` jobs re-enqueued. Opt-in bounded retry per job.
- **Graceful shutdown**: `SIGTERM` drains in-flight REST + gRPC before exit (`terminationGracePeriodSeconds: 30`).
- **Probes**: `GET /livez` (liveness → restart) vs `GET /readyz` (deep: DB + real driver probe + worker
  heartbeats). Only an unreadable database fails `/readyz` (503, depool); a failed driver probe
  answers 200 `"status":"degraded"`, so alert on that field, not on the status code. Wire k8s livenessProbe→`/livez`, readinessProbe→`/readyz`.
- **Self-state backup**: `ATLAS_STATE_BACKUP_SECS` + `_ENDPOINT`/`_BUCKET`/`_ACCESS_KEY`/`_SECRET_KEY`
  (`_KEEP`, default 24) → snapshots of the control-plane DB (`VACUUM INTO` on SQLite,
  `pg_dump` on Postgres) to S3/RGW. Off by default. A failed backup raises a critical alert, resolved
  by the next successful one.
- **HA**: a DB leader lease (`leader_lease`) gates the periodic workers so only one replica schedules.
  Single-replica SQLite always wins; **true multi-replica needs Postgres** (`ATLAS_DATABASE_URL`).
  The job engine is already a **durable DB queue** (poller + atomic claim + stale reclaim) — see
  [HA.md](HA.md). A `postgres://` URL selects Postgres and
  its own migrations (`migrations-postgres/`); lab compose is at `deploy/postgres/`.

## Alerting (operator)
Rules: cluster health, pool near-full (75/85%), OSD down, capacity forecast, OSD latency, recovery,
**jobs failing (15m), CDC replication error, tenant quota approaching (80/95%)**. Lifecycle:
- `POST /alerts/{id}/ack` · `/silence[?secs]` (suppress webhook for a window) · `/resolve`.
- One webhook sink via `ATLAS_ALERT_WEBHOOK_URL`.

## Maintenance & cluster ops (admin)
- **Cordon** `POST /backends/{id}/cordon` · `/uncordon` — a cordoned backend rejects new provisioning (503).
- **Pause** `GET`/`POST /maintenance {paused}` — the job worker holds jobs (`queued`) until resumed.
  Stored in the database, so it survives a restart and applies to every replica.
- **Cancel a wedged job** `POST /jobs/{id}/cancel` — the job worker is single-threaded, so a job
  stuck inside a shelled-out `ceph`/`rbd` call that never returns (e.g. `rbd migration prepare`
  against a degraded pool — verified live) blocks every other job on the gateway for up to
  `ATLAS_JOB_TIMEOUT_SECS` (2h default). Cancel drops the dispatch future, killing any live
  `rbd`/`ceph` child process; `404`/`409` if the job is unknown or already terminal. `radosgw-admin`
  calls (bucket stats/quota) are separately bounded to 12s and can no longer wedge the queue this
  way — verified live: a `bucket.create` quota-set step stuck `running` was freed by cancel before
  the timeout fix landed; `ceph`/`rbd` calls have no equivalent bound and still need this endpoint.
- **OSD ops** `POST /osds/{id}/out|in|reweight?weight=` (`ceph osd …`). *Real Ceph.*
- **Failed disk** guided replacement: [OSD_REPLACEMENT.md](OSD_REPLACEMENT.md).
- **Safe to stop?** `GET /osds/ok-to-stop?ids=0,1` wraps `ceph osd ok-to-stop` so a node can be checked before
  it is taken down for maintenance. Read-only; a "no" is a normal answer with Ceph's PG counts. The answer is
  Ceph's own and was checked only against the fixture driver, not a live cluster.
- **Dynamic backends** `POST /backends {backend_type:"nfs"|"zfs", server, targets}` — instantiates a live
  driver + discovers it immediately (not just a catalog row).

## Volume lifecycle
- **QoS** `POST /rbd-images/{pool}/{image}/qos?iops=&bps=` (0 clears). *Real Ceph.*
- **Resize-down** `POST …/resize {size_bytes, allow_shrink:true}` — shrink is opt-in (data-loss guard).
- **Pool migration** `POST …/migrate?dest_pool=` (`rbd migration`). *Real Ceph.*
- **Orphan GC** `GET /maintenance/orphans` — backups whose source volume is gone; clean via `DELETE /backups/{id}`.

## Governance (admin/operator)
- **Token revocation** `POST /auth/tokens/{jti}/revoke` + `GET /auth/tokens/revoked` — kill a leaked
  token before its TTL. **Rate limiting** `ATLAS_RATE_LIMIT_RPM` (0=off) → 429.
- **Offboarding an admin** (demote, disable or delete the console user) also ends the service tokens
  minted from that user's sign-in. Re-issue the integrations' tokens first, as the bootstrap admin if
  they should not depend on a person.
- **Audit** `GET /audit.csv` export; `ATLAS_AUDIT_RETENTION_DAYS` prunes old rows. When
  `ATLAS_AUDIT_EXPORT_URL` is also set, rows are exported (batched JSON POST) to that sink — a
  SIEM webhook, Splunk HTTP Event Collector, Elastic/Fluent Bit HTTP input, anything that accepts
  a JSON POST — *before* deletion; a failed export leaves the rows in place for retry on the next
  6h tick, so a sink outage can never silently lose audit history.
- **Chargeback** `GET /chargeback` (`ATLAS_CHARGEBACK_USD_PER_GIB_MONTH`). **Policy drift** `GET /policy-drift`.

## DataBridge day-2
- CDC self-heal: `POST /databridge/plans/{id}/cdc/restart` re-establishes a stalled stream; the
  reconciler also auto-restarts an unhealthy stream up to 3× before giving up (→ `error` → alert).

## Cross-cluster DR (admin)
Control-plane catalog + hardened failover API; live `rbd mirror` still needs a second Ceph cluster.
See [DR.md](DR.md). `POST/GET /dr/peers`; `POST/DELETE /volumes/{id}/mirror` (peer required);
`GET /dr/mirrors` · `/dr/status` · `/dr/preflight`; `POST /dr/mirrors/{id}/promote|demote`
(`?force=1` for split-brain); `POST /dr/failover` (`confirm: true`); `POST /dr/mirrors/{id}/rpo`.
Fake mode skips the `rbd` CLI so drills succeed locally.

## Upgrades
- **Pre-flight** `GET /upgrade/preflight` — no HEALTH_ERR cluster / open critical alerts / in-flight
  jobs / lagging CDC → `{ ready, blockers }`. `scripts/deploy-remote.sh` gates on it (`--force`
  overrides). The pre-flight does not take a backup: do that first, see below.

## Rolling back the gateway

An upgrade can add database migrations, and a gateway does not start on a database that has one it
does not know: it logs `migration N was previously applied but is missing in the resolved
migrations` and goes into `CrashLoopBackOff`. So after such an upgrade `helm rollback` or
`kubectl rollout undo` alone does **not** work (seen going back to 0.13.4, 0.10.0 and 0.5.0). The
old build was never tested against the newer schema; do not edit `_sqlx_migrations` to force it.
What works is the old build **plus the database backup taken before the upgrade**. Only if both
builds have the same highest migration number (`migrations/` in the repository) is changing the
image enough.

Restoring a backup discards what Atlas recorded after it. Volumes, snapshots and buckets created
since still exist in storage and Kubernetes, but the restored catalog has no record of them (or of
their tenant and owner). Users, passwords and token revocations revert too: revoke again any token
revoked since the backup.

### Before every upgrade: back up

- **SQLite** (chart default and `deploy/k8s/`). Stops the gateway for the copy, then starts it again:

  ```bash
  scripts/gateway-db.sh backup atlas-pre-upgrade.tar
  # real-Ceph manifest: NAMESPACE=rook-ceph DEPLOY=atlas-gateway-ceph scripts/gateway-db.sh ...
  ```

  On a host deployed with `deploy-remote.sh`, run it there from `~/.deployment/atlas`, and keep the
  file outside that directory (the next deploy deletes what it does not know).
- **Postgres**: `pg_dump --format=custom --file atlas-pre-upgrade.dump "$ATLAS_DATABASE_URL"`.
  Use a `pg_dump`/`pg_restore` of your server's major version: a dump from a newer client may not
  restore into an older server. The gateway images carry version 18 ([HA.md](HA.md#pg_dump-in-the-images)),
  which also matters for restoring a self-state backup.

The optional self-state backup (`ATLAS_STATE_BACKUP_*`) also works if one of its objects predates
the upgrade: for SQLite, save it as `atlas.db` and wrap it with `tar -cf backup.tar atlas.db`.

### Roll back: Helm, SQLite

```bash
helm history atlas
helm rollback atlas <revision>                       # the old pod crash-loops until the restore
scripts/gateway-db.sh restore atlas-pre-upgrade.tar  # leaves the gateway stopped
kubectl -n zyvor-system scale deploy atlas-gateway --replicas=1
```

The restore keeps the replaced database on the volume under `replaced-<time>/`.

### Roll back: Postgres

Stop the gateway (`kubectl -n zyvor-system scale deploy atlas-gateway --replicas=0`), drop and
recreate the Atlas database, **empty** and with the same owner (restoring over the upgraded one
would leave the newer tables behind), run
`pg_restore --no-owner --exit-on-error -d "$ATLAS_DATABASE_URL" atlas-pre-upgrade.dump` as the
Atlas database user, then `helm rollback` and scale back to the old replica count. With several
replicas, stop all of them first: any old-build pod that restarts after the upgrade fails the same
way.

### Roll back: `deploy-remote.sh` / `deploy-ceph-gateway-remote.sh` hosts

Both build one tag (`:dev`, `:ceph`), so `kubectl rollout undo` runs the **new** image again;
`deploy-remote.sh --rollback` therefore refuses. Instead: on the host,
`scripts/gateway-db.sh restore <backup>` (skip if the migration numbers match), then check out the
previous revision locally and run the same deploy script from it.

## Standard procedures
- **Rolling upgrade**: back up the database ([above](#before-every-upgrade-back-up)) → `GET /upgrade/preflight` → if `ready:false`, `POST /maintenance {paused:true}`
  and let jobs drain → `scripts/deploy-remote.sh <host> <user>` (auto-gates + rollout-restarts) →
  `POST /maintenance {paused:false}`. Bad upgrade → [Rolling back the gateway](#rolling-back-the-gateway).
- **Backend maintenance**: `POST /backends/{id}/cordon` → drain → do the work → `/uncordon`.
- **Leaked credential**: `POST /auth/tokens/{jti}/revoke` (find the jti via the issue response or audit).
- **Stalled migration**: alert fires on `CDC replication error` → `POST …/cdc/restart` (or wait for the
  reconciler's bounded auto-restart).
- **Wedged job blocking the queue**: `GET /jobs?state=running` to spot a job stuck well past its
  expected duration → `POST /jobs/{id}/cancel` to free the worker immediately instead of waiting out
  `ATLAS_JOB_TIMEOUT_SECS` (or restarting the pod, which only re-dispatches the same job if the
  underlying condition — e.g. a degraded pool — hasn't cleared).
