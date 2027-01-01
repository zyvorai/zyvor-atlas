<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Changelog

All notable changes to Atlas will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/). Versions
before `0.2.0` were not tracked here — see `git log` for that history.

## [Unreleased]

### Added (ask your data)

- `POST /ai/ask` and an **Ask your data** panel on the Ops Advisor page: plain-language questions answered over
  volumes, clusters, pools, OSDs, alerts and GPU telemetry by the configured OpenAI-compatible provider. Read-only,
  operator role, tenant-confined, and off unless `ATLAS_AI_ASK_ENABLED` and `ATLAS_AI_BASE_URL`/`ATLAS_AI_MODEL`
  are set. Tested against a mock endpoint only. See `docs/AI_ADVISOR.md`.
- Calls to the AI provider no longer follow HTTP redirects.
- Helm chart: `nim.enabled` (off by default) runs an NVIDIA NIM on a GPU node over HTTPS and points the gateway at
  it; the image, model and Secrets are yours to supply. `ATLAS_AI_CA_CERT` trusts a private CA for the AI provider.
  Not run on a GPU or against a real NIM. See `docs/AI_ADVISOR.md`.

### Added (native S3: SSE-S3 keys in HashiCorp Vault Transit)

- `--sse-s3-vault-address`, `-key`, `-token-file`, `-ca-file` and `-mount` (chart: `s3.sse.s3.vault`), off by default,
  instead of `--sse-s3-key-file`. HTTPS only (plain HTTP to loopback), and writes are refused while Vault cannot be
  used (`503`). Objects written under a local key file cannot be read through Vault, or the reverse.
  Tested against a fake Vault only. See `docs/NATIVE_S3_SSE.md`.

### Added (native S3: Prometheus metrics)

- `atlas-native-s3 --metrics-listen <address>` (chart: `s3.metrics.enabled`) serves `/metrics` on its own
  listener: requests, latency, body bytes, direct-I/O fallbacks, lifecycle passes, event notifications and lost
  audit records. Off by default; plain HTTP without authentication. See `docs/NATIVE_S3.md`.

### Added (native S3: conditional deletes and bucket tagging)

- `If-Match` on `DeleteObject` and `ETag` in `DeleteObjects` entries (`501` before), atomic against
  concurrent writers through the cluster's compare-and-delete. With a `versionId`, or on a directory
  marker, they stay `501`. Comparing an ETag under a policy also needs `s3:GetObject`.
- `PutBucketTagging`, `GetBucketTagging` and `DeleteBucketTagging` (up to 50 tags), with the new policy
  actions `s3:GetBucketTagging` and `s3:PutBucketTagging` (set and remove). **Check existing policies:**
  `s3:*`, `s3:Get*` and `s3:Put*` patterns now match them.

### Fixed (native S3: versions in the audit log and on multipart completions)

- Audit records now name the version: `version_id`, `delete_marker` and `copy_source_version_id`
  (and per key in `DeleteObjects`), so a permanent removal can be told from an ordinary delete.
  New fields only.
- `CompleteMultipartUpload` sends `x-amz-version-id` in versioned buckets. There it now answers only
  once the object is assembled (no keep-alive; errors get their HTTP status): large completions may
  need a longer client read timeout.

### Added (native S3: default bucket encryption)

- `PutBucketEncryption`, `GetBucketEncryption` and `DeleteBucketEncryption` with SSE-S3 (`AES256`); SSE-KMS stays
  `501`. New policy actions `s3:GetEncryptionConfiguration` and `s3:PutEncryptionConfiguration` (set and remove);
  `s3:*` and `s3:Put*` patterns match the latter. See `docs/NATIVE_S3_SSE.md`.
- **Upgrade every gateway replica before setting a default:** older gateways ignore it and store plaintext.

### Added (atlas-native chart: S3 gateway encryption, lifecycle, policies, audit log)

- `s3.sse`, `s3.lifecycle`, `s3.iam`, `s3.sts` and `s3.auditLog`, all off by default; keys and policies come
  from existing Secrets. They need a gateway image newer than 0.13.7. Render-checked only, not run on a cluster.

### Added (native S3: policy actions for versions, Object Lock and lifecycle)

- `--iam-file` policies can now allow what they refused before: versions (`s3:GetObjectVersion`,
  `s3:DeleteObjectVersion`, the `...VersionTagging` actions, `s3:ListBucketVersions`), bucket versioning,
  Object Lock configuration, legal hold and lifecycle. See `docs/NATIVE_S3_ACCESS.md`.
- **Check existing policies:** patterns such as `s3:*`, `s3:Get*` or `s3:Put*` now match these actions.
- Stricter than AWS: a `Deny` on the unversioned action also covers versions, and a `Deny` on deleting
  (or on setting retention) bars changing the bucket's lifecycle (or Object Lock configuration).

### Added (native S3: lifecycle in versioned buckets)

- `NoncurrentVersionExpiration` (with `NewerNoncurrentVersions`) and `ExpiredObjectDeleteMarker` are accepted
  instead of `501`. `Expiration` now applies to buckets with versioning enabled, where it adds a delete marker and
  destroys nothing. A stored `Expiration` rule in such a bucket, skipped until now, takes effect on upgrade.
  With versioning suspended, current objects are still not expired. See `docs/NATIVE_S3.md`, "Lifecycle".

### Fixed (native S3: RDMA uploads stored empty objects)

- A `PutObject` or `UploadPart` carrying `x-amz-rdma-token` (an empty body; the data was to move over RDMA) was
  stored as an empty object or part, replacing any object at the key, unless it also carried a checksum of the
  data. It is now refused (`501`, `x-amz-rdma-reply: 501`) and nothing is stored. A `GetObject` with a token is served over HTTP and marked the same way.

### Added (native S3: transport-independent half of S3 over RDMA)

- Negotiation, a transfer trait, and GET, ranged GET and checksummed PUT over it. **There is no RDMA transport**, so
  the gateway always declines; only the tests' in-memory fake moves data. See `docs/NATIVE_S3.md`.

### Added (S3 gateway direct reads and writes)

- `atlas-native-s3 --direct-reads`, `--direct-writes` and `--rdma` (a `rdma` cargo feature), off by
  default, so object data can move between the gateway and the data nodes without passing through
  the metadata leader. Chart: `s3.directReads`, `s3.directWrites`, `s3.rdma`, `s3.dataNodeTls`,
  `node.rdma` and `grantKey`. See `docs/NATIVE_S3.md`.
- Direct commits sample no entropy, so ransomware assessment sees less of what is written this way.
- Not measured, not run on a cluster, and not tried on RDMA hardware.

### Added (S3 gateway: bucket versioning and Object Lock)
- `PutBucketVersioning`, `ListObjectVersions`, delete markers and `versionId`; Object Lock default retention
  (`COMPLIANCE` only) and legal hold. Versioning is off by default. See `docs/NATIVE_S3.md`.
- In a versioned bucket a retained object's key can be written again or delete-marked; the locked version stays
  and cannot be removed. Any key that may write the bucket can enable versioning and set default retention.
- On unversioned buckets, a `versionId` other than `null` is now `404 NoSuchVersion` (it was ignored, so a
  delete removed the current object), and Object Lock headers are now refused.
- Mounts and NFS are not versioned. Upgrade every gateway replica before enabling versioning, and do not roll back.

### Added (S3 gateway benchmark)

- `scripts/s3bench.py` measures the S3 gateway's PUT and GET throughput, latency and CPU seconds per GiB on a
  throwaway local cluster, and compares gateway argument sets side by side (`docs/NATIVE_HWBENCH.md`). Its
  results from one shared host are not performance claims.

### Added (atlas-native S3 event notifications)

- The S3 gateway can POST signed S3-style event records to webhooks when objects are created or
  removed through S3 (`--notifications-file`, chart `s3.notifications.existingSecret`; off by
  default). Destinations come only from that file. Delivery is best effort: queued events are lost
  on a crash. See `docs/NATIVE_S3.md`.

### Added (S3 lifecycle rules)

- The atlas-native S3 gateway takes `Put`/`Get`/`DeleteBucketLifecycle`: expiry by age or date with
  prefix, tag and size filters, and aborting incomplete multipart uploads. Current objects only;
  transitions are refused.
- The pass that applies the rules is **off by default** (`--lifecycle-interval-secs`, with
  `--lifecycle-dry-run`). It never removes retention-locked objects.
- New metadata command `UnlinkIf` (`POST /v1/fs/{fs}/unlink-if`, capability bit 256). Upgrade every
  metadata node before enabling the pass. As with other new commands, a metadata log that holds one
  cannot be replayed by an older release.

### Added (S3 gateway: server-side encryption)

- SSE-S3 (`--sse-s3-key-file`) and SSE-C (`--sse-c`, over the gateway's own TLS only), both off by default:
  [`docs/NATIVE_S3_SSE.md`](docs/NATIVE_S3_SSE.md). Encrypted objects are ciphertext to FUSE and NFS clients. Upgrade
  every gateway replica before turning either on: an older gateway serves the ciphertext.
- A write that asks for encryption the gateway does not offer is now refused (`501`); it was stored in the clear.

### Added (atlas-native S3: policies, temporary credentials, audit log)

- `atlas-native-s3 --iam-file` sets IAM-style policies per access key and per bucket. They only
  narrow the existing grants; without the flag nothing changes. See `docs/NATIVE_S3_ACCESS.md`.
- `AssumeRoleWithWebIdentity` at `POST /` exchanges an OIDC token for temporary credentials
  (`oidc` in the IAM file, `--sts-key-file`).
- `--audit-log` writes one JSON record per request.
- Not in the Helm chart yet. Tested in-process only; not against a real identity provider or an AWS
  SDK.

### Fixed (volume names, expand auditing, snapshot images)

- Discovery no longer renames an RBD volume to its image name: the name it was created under is kept.
- Expanding a PVC-backed volume is now audited (`volume.expand.requested`).
- The `csi-snap-<uuid>` images behind CSI snapshots are no longer listed as volumes.
- A volume whose PVC is bound stays `bound` through discovery instead of turning `available`.
- Deleting, rolling back, shrinking or migrating a block image that backs a PVC or a `VolumeSnapshot` is refused
  (`409`); these used to run on the image directly.

### Added (import backups from an external target)

- `POST /api/atlas/v1/backup-targets/{id}/import`, `atlasctl import-backups` and **Buckets > Import
  backups** recreate the records of the data backups in an external target, so they can be restored
  after the Atlas database is lost. Existing records are never changed. Backup manifests now also
  record the tenant and the volume's name, size and storage class. `manifest` mode backups cannot be
  imported. No migration. See `docs/API.md`.
- A `data` restore no longer needs the source snapshot or volume. `POST /restore-jobs` accepts
  `namespace` and `size_bytes`; `atlasctl restore-backup` no longer sends `mode` unless given.
- Not compiled or run, and not tried against a real bucket or cluster.
### Changed (the I/O agent measures the host by default) - behaviour change

- `deploy/k8s/atlas-io-agent.yaml`, the `Dockerfile.io` image and the `atlas-io-agent` binary ran in
  fake mode, so an install showed synthetic latency as measured. All three now default to live. The
  DaemonSet therefore needs uid 0, `CAP_BPF` + `CAP_PERFMON`, an Unconfined seccomp profile and the
  host tracefs. Re-apply the manifest to change an existing install.
- `deploy/k8s/atlas-io-agent-live.yaml` is removed; it is now `atlas-io-agent.yaml`.
- `--mode fake` must be asked for, and an unknown mode is refused instead of being read as fake.
- A live agent that could not attach answers 503 on its measurement routes (MCP tools say
  `unavailable`) and drops `atlas_io_risk_level`, instead of reporting empty results as healthy.
  Needs an agent image built from this release. Not compiled or run.
### Fixed (RBD volume usage with snapshots, and after a failed measurement)

- Usage of an RBD image with snapshots was taken from a single `rbd du` row, which counts only what was written since one snapshot, so "volume full" alerts under-reported or cleared. Such images are now measured with `rbd diff --whole-object` (one extra command per image with snapshots). Snapshot-only data is not counted.
- A discovery pass whose `rbd du` failed overwrote `used_bytes` with null; it now keeps the last measured value. Not compiled or run.
### Fixed (OSD replacement and snapshot hooks, from a pre-first-run audit) - behaviour change

- OSD replacement: `mark_out` is refused while Ceph reports full, nearfull, backfillfull or `PG_AVAILABILITY` checks; a stray OSD or an empty OSD tree no longer reads as purged; Ceph calls have timeouts; a step runs on its own task so a disconnect cannot interrupt it unrecorded; `verify` compares the same host name it recorded; with a real driver, a missing Kubernetes connection or CephCluster is refused.
- Snapshot hooks: a post hook that keeps failing is no longer abandoned after 30 attempts; a pre hook that timed out gets a second, later post hook; audit writes cannot delay a thaw; the documented `fsfreeze` post hook no longer fails on an unfrozen filesystem.
- Not compiled, not tested, not run against a cluster.
### Fixed (group snapshots with an old csi-snapshotter)

- With `GROUP_SNAPSHOTS=auto`, snapshot setup now creates no group CRDs or classes, and warns, while a Ceph CSI provisioner runs a `csi-snapshotter` older than v8.4 or of unreadable version. `docs/SNAPSHOTS.md` lists the matching versions and the Rook upgrade. Not yet run against a cluster.
- Lab manifests: resource limits for the single-node RGW and a `CephObjectStoreUser` for Atlas's state backup, with steps in `deploy/rook-ceph-lab/single-node/README.md`. Not applied.

### Changed (group snapshot setup is opt-in)

- Snapshot setup no longer installs the VolumeGroupSnapshot CRDs or classes unless asked
  (`snapshots.setup.groupSnapshots=true`, or `GROUP_SNAPSHOTS=auto`). Installing them led Rook to
  switch on group snapshots in a CSI sidecar too old for them, which stopped all snapshots.
  Clusters that already have the CRDs are not changed: see `docs/SNAPSHOTS.md`.

### Added (alerts for volume group snapshot schedules)

- A volume group snapshot schedule raises the same critical alert as other schedules when a run could not be started, and a warning when it has had no ready snapshot for two intervals plus 15 minutes (migration 0059). Not compiled or run.

### Fixed (console snapshot delete always forced)

- **Snapshots** > Delete and Delete selected sent `?force=true`: operators were refused with `403`, and admins silently deleted snapshots that had clones. Both now delete without force and show the gateway's reason; an admin refused because of dependent volumes is asked separately whether to force.

### Fixed (multi-replica blockers) - behaviour change

- Postgres connections can use TLS (rustls). Without `sslmode` in the URL the gateway now uses TLS whenever the server offers it; `require`, `verify-ca` and `verify-full` now work. The DataBridge MySQL source connector gains TLS the same way, following the source's `tls_mode`. Helm: `database.caSecretName` for a private CA. `doctor` `production_database` is `ok` with `verify-ca` or `verify-full`.
- SSO login state is stored in the database (migration 0052) instead of pod memory, so the callback may reach any replica. `doctor` no longer warns about SSO with several replicas. The migration means rolling back needs the pre-upgrade database backup (`docs/DAY2.md`).
- `Dockerfile` and `Dockerfile.ceph` install `pg_dump` 18 (build arg `POSTGRES_CLIENT_MAJOR`) from the PostgreSQL apt repository, so the state backup can work with Postgres.
- Not verified against a TLS Postgres, a real identity provider, separate pods, or a built image.

### Added (KV cache scheduled cleanup and hard limit)

- KV-cache locations can opt in to scheduled cleanup (`auto_cleanup`, off by default), with the existing prefix checks, the 1000-object cap per run and audit records. Migration 0054.
- `/api/atlas/v1/kv-cache/{id}/hard-limit` sets, reads and removes the Ceph RGW quota of the location's whole bucket. There is no per-prefix limit. Not yet run against a real RGW. See `docs/AI_INFERENCE.md`.

### Added (incremental backups)

- Backups and backup schedules accept `mode: "incremental"`, which uploads only what changed since
  the previous data backup. Retention never deletes a backup that a kept incremental depends on.

### Fixed (day-2 gaps)

- The console's Cluster page no longer requests `/native/health` (a 404) when the atlas-native
  backend is off. `GET /backends/summary` rows now carry `driver_loaded`.
- The Kubernetes manifests set `ATLAS_IO_AGENT_URL`, without which Fast storage and Observatory
  always read "Unavailable". The Helm chart has a new `ioAgent.url` value (empty by default). The
  agent itself is still applied separately (`deploy/k8s/atlas-io-agent.yaml`).
- A snapshot schedule no longer deletes the newest ready snapshot before its replacement is ready
  (`keep=1`). Only ready snapshots count towards `keep`.
- A failed Atlas state backup raises an alert, resolved by the next successful one; before, it was
  only logged.
- The day-2 guide no longer says Postgres URLs are refused.

### Added (console: actions that were API-only)

- Cancel a queued or running job (Jobs, admin). List revoked tokens and revoke a token (Users and
  tokens). Add and remove storage backends, and run discovery on the chosen backend instead of
  always `bkd_ceph_lab`. A Ransomware protection page assesses native filesystem volumes, takes
  locked snapshots, locks snapshots, and requests and confirms two-admin unlocks.

### Added (volume-full alerts)

- A volume at 85% of its size raises a warning alert, at 95% a critical one. The alert clears when
  the volume recovers or is deleted. Nothing is expanded automatically. Volumes without a size
  limit (native filesystems, ZFS datasets) are not evaluated.
- Volume usage of external Ceph, NFS, ZFS, SAN, cloud block, Longhorn and WEKA backends is now
  refreshed periodically (every monitor interval, at least 5 minutes); before, only at startup or
  on request.

### Added (support bundle)

- `GET /api/atlas/v1/support-bundle` (admin) and `atlasctl support-bundle [--output FILE]` collect
  versions, install checks, component health, recent failed jobs, open alerts and a settings
  summary into one JSON document with secrets redacted. Review it before sending it.

### Added (external backup targets)

- `POST /backup-targets` registers an existing bucket on an S3-compatible service outside the
  cluster, so losing the Ceph cluster no longer takes the backups with it. Manual backups,
  schedules, restore, delete and pruning work with it, and the console has a form for it. The
  credentials stay in a Kubernetes Secret. TLS is required unless explicitly allowed. Unregistering
  never deletes the external bucket or its objects. Migration `0056`. See `docs/API.md`.

### Fixed (S3 errors could include signed URLs)

- Errors from the S3 client no longer include the presigned request URL, and the access key id is
  masked in server error bodies.

### Added (application-consistent recovery points)

- Opt-in pre/post snapshot hooks: `application_consistent: true` on `POST /app-recovery-points` runs the commands an administrator configured for the namespace (`ATLAS_APP_HOOKS_FILE`) in the application's pods. Requests cannot supply commands. Timeouts are bounded, post hooks run after failures and gateway restarts, a failed hook fails the point, and each execution is audited. Pod exec RBAC is off by default and per namespace (Helm `appRecovery.hooks`, or `deploy/k8s/atlas-app-recovery-hooks-rbac.yaml`). Migration `0057`. Not yet run against a cluster.
- `DELETE /app-recovery-points/{id}` (admin) removes a point and its snapshots. Re-apply the application recovery RBAC: it now needs `delete` on `volumesnapshotcontents`.
- `atlasctl recovery-points`, `recovery-point`, `recovery-point-create`, `recovery-point-restore` and `recovery-point-delete`.

### Added (guided failed-disk replacement)

- A staged, resumable OSD replacement for host-based Rook clusters: API (`/osd-replacements`),
  `atlasctl osd-replace-*` and a **Replace a disk** console page (admin). Each step re-asks Ceph
  (`ok-to-stop`, `safe-to-destroy`), destructive steps need a typed confirmation, one replacement
  runs at a time, and each step is audited. Atlas never wipes a device. See
  `docs/OSD_REPLACEMENT.md`.

### Changed (backups now copy data by default)

- New backups and backup schedules default to `data` mode, which exports the volume to the
  bucket. `manifest` mode copies no data and must now be chosen. Data backups take longer and use
  more bucket space. Filesystem volumes support `manifest` only, and say so instead of accepting
  a data backup. An unknown mode is now refused. **Existing schedules keep their stored mode**:
  recreate any `manifest` schedule you rely on.

### Fixed (schedules could fail without anyone being told)

- A schedule that cannot start a run raises an alert and an audit record. A schedule with no
  successful backup or snapshot for two intervals (plus 15 minutes) raises an overdue alert.

### Fixed (backup pruning could delete the last good backup)

- Scheduled pruning kept `keep - 1` backups, so `keep=1` queued deletion of the backup just taken.
  Manual `POST /backup-jobs` with `keep` counted the still-pending new backup, so it could delete
  every good copy before the new one had succeeded. Both now keep the newest `keep` successful
  backups; pending and failed ones do not count.

### Added (volume group snapshots) - behaviour change

- `/api/atlas/v1/kubernetes/volume-group-snapshots` creates, reads and deletes Kubernetes `VolumeGroupSnapshot`s (one snapshot of every PVC a label selector matches), and `.../volume-group-snapshot-classes` lists the classes. The gateway ClusterRole gains the matching `groupsnapshot.storage.k8s.io` rules.
- The snapshot setup now vendors external-snapshotter v8.7.0 (was v8.2.0), and creates the VolumeGroupSnapshot CRDs and the classes `zyvor-rbd-groupsnapclass` / `zyvor-cephfs-groupsnapclass` where missing. Existing CRDs and controllers are still not upgraded. The Ceph side needs `snapshotPolicy: volumeGroupSnapshot` in Rook. `snapshots.setup.groupSnapshots=false` turns it off. See `docs/SNAPSHOTS.md`.
- Tested against stand-ins only; not yet run against a real cluster or Ceph.
### Added (production profile)

- Helm `values-production.yaml`, with `podAntiAffinity`, `podDisruptionBudget`, `rollingUpdate`, `service.sessionAffinity`, `oidc.tenantClaim` and `deploymentProfile`. The chart now refuses `replicaCount` above 1 with SQLite.
- `doctor` checks for unsafe production settings, enabled by `ATLAS_DEPLOYMENT_PROFILE=production`.
- `docs/QUALIFICATION.md` and `scripts/qualify-multinode.sh`. Not run on a real HA Postgres, identity provider or multi-node cluster.
### Added (KV-cache tier management)

- Register a bucket prefix as a KV-cache location (`/api/atlas/v1/kv-cache`, `atlasctl kv-cache-*`, **Buckets → KV cache**; migration 0050): usage, a size target and retention, and manual cleanup that is a dry run unless asked to apply. Hit rate is read from vLLM's external prefix-cache counters when a platform admin configures them. Unit and integration tested over a fake S3 server; not run against RGW, LMCache or vLLM (`docs/AI_INFERENCE.md`).

### Fixed (object keys decoded twice)

- Bucket listings URL-decoded keys a second time, so a key containing a literal `%XX` was listed under another name, and deleting or pruning it addressed that other name.
### Fixed (gateway depooled or refused under node load)

- `/readyz` returns 503 only when the database cannot be read. A slow or unreachable backend driver (`ceph status` timing out on a busy node) now answers 200 `"status":"degraded"` instead of removing the only replica from its Service.
- The gateway (chart and `deploy/k8s`) requests 500m/256Mi (limits 2 CPU/1Gi), has a PriorityClass, a startupProbe and longer probe timeouts.

### Fixed (volume with a Pending claim missing from the Volumes page)

- A claim-backed volume is recorded as `creating` as soon as its PVC exists, is no longer pruned by discovery while unbound, shows the Kubernetes event as its reason, and becomes `bound` when the claim does. The gateway's ClusterRole now also gets and lists `events`.
### Fixed (Clone and Restore on the Snapshots page)

- The dialogs no longer send the namespace `rook-ceph` by default, which the gateway refused for a claim in any other namespace. The new volume takes the source volume's namespace; a namespace field appears only when the source has none. The dialog says that the source volume is not changed.


### Added (Terraform provider)

- `clients/terraform`: a Terraform provider with `atlas_volume`, `atlas_snapshot`, `atlas_bucket` and `atlas_snapshot_schedule` resources and an `atlas_pools` data source. It is not published to a registry and has not been run against a live gateway.
- The Go client (`clients/go`) covers pools, buckets, protection schedules and confirmed volume delete.


### Added (LMCache storage smoke test)

- `deploy/native/lmcache-smoke.py` checks LMCache's `fs` or `s3` L2 adapter against an Atlas mount or the native S3 gateway by running LMCache's own `lmcache bench l2`, and fails on partial stores, lookups or loads that the tool itself exits 0 for. No GPU or model needed. Tested against a stand-in executable only; not yet run with a real LMCache, and no speed-up is claimed (`docs/AI_STORAGE_RECIPES.md`).
### Added (hardware benchmark harness, not yet run)

- `scripts/hwbench.py` (`docs/NATIVE_HWBENCH.md`) runs fio, `deploy/native/bench.sh` (file, aligned and io_uring backends), TCP versus RDMA over `atlas-native-mount`, and NVIDIA's `gdsio`, and writes one report. It refuses when hardware is missing and writes to a block device only with `--device`, `--write-device` and a typed confirmation. It has never been run on NVMe, RDMA or GPU hardware; there are no results.


### Fixed (gateway could not list VolumeSnapshotClasses)

- The gateway's ClusterRole (chart and `deploy/k8s/atlas-gateway.yaml`) granted `volumesnapshotclasses` under `storage.k8s.io`; the group is `snapshot.storage.k8s.io`.

### Added (snapshot support comes with the install) - behaviour change

- The `atlas` and `atlas-native` charts and `scripts/deploy-ceph-gateway-remote.sh` create whatever is missing for Kubernetes `VolumeSnapshot`: the CRDs and snapshot-controller (external-snapshotter v8.2.0, vendored), and the classes `zyvor-rbd-snapclass`, `zyvor-cephfs-snapclass` and `atlas-native-fs`. Existing objects are not changed, uninstall removes none of them, and what Atlas cannot provide (Rook's csi-snapshotter sidecar, KubeVirt) is reported. See `docs/SNAPSHOTS.md`.
- The charts run this as a pre-install/pre-upgrade Job, so installing needs rights to create CRDs and cluster RBAC, and pulls `docker.io/alpine/kubectl`. Turn it off with `snapshots.setup.enabled=false` (`csi.snapshots.setup.enabled=false` for atlas-native).
- `atlas-native`: `csi.snapshots.enabled` now defaults to `true`.
- `deploy/rook-ceph-lab/up.sh` uses the same script; `SNAPSHOTTER_VERSION` is gone.


### Added (install checks in doctor)

- `doctor` reports a missing default RBD pool, object store, bucket or volume StorageClass or VolumeSnapshotClass, disabled pool mirroring and an unusable state-backup target, each with a status, reason and fix. The gateway logs them at startup without failing it.
- `GET /api/atlas/v1/doctor` (platform operator) returns the checks when authentication is on; `atlasctl doctor` with a token uses it.
### Added (block-volume ransomware assessment)

- `GET /volumes/{id}/ransomware/block?from=&to=` (admin, read-only) samples the extents changed between two Ceph RBD snapshots within byte and time limits, and scores entropy and change volume. It reports `partial` when not everything was examined, never takes action, and cannot tell encryption from compression (`docs/WORM.md`). Not yet run against a real cluster.


### Changed (atlas-native: data spreads over all data nodes) - behaviour change, not built or tested

- `metadata.spread_placement` is now on unless set to `false`, so new data no longer keeps landing on the same nodes. Nodes are weighed by the room they report; configured `free_bytes` is used when one cannot tell or `rebalance_threshold_percent` is set. Existing data does not move.

### Added (atlas-native: near-full and full limits) - not built or tested

- `ATLAS_NATIVE_NEARFULL_PERCENT` and `ATLAS_NATIVE_FULL_PERCENT` on metadata nodes: a near-full data node is used last, a full one gets no new data and a write that needs it fails for lack of space. Off by default. Data nodes now report their size with their free space; upgrade them first. Details: [`NATIVE_METADATA.md`](docs/NATIVE_METADATA.md#near-full-and-full-limits-opt-in).
- Design only, not implemented: [`NATIVE_NODE_LIFECYCLE.md`](docs/NATIVE_NODE_LIFECYCLE.md) (add, drain and remove data nodes at run time).

### Added (agent workspaces: review and publish)

- A filesystem workspace can be submitted (`POST /workspaces/{id}/submit`, MCP `submit_workspace`), which seals it with a snapshot. Someone who is neither the submitter nor the owner approves or rejects it, and publish clones the approved snapshot into a new filesystem; the source is never written. New routes under `/submissions` and the MCP read tool `get_submission`; there is no MCP approve, reject or publish.
- A submitted or approved workspace is not reset and is kept until a review deadline (`ATLAS_WORKSPACE_REVIEW_TTL_SECS`, default 7 days). Migration `0046`: back up the database before upgrading.
- The gateway now lists 58 read-only tools.
### Added (application recovery points)

- `POST /app-recovery-points` backs up a Kubernetes namespace (ServiceAccounts, ConfigMaps, Services, Deployments, StatefulSets, PVCs) with a CSI VolumeSnapshot of each PVC under one name; `GET /app-recovery-points[/{id}]` lists them; `POST /app-recovery-points/{id}/restore` (admin) restores into a namespace that does not exist yet, with workloads scaled to zero unless `start_workloads`. Secrets are never captured. Crash consistent unless hooks are asked for (below), and volumes are snapshotted one by one. Tenant operators need the namespace listed in `ATLAS_TENANT_NAMESPACES`. Audited. Migration `0047`. Needs extra RBAC, off by default: Helm `appRecovery.enabled` or `deploy/k8s/atlas-app-recovery-rbac.yaml`. Not yet run against a cluster. No UI or MCP.






### Fixed (default block pool)

- `ATLAS_CEPH_DEFAULT_RBD_POOL` (Helm: `ceph.defaultRbdPool`) sets the pool used when a request names none, and the console's Block images page opens on it. Before, both assumed `rbd-nvme-prod` and failed on clusters without it.

### Changed (console navigation)

- Menus are Storage, Protect, Migrate, Monitor, Infrastructure and Admin. Buckets moved to Storage; Schedules and Disaster recovery to Protect; Audit log to Admin.
- Renamed pages: Block images, Protection overview, Source databases, Target databases, Live performance, Ceph metrics, Advisor, Cluster topology, Disk setup, Storage backends, All clusters, Users and tokens, API reference. Menu search and the command palette also match the old names. Page addresses are unchanged.
- Page headings no longer repeat the section name under the breadcrumb.

## [0.13.7] — 2026-12-17

### Added (atlasctl: volume-group members)

- `atlasctl volume-group-add-member <id> <volume_id>` and `volume-group-remove-member <id> <volume_id>` call the member routes added in 0.13.6.

## [0.13.6] — 2026-12-17

### Added (consistency groups: add and remove members)

- `POST /volume-groups/{id}/members` `{ volume_id }` and `DELETE /volume-groups/{id}/members/{volume_id}` (admin only, audited as `volume_group.member.add` / `.remove`) change a group's members after creation; the console's group drawer gets an Add member select and a per-member Remove with confirmation. Create's rules apply (direct RBD image, one group per volume). Changes are refused with 409 while the group has snapshots, and the last member cannot be removed. Not in `atlasctl` or MCP yet.

### Added (console users can be created in a tenant)

- `POST /auth/users` validates the optional `tenant_id` (1-64 of `[A-Za-z0-9._-]`, else 400; default `global` unchanged), and the Access page's Create user form has an optional Tenant field with a Tenant column in the users table, so a tenant-confined console session can be created and the tenant views tried in a browser. Role limits and tenant confinement are unchanged; `admin` stays cross-tenant. No default or seeded users.

### Documentation (who may scrape `/metrics`)

- `docs/API.md` and `deploy/observability/README.md` now state that `GET /metrics` takes only an operator-or-higher platform token (role `operator`/`admin`, `tenant_id` `global`) or the bootstrap admin token; viewer, tenant-confined and MCP-scoped tokens get 403. They show how to mint a scrape token with `POST /auth/tokens` (`subject`, `role`, `tenant_id`, `ttl_secs`). The shipped scrape job is unchanged.

### Fixed (gRPC pools and metrics, Ops Advisor and incidents leaked fleet data) - behaviour change

- gRPC `ListPools` returns a tenant-confined caller only the pools of the clusters that hold its volumes (the `GET /pools` rule), and `GetMetricsSummary` returns its own counts with capacity, pool, I/O and recovery figures at 0 (the `GET /metrics/summary` rule). Admins and the platform `global` tenant are unchanged. The gRPC alert, job, schedule, bucket and tenant lists were already confined; the note in `docs/API.md` saying otherwise was stale.
- `POST /ai/advisor` and `GET /ai/incidents` (and the MCP tools `ops_advisor` and `list_incidents`) assessed a tenant operator on fleet figures: capacity, days-to-full, Ceph recovery, NVMe and sizing findings, the atlas-io host analysis, every tenant's failed-job count, and the shared-infrastructure alerts (which name clusters). A tenant-confined operator is now assessed only on its own open alerts (those about its volumes, snapshots, buckets and jobs), its own failed jobs and its own counts; the infrastructure inputs are zero or empty, so the risk score reflects only what it owns. Platform operators and admins get the full assessment as before. `POST /ai/what-if` still reads fleet capacity figures (not changed here).

### Fixed (infrastructure reads were open to every signed-in token) - behaviour change

A read-only audit found routes that took no actor, or checked a role but not the tenant, so a tenant viewer or operator could read platform infrastructure. They now follow the same rule as `GET /fleet`, `GET /clusters`, `GET /backends`:

- **Platform operators only (403 to a tenant-confined token):** `GET /ceph/status`, `/ceph/osd-tree`, `/ceph/rook-status`, `/osds/ok-to-stop`, `/ceph/devices`, `/ceph/nvme`, `/ceph/nvmeof` (including its `namespace` override), `/ceph/osd-objectstore`, `/ceph/sizing`, `/ceph/pools`, `/ceph/filesystems`, `/ceph/object-stores`, `/ceph/nodes/{node}/devices`, `/dr/pools/{pool}/mirroring`, `/zfs/devices`, `/macos/devices`, `/macos/snapshots`, `/storage-classes`, `/capacity/forecast`, `/upgrade/preflight`, `/io/ai`, `/io/gpu`, `/ai/anomalies`, `/native/reduction`, and the Prometheus `GET /metrics` (the shipped scrape job uses the bootstrap admin token, so it is unaffected; a viewer or tenant token can no longer scrape).
- **Platform tokens of any role (403 to a tenant-confined token):** `GET /ceph/df`, `/ceph/osd-df`, `/ceph/health-rollup`, `/nodes`, `/osds`, `/metrics/ceph`, `/io/heatmap`, `/native/health` (the dashboards and header read them).
- **Confined instead of denied, so the Overview still renders:** `GET /pools` returns only the pools of clusters that hold the caller's volumes. `GET /metrics/summary` returns the tenant's own volume, snapshot, bucket and backup counts (capacity, pool, I/O and recovery figures read as 0), `/metrics/history` is `[]` and `/metrics/forecast` is the no-data shape.
- **DR:** `GET /dr/peers` and `/dr/readiness` no longer return `bootstrap_secret_ref` below admin, nor the peer `cluster_fsid` to a tenant-confined caller. `GET /dr/status` is unchanged (the peer count is already visible by name through `/dr/peers`).
- `POST /alerts/evaluate` now requires the operator role and tells a tenant-confined caller only its own open-alert count.
- gRPC `ListClusters` returns a tenant-confined caller only the clusters holding its volumes.
- **MCP:** `ceph_status`, `ceph_df`, `ceph_osd_tree`, `ceph_health_rollup`, `osd_ok_to_stop`, `list_osds`, `ceph_nvme`, `ceph_nvmeof`, `ceph_osd_objectstore`, `ceph_sizing`, `io_risk`, `io_ai`, `io_gpu`, `detect_anomalies`, `native_health`, `native_reduction` and `upgrade_preflight` refuse a tenant-bound token. `list_pools`, `metrics_summary` and `metrics_forecast` are confined like their REST routes. `list_pools`, `metrics_summary`, `metrics_forecast` and the infrastructure tools that return fleet-wide data (`io_*`, `detect_anomalies`, `native_*`, `upgrade_preflight`) join the tools a resource-scoped token may not call.
- **Not yet covered:** tenant-facing UI wording for the now-empty panels.

### Fixed (clusters were not tenant-confined) - behaviour change

- `GET /clusters`, `GET /clusters/{id}/health`, `GET /clusters/{id}/capabilities` and the MCP tools `list_clusters` and `cluster_health` returned every cluster to any caller. A tenant-confined caller (a non-admin outside the `global` tenant) now sees only the clusters that hold its volumes, the rule `GET /fleet` uses, and gets 404 / "unknown cluster" for the rest. No new role is required, so viewers keep working; a tenant with no volumes sees an empty cluster list, so its UI cluster cards are empty. `list_clusters` and `cluster_health` are now refused to resource-scoped tokens like the other whole-inventory tools. gRPC `ListClusters` is unchanged.

### Fixed (any signed-in token could list every backend, including its Ceph connection details) - behaviour change

- `GET /backends` took no actor, so a tenant viewer received every backend row with `connection_ref` (monitor hosts, conf and keyring paths, Ceph user). It is now operator-only. A tenant-confined operator gets only the backends that hold its own volumes (enough for the volume filter), and `connection_ref` is returned to admins only.
- `GET /backends/summary` (fleet-wide per-backend volume counts and capacity) and the MCP tool `list_backends` are refused to a tenant-confined actor; `list_backends` is also refused a resource-scoped token like the other whole-inventory lists. Console: a tenant user no longer sees fleet-wide backend capacity on the dashboards.

### Security (Kubernetes PVC/PV lists leaked across tenants) — behaviour change

- `GET /kubernetes/pvcs` and `/kubernetes/pvs` listed every namespace's claims and every PersistentVolume to any signed-in token. They now require the operator role and refuse a tenant-confined token (`403`), like other cluster-wide infrastructure routes. The console's Kubernetes page is already operator-only and does not call them.

### Fixed (RBD image reads were not tenant-confined) - behaviour change

- `GET /rbd-images?pool=` and `GET /rbd-images/{pool}/{image}/snapshots` took no tenant check, so any signed-in tenant could list the images in any pool and read any image's snapshots. A tenant-confined caller now lists only the images of its own volumes and gets `404` for the snapshots of any other image, including one with no volume row; platform (`global`) operators and admins still see everything. Roles are unchanged (viewers may read). The RBD Images page shows only the tenant's own images.

### Added (agents can read the fleet)

- MCP tool `list_fleet` (the `GET /fleet` overview: every cluster with health, capacity, pool, OSD and volume counts and the open alerts that name it) and the `fleet_review` prompt. Operator role like the REST route; a tenant-confined token sees only its own clusters. A resource-scoped token is refused it, like the other whole-inventory lists. The gateway now lists 57 read-only tools.

## [0.13.5] — 2026-12-07

### Fixed (atlasctl reported success for writes that failed) — behaviour change

- A queued write was reported as `queued` with exit 0 even when its job failed at once, for example every PVC volume, snapshot or bucket on a gateway with no Kubernetes cluster. `atlasctl` now follows the job for up to 30 seconds (`--wait-secs` / `ATLAS_WAIT_SECS`, `0` to turn it off) and exits 1 if it fails or is cancelled. A job still unfinished then exits 0 with a notice on stderr. stdout is unchanged. Scripts that queue long jobs may want `--wait-secs 0`.
- `atlasctl --version` is now accepted.
- Docs: which writes the clusterless fake install cannot do, `sudo --preserve-env=ATLAS_TOKEN` for `docker exec`, and the amd64-only image on ARM64 Linux.

### Fixed (atlas-native mounts: appends from several mounts overwrote each other)

- On a mount without `--cache-leases`, an `O_APPEND` write went to the end the kernel remembered, so data another mount had appended since could be overwritten (and appends in flight at the same moment could, with leases too). Appends are now sent to the cluster as appends, which the leader places at the file's end and applies once even when a request is repeated. Limits (older mounts, a cluster not yet upgraded, NFS and SMB clients, very large writes): [`NATIVE_FS.md`](docs/NATIVE_FS.md#appends).
- New node route `POST /v1/fs/{fs}/inodes/{ino}/append` and metadata command. Upgrade every metadata node before the mounts; once an append has committed, do not downgrade a metadata node while its log may hold one.
- Appends no longer use background or direct write-back, and descriptors opened with `O_APPEND` bypass the kernel's page cache (a shared mapping of one needs Linux 6.6).

### Security (gateway: weak previous JWT secret) — breaking

- `ATLAS_JWT_SECRET_PREVIOUS` was not checked at startup, although tokens signed with it are accepted on REST, gRPC and MCP. Set to the development value, a placeholder or a short string, it let anyone who knew or guessed it forge tokens. **Breaking:** with authentication on, the gateway now refuses to start with such a value. Unset it; tokens signed with that secret stop working and their users sign in again. If it was ever set to a weak value on a reachable gateway, review the console users and the audit log as described in [`CONFIGURATION.md`](docs/CONFIGURATION.md#upgrading-from-0134-or-earlier).

### Fixed (atlas-native mounts: attributes and names cached for twice `--ttl-ms`)

- A lookup or `stat` answered from the mount's own cache gave the kernel a whole new TTL, so another client's change could stay unseen for nearly twice `--ttl-ms`. The kernel now keeps a reply only for what is left of the mount's own entry. A `stat` that opens nothing can still be old within the TTL; use `--ttl-ms 0` or `--cache-leases` where it must not be.

### Security (gateway: no unauthenticated network access) — breaking

Up to 0.13.4 the `atlas` and `atlas-ceph` images, run without settings, listened on all interfaces with authentication off: anyone who could reach the port could use the whole API, including creating an admin user. The gateway also had a built-in default admin password. Upgrade steps: [`CONFIGURATION.md`](docs/CONFIGURATION.md#upgrading-from-0134-or-earlier).

- **Breaking:** the gateway refuses to start when a REST, HTTPS or gRPC listener is not on a loopback address and authentication is off. Set `ATLAS_AUTH_REQUIRED=1`, `ATLAS_JWT_SECRET` (32+ bytes) and `ATLAS_ADMIN_PASSWORD` (12+ characters).
- **Breaking:** the images turn authentication on, so they need those two secrets to start.
- **Breaking:** the built-in admin password is gone. With authentication on, `ATLAS_ADMIN_PASSWORD` is required. With it off (loopback only, as `make run`), an unset password lets the console sign the admin in with any password.
- **Breaking:** secrets left at the `REPLACE-WITH...` values of the example Secret are refused, and the Helm chart no longer renders with `authRequired=false`.
- The bootstrap admin was never stored in the database. Console users and tokens created while a gateway was open do survive the upgrade: rotate `ATLAS_JWT_SECRET` and review the users. The gateway logs enabled accounts that were created while authentication was off.

### Fixed (gateway: rolling back an upgrade)

- The documentation recommended `deploy-remote.sh --rollback` and implied `helm rollback` works. After an upgrade that adds a database migration (this release does, over 0.13.4) the older gateway crash-loops with `migration 43 was previously applied but is missing`. Rolling back needs the old build and the database backup taken before the upgrade: [`DAY2.md`](docs/DAY2.md#rolling-back-the-gateway). New `scripts/gateway-db.sh` backs up and restores the SQLite database on Kubernetes.
- **Behaviour change:** `deploy-remote.sh --rollback` now refuses and changes nothing. `kubectl rollout undo` could never restore the previous build there, since every build has the same `:dev` tag. `deploy-ceph-gateway-remote.sh` never had the flag, although the documentation said so.
- The refusal of a newer database now says how to get back. It stays a refusal.

### Fixed (atlas-native-s3: spurious 500 on a write during a leader change)

- A PUT, copy or multipart completion could fail with `500 InternalError` (`filesystem error (errno 2)`) although it had been stored: the answer to its publishing rename was lost, and another request replaced or deleted the key before the retry. The gateway now confirms that its temporary file was consumed and reports success.

### Fixed (atlas-native mounts: stale data after another client's write)

- The mount's read-ahead window survived both an open and a cache-lease recall, so for up to a second a file rewritten through another mount could read as its old bytes, and once it had grown as the old bytes followed by NULs (seen through the NFS gateway with `--cache-leases`). The window is now dropped when the file is opened, when its lease is recalled, and when the file is seen to be longer than a window that ended at its end; with cache leases it is only kept under a lease. Upgrade the mounts and the NFS and SMB gateways.
- Without `--cache-leases`, attributes cached for `--ttl-ms` outlived an open, so a file another mount had grown was read cut at its old length. An open now has the attributes read again, here and in the kernel (one more request per open).
- Over NFSv3, where Ganesha keeps a file open, a rewrite of the same size could be served stale by the gateway's page cache for as long as the file stayed open. Mounts with `--cache-leases` now ask the kernel to drop cached data when the modification time changes (`FUSE_AUTO_INVAL_DATA`), which adds an attribute request to the mount per cached read.

### Fixed (gateway: tenant quotas under concurrency)

- On Postgres, a create or expand finishing while another request was being admitted could be left out of the tenant's usage, so the tenant could exceed its quota. SQLite was not affected.
- A discovery pass could remove a block volume created while the backend was being listed (it then came back owned by `global`, outside its tenant's quota), or restore the earlier size of a volume expanded during the listing.

### Fixed (gateway RBAC for PersistentVolumes)

- The gateway ClusterRole in the Helm chart and `deploy/k8s/atlas-gateway.yaml` did not allow reading PersistentVolumes: `GET /kubernetes/pvs` failed with 502, new PVC-backed volumes did not get their RBD `pool/image` id, and discovery could not match RBD images to PVCs. Re-apply the chart or manifest.

### Fixed (database password in the startup log)

- The gateway logs its configuration at startup, and printed `ATLAS_DATABASE_URL` as set, Postgres password included. The password is now shown as `<redacted>`. If your logs are collected or shared, consider changing the database password.

### Changed (console sign-in)

- The sign-in screen now explains where to find or how to set the administrator credentials (Kubernetes Secret, deploy scripts, `ATLAS_ADMIN_PASSWORD`). It shows no password.

### Fixed (atlas-native data safety)

- Object tiering could delete tiered data around a metadata leader change: a deposed leader's orphan sweep could remove what the new leader had tiered, and an upload that outlived its term could be committed after a newer leader had swept it. The sweep now has a quorum confirm leadership after listing, tiering commits are fenced by term, and each upload has its own object key (`<prefix>g<N>/extents/<extent id>.<upload id>`; keys already recorded stay valid). While metadata replicas run mixed builds, turn tiering passes off.
- The metadata log had no checksum: a record changed on disk was replayed as other data. Records now carry a SHA-256; a log that fails it is refused. Logs without checksums are still read, and earlier builds read the new ones ([`NATIVE_METADATA.md`](docs/NATIVE_METADATA.md#record-checksums)). A finished last line that is invalid and holds no NUL bytes is now an error rather than a torn tail.
- A replaced or wiped data disk could not rejoin (with three data nodes at three replicas, writes then failed for good), and appends to it could take space the catalog still referred to. Such a device now gets no writes until `POST /v1/data-nodes/{node}/devices/{index}/rejoin`; node status gains `awaiting_rejoin`. Upgrade data and metadata nodes.
- A read whose copies could not be reached was reported as a checksum error (HTTP 500, `EIO`, buffered writes dropped). It is now 503 `unavailable`, which clients retry.
- A hung metadata leader held FUSE clients for 45 to 60 s. A client now leaves a node that answers nothing once others lead.
- Reads under cache leases failed with `ENOLCK` when the client's session had expired and its renewal had not noticed yet.
- The S3 gateway now retries removing temporary files it could not remove, including those of abandoned requests. Files left by a killed gateway are still not removed.
- A metadata replica that stopped (shut down, or out of space for its log) while placing a write could report it as `insufficient healthy replicas` although every data node was fine. The write now fails with the replica's own error.

### Fixed (gateway: sign-in follow-ups)

- **Behaviour change:** service tokens minted from a console admin user's sign-in (and tokens minted with those) now end when that user is demoted, disabled or deleted. A password change leaves them. Tokens minted by the bootstrap admin, the bootstrap secret or SSO, and all tokens minted before this release, are unaffected (migration `0045`).
- **Behaviour change:** an `ATLAS_RATE_LIMIT_RPM` that is not a whole number silently turned the limit off; the gateway now refuses to start. Blank is still off.
- The request limit was counted by subject alone, so a service token with subject `admin` spent the console admin's budget. Console sign-ins, service tokens, identity-provider tokens and the bootstrap secret are now counted apart.
- **Behaviour change:** `atlasctl dr-failover` and `volume-group-rollback` always confirmed. Both now need `--yes`.
- The documentation site's `npm run typecheck` failed under TypeScript 7.

### Fixed (gateway: sign-in, sessions and the job engine)

- A console password session now ends when its user is disabled, deleted, given another role or a new password (the bootstrap admin's when `ATLAS_ADMIN_PASSWORD` changes). Tokens issued before this release are not covered: they run out at their expiry, or rotate `ATLAS_JWT_SECRET`.
- Revoked tokens were forgotten after 30 days although a token can live 90; revocations are now kept 91 days.
- `ATLAS_AUTH_REQUIRED=TRUE` (or `Yes`, `on`) left authentication off. It, `ATLAS_DISABLE_HTTP` and `ATLAS_NATIVE_DATA_AUTH` now ignore case, and an unrecognised value turns them on. `ATLAS_RANSOMWARE_AUTOPROTECT` ignores case too.
- `POST /auth/login` is rate limited for failed attempts (`ATLAS_LOGIN_RATE_LIMIT_PER_MIN`, default 10) and failures are audited.
- A second Postgres replica marked the first one's running jobs as failed. Running jobs now send heartbeats (`ATLAS_JOB_LEASE_SECS`), so an interrupted job is reported failed after about a lease instead of at once.
- The maintenance pause was lost on restart and applied to one replica only. It is now stored in the database (migration `0043`).
- `atlasctl delete-volume` always confirmed. Production-class volumes now need `--yes`.
- The console no longer asks to "paste a token" on the sign-in page; the README no longer says sign-in is not required.

### Fixed (gateway: databases from earlier releases refused to start)

- The gateway did not start on a SQLite or Postgres database created by 0.5.0 to 0.13.4: `migration 1 was previously applied but has been modified`. Relicensing had changed the SPDX line in migration files, which `sqlx` checksums. A recorded checksum that equals a migration under a released licence line (`LicenseRef-Zyvor-Production-1.0` or `Apache-2.0`) is now accepted; any other difference is still refused. The database is not rewritten.

### Fixed (atlas-native: `EIO` instead of `ENOSPC` on a full cluster)

- With one metadata node down, every write to a full cluster failed with `EIO`: the FUSE client counted a refused connection as an attempt of unknown outcome. Only a request that was sent now counts; a lost or truncated reply and a timed-out proposal still make the call report `EIO`.
- With every node up, some writes to a nearly full cluster failed with `EIO`: a write succeeding on a data node could clear the node's "full" mark while another write that the node had just refused, or had left out for being full, was still being judged, and the leader answered "insufficient healthy replicas". A node's back-off and its reason are now recorded together, and a write is judged by what its own placement found.
- Too few data nodes to place a write on is now its own error code, `no_replicas` (HTTP 503, before anything is proposed), which the FUSE client no longer treats as an unknown outcome. Alone it is still retried and reported as `EIO`. Upgrade metadata nodes and clients; an older client treats the code like `unavailable`.

### Added (CI)

- A `linux-features` job in `atlas-ci` compiles, lints and tests code behind Linux-only cargo features that no job built before: `atlas-native-fuse --features fuse` (the FUSE kernel adapter), the CSI node service's `live_mount` tests on real mounts (run with `sudo`), `atlas-native --features io-uring`, `atlas-native-ublk --features ublk`, and `atlas-io --features bpf`. The `rdma` feature is still not built in CI.
- `linux-features` also lints and tests `atlas-native --features cufile`, which did not pass `clippy`: `cufile::read` and `cufile::write` pass a raw handle to `libcufile` and are now `unsafe fn`.

### Fixed (atlas-native setgid directories)

- A node made in a setgid directory now gets the directory's group, and a new subdirectory is setgid too, as on Linux (before, it got the creator's group and subdirectories lost the bit, so shared group directories and Kubernetes `fsGroup` volumes drifted). The metadata leader decides it when proposing the create, so FUSE, NFS, SMB, S3 and the HTTP API behave alike and log apply is unchanged; upgrade the metadata nodes to get it. Existing nodes are not changed (`chgrp -R` and `chmod g+s` fix them). An API client that sends its own `gid` into a setgid directory now has it replaced. See `docs/NATIVE_FS.md`, "Model".

### Fixed (mTLS for the native gateways)

- The `atlas-native` chart again refuses to render gateways with `httpTls.requireClientCert` but without `httpTls.enabled` (it rendered them over plain HTTP with no authentication by certificate), and refuses a `httpTls.client.certManager.issuerRef` without a `name`.
- `docs/NATIVE_NODE.md` states the per-pod SANs the HTTPS certificate needs and that renewing a certificate requires restarting the gateways.

### Added (mTLS for the native gateways)

- `httpTls.requireClientCert` now works with the NFS, SMB, S3, CSI and replication gateways in the `atlas-native` chart (it used to fail the render for each). New values `httpTls.client.existingSecret` (`tls.crt`/`tls.key`) and `httpTls.client.certManager.*` (a cert-manager `Certificate` with the `client auth` usage) feed every gateway; `replication.target.clientSecret` does the same for a target cluster that also requires client certificates. Without a client Secret or cert-manager the render fails naming the value.
- `--identity-file` of `atlas-native-mount`, `atlas-native-s3`, `atlas-native-csi` and `atlas-native-ublk` can be given twice (certificate file, then key file) so a cert-manager Secret is used as is; one combined PEM still works. `atlas-native-replicate` gains `--source-identity-file` and `--target-identity-file`.
- Tests: `crates/atlas-native-fuse/tests/mtls.rs` (in-process node requiring client certificates) and `scripts/helm-native-mtls-check.sh` (helm render assertions). Not yet run live on a cluster. See `docs/NATIVE_NODE.md`, "Client certificates for the gateways".

### Fixed (console UX)

- Failed writes now explain themselves: out-of-space (`no_space`/`cluster_full`), `EIO`, 503/no-leader and an unreachable gateway each get a next step, and a refused write stays visible inside the form (not only in a fading toast), scrolled into view and focused.
- Once a write is refused, or its job fails, because the gateway has no Kubernetes cluster (the fake stack), Kubernetes-claim volume actions (snapshot, expand, schedule, delete) show disabled with the reason instead of failing on every click.
- Clicking the nav link of the page you are already on (Volumes, Snapshots) refetches the list.

### Fixed (atlas-native CSI: data loss at unpublish)

- Unpublishing a volume with a file still open no longer kills the mount client after 10 s and loses what it had buffered (a 100,000-byte write with the file open came back empty). The node plugin never kills a client that has mounted: before detaching a volume in use it has the client store everything buffered and write through from then on (`atlas-native-mount --control-stdio`), returns, and leaves the process to exit when the last file closes.
- Behaviour changes: unpublish of a volume in use now returns once its data is stored instead of waiting 10 s; it fails once (`Internal`) when writes could not be stored or the mount client had already died with a failure, and succeeds on the retry; it fails with `Unavailable` while the client does not answer, for at most `--unpublish-grace-secs` (new, default 300). `atlas-native-mount` exits non-zero after an unmount that leaves unstored or never-reported writes. Restarting the node plugin pod still ends its mount processes. See `docs/NATIVE_CSI.md`, "Unpublish and unstored writes".

### Fixed (atlas-native CSI: republish after the mount client dies)

- Publishing again shortly after the mount client died returned success without remounting (the kernel still answered `stat` from its attribute cache), so reads then failed with `ENOTCONN`. The plugin now checks its own child process and asks the mount past the cache. A mount whose cluster is unreachable is no longer treated as dead.

### Added (docs)

- Two reference pages: `docs/ATLASCTL.md` (all 141 `atlasctl` commands with arguments, REST endpoints, global flags and exit codes) and `docs/CONFIGURATION.md` (all 201 `ATLAS_*` environment variables read by the gateway, agents and `atlasctl`, with defaults, secrets and fake/real driver modes). Linked from the README and `docs/README.md`.

### Added (native health)

- `GET /api/atlas/v1/native/health` (any role, read-only): per-node state (ready, not ready, replica stopped with `no_space`/`storage_error` and restart state, unreachable), per-group leader and term, data nodes, rebuild backlog (degraded, at-risk, unrebuildable extents) and limits (inode count with the in-memory catalog estimate), probed per node without failover. 404 when the atlas-native backend is not enabled. The node API reports no disk capacity, so none is claimed. Also `atlasctl native-health`, the `native_health` MCP tool and a Native cluster panel on the console Cluster page. See `docs/API.md`, `docs/NATIVE_NODE.md`.

### Added (atlas-native node health)

- A stopped metadata replica is now visible when `/healthz` stays 200 (restart allowance used up, or the restart could not be counted on a full `data_dir`): `atlas_native_replica_stopped{node,group,reason}` (`no_space` or `storage_error`), the cause and restart state in the `/readyz` body, and `reason` in `/v1/status` `failures`. `/healthz` semantics are unchanged on purpose: it fails only while a bounded restart is wanted, so a full disk cannot make a supervisor crash-loop. See `docs/NATIVE_NODE.md`, "How a stopped replica shows in the probes".

### Fixed (native)

- The API audit record (denied requests, retention unlock) is dropped when standard error cannot be written (a log file on a full disk) instead of panicking the request thread, which closed the connection without an answer.
- The FUSE client's full-cluster grace no longer resets when another node in the same round answers a plain 503: one `cluster_full` answer decides the round, so a mixed round gives `ENOSPC` after 3 s instead of waiting the whole retry window. If an earlier attempt of the call had an unknown outcome, `ENOSPC` is reported as `EIO` instead.
- A metadata replica answers a retryable 503 only for transient WAL faults (I/O, earlier failure); permanent WAL corruption stays HTTP 500.
- A replica stopped by a non-space error is no longer reported as `no_space` when a later parallel log-sync error looks like ENOSPC: the first fatal error decides.

### Fixed (paging)

- List order is now deterministic: `/volumes` sorts by `name, id` and snapshots, jobs and buckets by `created_at DESC, id`, so rows that share a millisecond or a name no longer repeat or vanish across pages (SQLite and Postgres).
- `limit`/`offset` and the count are done in SQL (`LIMIT`/`OFFSET`, `COUNT(*)`) for `/volumes`, `/snapshots`, `/jobs` and the MCP list tools, instead of loading the table and slicing in Rust. `offset` is capped at 1,000,000 (a larger value is a 400 / `invalid_params`); `limit + offset` can no longer overflow.
- `/jobs` `X-Total-Count` (and MCP `list_jobs` `total`) is now the true total for the `state` filter, not a floor of `offset + limit`. The console pager can show the real total instead of `100+`.
- MCP list tools return the effective `limit` (the default when only `offset` is given) instead of `null`.

### Fixed (atlas-native ublk)

- A write to a ublk block volume on a cluster that is out of space now fails with `ENOSPC` (`BLK_STS_NOSPC`) after a 3 s grace, instead of `EIO` after the 60 s I/O timeout. Only a 503 the node marks `cluster_full` counts; reads and other 503s behave as before.

### Changed (console)

- Tables with more than 12 rows get a "Filter rows" box (with an "x of N match" count), and a table longer than 100 rows renders 100 at a time with a "Show more" button instead of the whole list.
- Volume and RBD image Delete is shown disabled, with a tooltip saying an admin is needed, to operators and viewers instead of being left out (it stays hidden where the gateway could not delete the volume anyway).
- Notifications can be dismissed, failures stay 12 s instead of 4.5 s so the text can be read, and "queued" notifications link to the Jobs page.
- The Kubernetes page no longer says "Failed to load" next to "check KUBECONFIG": it shows the gateway's error with a Retry button and what to configure. The gateway's "no Kubernetes cluster attached" write error now says to give the gateway a kubeconfig, and that atlas-native volumes need none.

- Volumes, Snapshots and Jobs page through the gateway's `limit`/`offset` and `X-Total-Count`: a pager under the list (`1-100 of 1,243`, Prev/Next, 50/100/250 per page) appears once the total exceeds the page size. The page survives the 6 s refresh, Volumes returns to page 1 when a filter changes, and the "Filter rows" box says it only filters the loaded page when the total is larger. Jobs shows `100+` because the gateway's `/jobs` total is a floor. Against a gateway that sends no `X-Total-Count` the lists behave as before, with no pager.
- Lists refresh when the browser window regains focus or the tab becomes visible again (only if the data is older than 3 s); the poll and the Refresh button are unchanged.
- Wide tables show a fade on the edge with more to scroll and a "Scroll" hint on narrow screens; the scroll area is keyboard-focusable and named.
- One shared "Couldn't load" state (the gateway's message plus Retry) replaces the mixed "the request errored" / "Try refreshing" wording, and Volumes now shows it too.
- Resource ids and names can be copied from the Volumes drawer and the Snapshots, Backups, Schedules, RBD images and Buckets tables, with a "Copied" announcement for screen readers.
- A notification stays while the pointer is over it or focus is inside it, then resumes with the time it had left.
- Volumes and Snapshots clear their row selection when the page, page size or filter changes, so "Delete selected" only counts rows on screen.

### Added (list paging)

- `GET /volumes`, `/snapshots` and `/jobs` take optional `limit` (1 to 1000) and `offset`, and answer with an `X-Total-Count` header. Without them the lists are returned whole as before (`/jobs` still the newest 100); `/jobs` also takes `state`. A bad `limit` or a negative `offset` is a 400. On `/jobs` the total is the number of rows fetched (`limit` + `offset` at most), not the table size.
- `atlasctl volumes|snapshots|jobs` take `--limit` (1 to 1000) and `--offset` (`jobs` also `--state`), pass them as query parameters and print `showing N of TOTAL` (from `X-Total-Count`) on stderr, so stdout stays JSON. `atlas-client` gains `list_volumes_page`, `list_snapshots_page` and `list_jobs_page` (`ListPage`, `Paged { items, total }`); `list_volumes` is unchanged.
- MCP `list_volumes`, `list_snapshots`, `list_jobs` and `list_buckets` take optional `limit`/`offset` (`list_jobs` also `state`) and, when either is given, return `{total, limit, offset, items}`; without them the plain array as before. Bad values are `invalid_params`. See `docs/MCP.md`.

### Fixed (native)

- A native metadata replica stopped by a non-space storage error (failed WAL write or sync, I/O error, shutdown) answers a retryable 503 `unavailable` instead of a final 500, so FUSE mounts fail over to another metadata node rather than returning `EIO`. Unit tests on the node's error mapping and the client's failover.

### Fixed (console)

- The console no longer offers what the gateway refuses: Protection Status, Activity and Audit are hidden from viewers; volume and RBD image delete are shown to admins only; Expand and Schedule are shown only for volumes they work on (a native filesystem has no size to expand and no claim to schedule). Native filesystems show "No limit" instead of a size.
- Native block and filesystem volumes can be created from the Volumes page when the native backend is enabled.
- Protection Status names the backend that stores each volume; native, NFS and ZFS volumes were labelled "Ceph RBD" or "CephFS".
- Activity and Audit show the error and a Retry button instead of loading for ever. A signed-in console polls jobs instead of opening a stream that always got 401, and the welcome message is shown once per browser session.

### Changed (volume delete)

- A volume that has snapshots is no longer deleted, over REST or gRPC, and neither is an agent workspace clone (discard, reset and expiry): the answer is 409 naming the snapshots. Deleting them used to remove their records from Atlas while the snapshots stayed on the backend, which Atlas could then neither show, restore nor delete. Delete the snapshots first. A workspace that has snapshots stays after it expires until they are deleted.

### Fixed (atlas-native refused writes)

- A write the metadata refused, for example over a filesystem quota, left the copies it had written on the data nodes unused, so retrying it filled the devices. The leader now writes later data over them. As with failed writes, this is remembered only until a restart.

### Fixed (console and atlas-native volumes)

- Deleting an atlas-native volume that had snapshots removed them from Atlas while the cluster kept them, so they used space that could no longer be seen or freed from Atlas. The delete is now refused (409) until the snapshots are deleted; a retention-locked snapshot therefore keeps its volume until the lock expires. Snapshots already orphaned this way are not recovered.
- The console's Cluster page showed the first cluster's health and capacity as if they were everything, so a healthy native cluster could hide a degraded Ceph cluster. It now shows the worst health, names the clusters that have it, and adds up the capacity of those that report it.
- The Namespace field of the console's create-volume dialog was ignored. It is now sent, and shows `default`, the namespace such volumes have been created in.

### Added (atlas-native drain and rebalance)

- `metadata.drain_nodes` (empty by default) moves every replica and shard off the named data nodes, and `metadata.rebalance_threshold_percent` (unset by default) moves data from fuller nodes to emptier ones until each is within that percentage of its share by `free_bytes`. The leader's rebuild controller does it, paced by `rebuild_bytes_per_sec`, with the replica-move command repair already uses, so there is no new log command. `GET /v1/status` reports what each draining node still holds under `rebuild[].draining`; new metrics `atlas_native_draining_extents` and `atlas_native_moved_bytes_total`. Tested in process only; not measured. See `docs/NATIVE_METADATA.md`, "Drain and rebalance".

### Changed (atlas-native full disks)

- A write that fails because data nodes have no room now ends in `ENOSPC` ("no space left") instead of `EIO`, after the same retries. `statfs` (`df`) reports the room left on the data nodes instead of a fixed 1 TiB of free space, when every data node can tell (`docs/NATIVE_FS.md`, "Capacity and full disks"). Data nodes log and count writes they refuse for lack of space.
- A mount stops waiting for space once the cluster has said it has none: the node marks a cluster-wide refusal with `"cluster_full": true` in its 503 body, and the client fails the call with `ENOSPC` after a grace of `--full-grace-secs` (3 by default) instead of retrying for the whole `--retry-secs`. With two of four data disks full, failed writes now return in about 4 seconds instead of 60. A replica that is only out of room on its own disk does not set the flag, so metadata failover is unchanged. An older client ignores the flag and keeps retrying for `--retry-secs`.

### Fixed (atlas-native full disks)

- With some data nodes full or failing, each retry of a write appended new copies to the others that were never reused, which could fill them. The leader now writes later extents over the copies of writes that failed. Copies from before a restart stay unused.
- A data node whose disk was full refused every write after a restart or a leader change, because it could not record the new term, so deleting files did not make the cluster writable. It now keeps an 8 KiB reserve beside each fence file for this. Before downgrading a data node whose disk was full, see `docs/NATIVE_NODE.md`, "Full data disks".
- `atlas-native-mount` could hang in `fsync` and `close` for ever when its log could not be written (stderr redirected to a file on a full disk): the logger panicked in the thread reporting a failed write-back. The native binaries now drop log lines they cannot write, a write-back run that panics is reported as lost, and the data node no longer panics while recording a failed sync that it cannot log.
- A metadata replica whose disk filled up stopped and answered HTTP 500, which the mount treats as final, so every call failed with `EIO` without trying the other metadata nodes. The replica now answers a retryable 503: `no_space` for changes and `unavailable` for reads, so the client moves to a node with room and reports `ENOSPC` only when no quorum has space. The catalog store keeps the underlying I/O error, and in-flight ranges hit by this error are quarantined as unknown-outcome. A replica stopped this way must be restarted after space is freed. With every metadata disk full, a call now fails after the client's retry window instead of at once. See `docs/NATIVE_NODE.md`, "Full metadata disks".

### Added (atlas-native degraded writes)

- `metadata.min_replicas` (unset by default): a replicated write commits with at least that many copies when data nodes are down, and the leader adds the missing copies when a node can take them. Older builds cannot replay a log once it has been used. In-process tests only (`docs/NATIVE_METADATA.md`).

### Added (atlas-native spread placement)

- `metadata.spread_placement` (off by default): new extents are spread over all eligible data nodes in proportion to their configured `free_bytes` (weighted rendezvous hashing), instead of always going to the same nodes when those values are equal. Existing data does not move; there is no rebalance. In-process tests only (`docs/NATIVE_METADATA.md`).

### Added (native filesystems)

- Opt-in `metadata.atomic_truncate` (off by default): a truncate into an extent is one replicated command, so no failure leaves the file half truncated. It is used only while every metadata node advertises it. Upgrade note: once it has been on, do not downgrade a metadata node or add an older one while a metadata log may hold the command; older builds cannot replay it (`docs/NATIVE_FS.md`, "Atomic truncate").

### Fixed (native filesystems)

- A filesystem snapshot taken during a truncate into an extent could hold the old size with a zeroed tail.

### Added (native S3)

- Conditional writes on the native S3 gateway (`If-None-Match: *`, `If-Match` on put, copy and multipart completion) are atomic across gateway replicas, through a new replicated compare-and-swap rename that also enforces retention locks atomically against writes. Object tagging (`Put/Get/DeleteObjectTagging`, `x-amz-tagging`). Conditional deletes and other unsupported condition forms now return `NotImplemented` instead of being ignored. Upgrade note: once the cluster has applied one such rename (the first S3 write after every metadata node is upgraded), do not downgrade metadata nodes (`docs/NATIVE_S3.md`, "Conditional writes").

### Changed

- Supply-chain gate (`cargo deny`, failing on `main`): `kube` crates 5.1.0 to 5.2.0 in `Cargo.lock` (RUSTSEC-2026-0600 in `kube-client`); `deny.toml` allows this workspace's own licence, `LicenseRef-Zyvor-Production-2.0`, and ignores RUSTSEC-2026-0543 (`chrono` is unmaintained; moving to another library is not done).
- Console redesign (foundation): one new design system (`ui/src/design/`, tokens `--a-*`) replaces the Soundings stylesheets; dark (true black) and light themes follow the OS by default with a persisted override (`data-theme` on the root element); new global nav with full-width section flyouts, section local nav and mobile sheet; restyled shared primitives, templates and tables; new sign-in and Overview pages, drawn with the graphics components in `ui/src/graphics`. Overview and the IOPS charts no longer pad or synthesise data when there is none, Overview renders alert titles as text instead of HTML, and its Ceph pool fill levels come from `ceph df` (`ui/src/lib/poolUsage.ts`) because `max_bytes` is available space there; the Ceph, pool detail and Observatory pages still divide by it. The CDN font stylesheets are gone (system fonts only). Page-specific restyling of the other views is still to come. See `docs/ATLAS_UI_CONTRACT.md`.
- Dependency pass 2: `cargo update` (ahash, const-random, crypto-common, hyper 1.13 and others) and `kube` requirement 5.0 to 5.1 (the only newer release `cargo upgrade --incompatible` found; no major bumps are available). License header fix: `crates/atlas-io/src/gpu.rs`, `crates/atlas-io/tests/gpu.rs`, `docs/GPU.md` and `CHANGELOG.md` carried the wrong SPDX identifier, so `scripts/check-license-headers.sh` failed on main.
- Dependency upgrade pass (`cargo update` plus majors, verified with clippy `-D warnings` on the workspace with `atlas-gateway/mcp`, the gateway lib and auth/MCP/gRPC/IdP tests, and `cargo check` of `kafka-lag`):
  - Major bumps: `jsonwebtoken` 11 to 12 (`EncodingKey::from_secret` / `DecodingKey::from_secret` now return `Result` and refuse an empty HMAC secret: the token mint and decode paths turn that into an error instead of signing with an empty key), `rdkafka` 0.39 to 0.40 (`kafka-lag` feature).
  - `jsonwebtoken` 12 moves to the RustCrypto 0.14 line, so the `p256` 0.13 / `crypto-bigint` 0.5.5 copies are gone from `Cargo.lock`: the `RUSTSEC-2026-0387` ignore in `deny.toml` is removed. `libsqlite3-sys` is now 0.40 (via `cargo update`, fixes `RUSTSEC-2026-0459`), so that ignore is removed too. `cargo-deny` is not installed on the build host, so `cargo deny check` was not run; both removals rest on `Cargo.lock`.
  - `mcp_idp` tests: `p256` 0.14 key generation now uses the `Generate` trait with an aliased `rand` 0.10 (`rand10`); `rsa` stays 0.9 with `rand` 0.8.
  - Held back: `redb` stays at 4.x. The 5.0.0 bump merged on main (#416) does not compile (`Table::range` lost its type parameter, `atlas-native/src/store.rs`), and redb backs the native catalog store (an on-disk format), so it is not moved without a migration and equivalence tests; `Cargo.toml` is back to `redb = "4"` (lock 4.6.0, the previous version). `azure_core` 1.1: `azure_storage` and `azure_storage_blobs` have no release past 0.21, so the `azure-blob` feature cannot move. `fuser` 0.19: its `setattr`/`mknod`/`mkdir`/`symlink` signatures changed (owner argument), and the FUSE layer can only be proved with real kernel mounts, which this pass does not do. `rsa` 0.10 and `rand` 0.8 as dev-dependencies stay (rsa 0.10 needs a different RNG bound). `reed-solomon-simd`, `lz4_flex`, the Raft and checksum crates were not changed beyond semver-compatible patch updates in `Cargo.lock`.
  - Dockerfiles: `rust:1.99-bookworm` to `1.100-bookworm`, refreshed digests for `node:26-alpine`, `ubuntu:26.04` and `debian:testing` (tags and digests read from the Docker Hub API). Held back: `python:3.12-slim` to 3.14 (the hash-locked requirement files were compiled for 3.12 and `uv` is not available to recompile them), `debian:bookworm-slim` to trixie (glibc and bundled client libraries need a live image test).
  - Node: `.nvmrc` for the UI and website 22 to 24 (the UI images already build on Node 26; not run here because the host has Node 22), `scripts/ci-remote.sh` uses `node:24-bookworm-slim`.
  - GitHub Actions: every `uses:` is already SHA-pinned at the latest major (checkout 7, setup-node 7, upload-artifact 7, build-push 7, buildx 4, login 4, cosign-installer 4, codeql-action 4, setup-go 7, dependency-review 5, deploy-pages 5, labeler 7, upload-pages-artifact 5, semantic-pull-request 6, scorecard 2); newer patch tags exist for some (checked with `git ls-remote`) and were not taken. `rustc` pin: `rust-toolchain.toml` still says 1.98.1; this pass built with the installed stable 1.100.0 because the pinned toolchain is not installed on the build host.
  - Not upgraded (no major available or none with tests): npm packages in `crates/atlas-gateway/ui` and `website` (no newer majors); `clients/go` has no dependencies.

- Gateway API front door now runs on Setura instead of Envoy Gateway: Helm values `envoy.*` became
  `gateway.*` (default GatewayClass `setura`), `deploy/envoy-lab/` became `deploy/setura-lab/`
  (`setura gateway install`), `deploy-remote.sh --no-envoy` became `--no-gateway`, `docs/ENVOY.md` became
  `docs/SETURA.md`.

### Added

- Workspace change listing, "what did this agent change?" (`docs/NATIVE_FS.md#what-changed`): the paths a filesystem workspace created, modified, deleted or renamed since its base snapshot. Native node `GET /v1/fs/{fs}/changes` (leader, paginated, bounded, refused rather than truncated), `GET /workspaces/{id}/changes`, MCP tool `workspace_changes` (read-only; the read-only tool count goes from 54 to 55) and `atlasctl workspace-changes`. Metadata only, never file contents; no commit-back or merge. The fixture driver refuses instead of answering. Tested in-process; not run on a lab cluster or through a FUSE mount, and not measured on large trees.
- Read-only operations reports (`docs/REPORTS.md`, research in `docs/RESEARCH.md` round 3): `GET /snapshots/hygiene` (failed, stuck, over-retained, old, orphan and lock-expiry findings; locked or protected snapshots are never called reclaimable), `GET /tenants/quota-headroom` (usage against quota per tenant, `ok`/`warning`/`critical`/`exceeded`/`unlimited`), `GET /schedules/coverage` (volumes with no enabled schedule, stalled, disabled, orphan, low-retention and unbounded schedules) and `GET|POST /ceph/health-explain` (22 Ceph health-check codes with meaning and first step; paste `ceph health detail -f json`; unknown codes are listed, not guessed). Operator role, `can_execute: false`, thresholds in `assumptions`, validated bounds. `atlasctl snapshot-hygiene`, `quota-headroom`, `schedule-coverage`, `ceph-health-explain`; `AtlasClient` methods of the same names.
- Read-only planning reports (`docs/PLANNING.md`, research in `docs/RESEARCH.md`): `GET|POST /capacity/forecast` (time-to-full per pool by least squares, with trend, confidence, thresholds, and caps on pools, samples and NaN/negative input), `GET /dr/readiness` (0 to 100 score with explicit gaps: no peer, mirror errors, RPO over target, stale state, forced promote, no or stale failover drill; RTO reported as not measured) and `POST /maintenance/scrub-plan` (dry-run ordering of overdue scrubs in lanes; starts nothing). `atlasctl capacity-forecast`, `capacity-forecast-file`, `dr-readiness`, `scrub-plan`. No data-path, erasure-coding, Raft or format changes. No MCP tools were added (the MCP tool-count test is unchanged). Unit tested with fabricated inputs only; not exercised against a live cluster.
- `GET /doctor` (and `atlasctl doctor` / `AtlasClient::doctor`): unauthenticated operator one-pager with readiness, inventory counts, open alerts, jobs by state and backend breakdown. Always HTTP 200; inspect `ok` (use `/readyz` when kubelet needs 503).
- Owner registry: wire ids `fabric`, `netra` and `kavira` alongside the existing five; `GET /owners/{id}/workflows` lists recent intent rows (`atlasctl owner-workflows`, `AtlasClient::list_owner_workflows`). Still local stubs — Atlas does not call those products (`docs/PRODUCTS.md`).
- SAN and cloud_block backends: `atlas-driver-san` / `atlas-driver-cloudblock` (fake + real), live `POST /backends`, `ATLAS_SAN_*` / `ATLAS_CLOUDBLOCK_*` startup registration (`docs/STATUS.md`).
- Longhorn native Volume/Snapshot CRD write path; WEKA filesystem create/delete (fake + REST).
- RGW bucket object-lock create plumbing; WORM two-person unlock propose/confirm; Ops Advisor persisted findings + optional two-operator alert ack.
- Image import `format=qcow2` and Ceph RBD `rbd:pool/image` byte I/O targets.
- MCP OAuth scopes / IdP `scope` mapping / RFC 7662 introspection / lab `ATLAS_MCP_AS_ENABLE` client_credentials endpoint (no DCR).
- atlas-io NFS/ZFS/io_uring probe scaffolding, cgroup→volume map API, Observatory heatmap UI.
- Native joint add/remove voter path hardening, `ATLAS_NATIVE_DATA_AUTH`, TLS cert reload; `cufile` dlopen probe; gRPC `ListSchedules`; DataBridge Oracle TCPS DSN + rollback-drill read-only API/`atlasctl`.
- Longhorn clone-from-snapshot, Backup/BackupTarget CRDs, disk/node selectors; replica discovery as OSDs.
- External Ceph import: live `POST /backends` with `mon_host`/`conf_path` (or `ATLAS_CEPH_EXTERNAL_*`) activates `RealCephDriver` (`docs/CEPH_EXTERNAL.md`).
- Native leader-lease metadata reads after ReadIndex; cuFile read/write wrappers; RDMA pipeline/registered-memory scaffold (runtime off).
- Ops Advisor whitelist execute (`silence_alert` / `create_snapshot`) via propose/confirm; MCP lab AS DCR + PKCE; DataBridge Postgres reverse-copy rollback (`ATLAS_DATABRIDGE_ROLLBACK_COPY`); owner workflow intent records; macOS SMART/capacity metrics; native CDC chunker scaffolding + `cross_group_dedup` flag.

### Fixed

- Build: main did not compile `atlas-native` after the redb 5 bump (see Changed above); reverted to redb 4. `AtomicUsize::fetch_update` in `rdma_link.rs` is now `try_update` (deprecated on the current stable, which `-D warnings` turned into an error).
- Clippy `-D warnings` needless borrows in `snapshot_volume`; pin gateway test deps `p256` 0.13 / `rand` 0.8 so `mcp_idp` builds after the workspace p256 0.14 bump.
- STATUS image-import table row broken by an unescaped `|` in `raw|qcow2`; README now matches qcow2 + RBD import.

### Not verified

- Live SAN iSCSI, AWS/GCP/Azure cloud disks, Longhorn/WEKA/RGW object-lock/RBD import/qcow2 on real clusters, SoftRoCE pooled RDMA, GDS I/O, NFS/ZFS/uring eBPF attach, MCP introspection against a real AS.
- Live Longhorn clone/backup, external Ceph against a real cluster, cuFile with `libcufile` present, RDMA pipeline on verbs, advisor execute on lab, MCP DCR/PKCE with a real host, Postgres reverse-copy rollback, CDC/cross-group dedup on writes.

## [0.13.0] — 2026-11-09

### Added

- MCP authorization: with `ATLAS_MCP_IDP_ISSUER` set, `/api/atlas/v1/mcp` also accepts JWT access tokens issued by that identity provider (RS256/ES256, signature from the issuer's JWKS, `iss`, `aud` = `<ATLAS_PUBLIC_URL>/api/atlas/v1/mcp`, `exp`, `nbf`, lifetime cap `ATLAS_MCP_IDP_MAX_LIFETIME_SECS`), and the RFC 9728 metadata for the MCP endpoint (plus the `/.well-known/mcp` card) lists the issuer under `authorization_servers`. Off by default; the gateway refuses to start with it enabled but no `ATLAS_PUBLIC_URL`. It applies to the MCP endpoint only (REST, gRPC and `/metrics` still take Atlas HS256 tokens only, and Atlas tokens keep working on `/mcp` unchanged). The role and tenant come from the same `ATLAS_OIDC_ADMIN_GROUP` / `ATLAS_OIDC_OPERATOR_GROUP` / `ATLAS_OIDC_TENANT_CLAIM` mapping as the console SSO login (now one shared `auth::role_for_groups`, and the settings are read even without the console OIDC variables); an IdP actor is unscoped and role-limited, with id `idp-<issuer hash>:<sub>`. Keys are fetched lazily (an IdP outage is a 401, never a startup failure), cached for an hour and refetched at most once per 30 s on an unknown `kid`. A token with no `jti` cannot be revoked in Atlas. Still not done: an authorization server (DCR, CIMD), OAuth scope strings, opaque access tokens. Tested only against an in-process fake JWKS server; never run against a real IdP or Dex (manual steps in `deploy/dex-lab/README.md`, `docs/MCP.md`). New dev-dependencies for the tests: `rsa`, `p256`, `rand` (already in `Cargo.lock`).
- Snapshots report `locked_until` (unix seconds, omitted when the gateway never locked the snapshot) on `GET /snapshots`: the gateway now records the expiry in the existing `storage_snapshots.retention_until` column when it locks a snapshot (`POST /snapshots/{id}/lock`, ransomware protect), extend-only. No migration. Locks set directly on a native node are not reflected. `atlasctl checkpoint seal` reads it to skip the lock call when the snapshot is already locked for `--lock-days` from now, and `--dry-run` shows the lock state (`docs/WORM.md`, `docs/CHECKPOINTS.md`).
- `POST /volumes/{id}/snapshots` accepts an optional `if_not_exists` (default `false`): when true and the volume already has a snapshot of that name, that snapshot is returned (HTTP 200, `"existing": true`) instead of making another. Best effort, no unique index; two racing requests can still both create (`docs/API.md`). `atlasctl checkpoint seal` uses it and deletes only its own newer duplicate afterwards.
- MCP: a test (`tests/mcp_tool_counts.rs`) asserts the number of tools a session lists for each gate: 53 read-only, 59 with `ATLAS_MCP_WRITE_ENABLE`, 60 with `ATLAS_DATA_URL`, 70 with both.
- MCP: write confirmation as an MRTR `input_required` round. For a client that negotiated protocol 2026-07-28 and declared the `elicitation` capability (an empty `elicitation: {}` counts as form mode), a guarded write tool's plan (`create_snapshot`, `ack_alert`, `silence_alert`, the workspace and `atlas_data` writes) is answered as `input_required` with one form elicitation (`confirm`, a boolean, with a summary of the plan) and the signed confirmation token as `requestState`; on retry, `accept` runs the tool through the existing checks (caller, tool, exact arguments, expiry, single use), and `decline`/`cancel` return a plain non-error result and consume nothing. Every other client (legacy `initialize`, no elicitation, URL mode only) keeps the `confirmation_token` flow unchanged. No tool signature changed. Each round spends the call budgets and writes its own `mcp.tool.call` audit row. Tested with the rmcp client only (`tests/mcp_mrtr.rs`); never tried with a real MCP host (`docs/MCP.md`).

### Changed

- gRPC: every call now checks the token against the revocation deny-list (as REST does; a database error fails open), and a non-admin caller is confined to its own tenant: `ListVolumes`, `GetVolume`, `ListVolumesByOwner`, `ListSnapshots`, `ListBuckets` and `ListTenants` return only that tenant's rows, `GetVolume`, `ExpandVolume` and `CreateSnapshot` answer `not_found` for another tenant's volume, and `CreateVolume` for another tenant is `permission_denied`. Behaviour change: a tenant-scoped gRPC client that used to see other tenants' data no longer does. Admins and auth-off are unchanged. Not changed: clusters, pools, alerts, metrics and jobs are not tenant-filtered (REST doesn't either). Tested in process on SQLite (`tests/grpc_tenant.rs`).
- Agent workspaces: the per-tenant count and the per-owner byte budget are now checked after the create has inserted its own `creating` row, instead of only before the snapshot and clone, so two racing creates can no longer both pass a limit (the cost: under contention both may be refused). Behaviour change: a workspace in the new `creating` state is visible in `GET /workspaces` and counts toward both limits until it turns `active`; a stale one (gateway died mid-create) is discarded by the workspace GC after 15 minutes. No migration (`state` is free text). Tested in process on SQLite; the Postgres path runs in CI only (`docs/NATIVE_FS.md`).
- Docs: the MCP tool counts in `docs/STATUS.md`, `docs/COMPARISON.md`, `docs/ROADMAP.md` and the website landing page were stale (27, 32 and 51); the real numbers are 53 read-only tools, 59 with writes enabled, and 60 or 70 with `atlas_data` configured (the `atlas-io` agent has 10).
- MCP confirmation tokens are now portable and durably single-use (behaviour change for the existing `confirmation_token` flow): the signing key is derived from `ATLAS_JWT_SECRET` (domain-separated, so a confirmation token is never a valid login token) instead of a random per-process key, and redemption is recorded in a new table `mcp_confirm_used` (migration `0039`, SQLite and Postgres; a unique violation means already used, any other database error refuses the write). A token issued before a restart, or by another replica with the same secret, still works for its 5 minutes, exactly once; rotating `ATLAS_JWT_SECRET` invalidates outstanding tokens. Postgres is exercised by CI only.
- MCP: the `mcp.tool.call` audit row for a write plan that was handed back for confirmation is now `proposed` instead of `error`.
- MCP: `tools/list` on a 2026-07-28 session now reports `cacheScope: private` (was `public`): the list is filtered per caller by the token's tool allowlist, and the spec defines `public` as free of user-specific data.
- Docs: `docs/MCP.md` said the workspace byte-budget check "is not atomic with the insert"; since the reserve-first change it is (a racing pair cannot both pass; under contention both may be refused).

## [0.12.1] — 2026-11-08

### Added

- `docs/AI_STORAGE_RECIPES.md`: how to point LMCache's `fs`, `fs_native` and `s3` L2 adapters at an `atlas-native-mount` path or the native S3 gateway (the S3 adapter supports virtual-hosted addressing only, so the gateway needs `s3.domains` and wildcard DNS), and a snapshot matrix for pgvector, Qdrant, Lance and Milvus with `atlasctl snapshot-volume` / `lock-snapshot` recipes. Documentation only: none of those products has been run against Atlas. Sources and unconfirmed points are listed in the page.
- `deploy/native/s3-pattern-probe.py` (standard library only, with offline tests in `deploy/native/test_s3_pattern_probe.py`): replays the request shapes of LMCache's S3 adapter against a gateway, path-style or virtual-hosted, reports how many concurrent `If-None-Match: *` PUTs succeed, and races `link()` calls on a mount. Measures no throughput and does not use LMCache or the AWS CRT client.
- `atlasctl checkpoint seal`: seal a finished training checkpoint on an atlas-native filesystem. It checks a completion marker (`--marker FILE`, or `--preset dcp|megatron|orbax`) through a local mount (`--root`) or on the caller's word (`--assume-complete`), snapshots the filesystem under a deterministic `ckpt.<run>.<step>.<hash>` name, retention-locks the snapshot (`--lock-days`, default 7) and prunes older snapshots it made (`--keep-last`, never a locked one), with `--dry-run`. REST client only, no new endpoint; exit 3 when the checkpoint is not complete. Layouts read from PyTorch, Megatron-LM and Orbax source, not run against them or a real training job (`docs/CHECKPOINTS.md`).

### Security

- UI: `minimatch` is forced to `^11.0.1` through an npm `overrides` entry, closing Dependabot alert #48 (GHSA-g3hv-75wg-m249, pattern amplification in `firstPhasePreProcess`; every 10.x release is affected and `eslint`, `@eslint/config-array` and `@typescript-eslint/typescript-estree` still depend on `^10`, so the override is the only fix). Dependabot alert #44 (`deepmerge`, via `@svgr/webpack` in the docs site) still has no patched release (`deepmerge` 4.3.1 is the latest) and remains open.
- Dockerfile and Dockerfile.ceph no longer run `npm install -g npm@12.0.2`: the digest-pinned `node:26-alpine` image already bundles npm 11, which is what the UI lockfile needs. This removes the unpinned download behind the Scorecard PinnedDependencies alerts #101 and #102.

### Changed

- MCP: the `atlas_data` tools now forward the call's `X-Atlas-Run-Id` to atlas_data as the same header (none is sent without a run id), so atlas_data's audit events carry the run id of the agent call that caused them. atlas_data already accepted and stored it; only the gateway did not send it. Tested against a fake atlas_data (gateway side) and the real Python service (service side) separately; never run against a deployed atlas_data.
- Cargo: `cargo update` (arc-swap, educe, jiff), `axum-server` 0.8 to 0.9 (gateway, mac agent) and `atlasctl` moves from `reqwest` 0.12 to 0.13 (`rustls-no-provider` plus the `ring` provider installed in `main`, so it still cross-compiles without a C toolchain). `azure_*` 0.21 stays: the only newer release is the 1.x rewrite with a different API.
- UI: `jsdom` 30 to 31 (needs Node 22.22.2 or later; `.nvmrc` stays `22`) plus in-range bumps (`vite`, `tailwindcss`, `@tanstack/react-query`, `lucide-react`, `zustand`, `axios`, and others). TypeScript stays on 6.x because `typescript-eslint` caps `<6.1.0`. Docs site: lockfile refresh (Babel and friends).
- Python: `pyiceberg` 0.10 to 0.12 and the hashed lockfiles recompiled with `uv`. `psycopg` stays at 3.3.6 (LGPL-3.0, which the dependency-review license allow-list rejects whenever its version changes).
- Container images: refreshed the digests of `node:26-alpine`, `rust:1.99-bookworm`, `debian:bookworm-slim` and `python:3.12-slim`.
- GitHub Actions: `docker/login-action` 4.8.0, `sigstore/cosign-installer` 4.1.3, `amannn/action-semantic-pull-request` 6.1.2, `github/codeql-action` 4.39.3, `actions/upload-pages-artifact` 5.0.0, and the moving `v2`/`v3` pins of `taiki-e/install-action` and `softprops/action-gh-release`.
- `docs/NATIVE_S3.md`: records that virtual-hosted-style requests (`Host: <bucket>.<domain>:<port>`, plain-process gateway with `--domain`) passed the probe on 2026-11-08 (Helm `s3.domains`, wildcard DNS, HTTPS and CRT/SDK clients still unverified), and that eight concurrent `If-None-Match: *` PUTs of one key all succeeded, so the condition is not usable as a lock.

## [0.12.0] — 2026-11-08

### Added

- MCP: RFC 9728 OAuth Protected Resource Metadata at `/.well-known/oauth-protected-resource` and `/.well-known/oauth-protected-resource/api/atlas/v1/mcp`, and a `WWW-Authenticate: Bearer resource_metadata="..."` challenge on 401s from `/api/atlas/v1/mcp` (REST 401s unchanged); the `/.well-known/mcp` card links it. `ATLAS_PUBLIC_URL` sets the origin used (otherwise derived from `Host`). Atlas still has no OAuth authorization server, so the document lists no `authorization_servers`, and token audience is not enforced; see `docs/MCP.md`.
- MCP agent guardrails: `X-Atlas-Run-Id` correlation id recorded on audit rows (migration `0038`, `atlasctl --run-id`), DB-backed per-token and per-tool MCP budgets (cross-replica on Postgres), a per-agent live-workspace byte budget, and resource scope (volume, snapshot, workspace, path) on token claims.
- MCP: `atlas_data` tools — seven reads (`data_artifact_list`, `data_artifact_get`, `data_artifact_revisions`, `data_job_ready`, `data_workspace_review`, `data_cost_report`, `data_cost_estimate`) and four guarded writes (`data_workspace_change`, `data_workspace_publish`, `data_workspace_discard`, `data_job_release`). Unlisted unless `ATLAS_DATA_URL` is set; per-caller credentials via `ATLAS_DATA_TOKENS` / `ATLAS_DATA_TOKENS_FILE`. The gateway does not yet forward the run id to `atlas_data`.
- Agent workspaces on native filesystem clones: REST routes and MCP tools (`create_workspace`, `reset_workspace`, `discard_workspace`, `list_workspaces`, `get_workspace`) with TTL, quota and GC (migration `0037`).
- `atlas-native`: direct client writes (leader lease, HMAC write grants, term-fenced commit), a pooled RDMA client with TCP fallback, and a GPU/GDS capability probe reporting `gds | compat | none` from files (no CUDA dependency; the `cufile` feature is a placeholder).
- `atlas_data`: `HttpGryvia` adapter against Gryvia's REST gateway and a Gryvia job controller. Only exercised against a fake gateway.
- `deploy/native/bench.sh` benchmark harness and `docs/NATIVE_PERF.md`, `docs/NATIVE_GPU.md`.

### Fixed

- `atlas-native`: RDMA connections no longer fail opaquely under a low `RLIMIT_MEMLOCK` (8 MiB allows about 7 pooled connections): the pool is capped from the limit, `ENOMEM` is reported clearly, and idle pooled connections survive the 30 s stream timeout and shut down cleanly.

### Security

- Dependency pins and upgrades across the Cargo, npm, Python and container images (#344, #346); Dependabot alert #44 (`deepmerge`) has no upstream patch and remains open.

### Not verified

- No real GPU, GPUDirect Storage, RDMA hardware or NVMe was available: RDMA was exercised over SoftRoCE on loopback only, direct writes in-process, and there are no throughput numbers.
- Migrations `0037` and `0038` and the new MCP budgets ran on SQLite locally; CI ran them on Postgres.

## [0.11.0] — 2026-11-03

### Added

- MCP: `chargeback` read tool (per-tenant usage and estimated cost). A tenant-bound token sees only its own tenant's row; admins see all.
- MCP: `get_volume` and `volume_protection` read tools (operator, tenant-checked like the REST routes).
- MCP: six read-only tools — `list_buckets`, `list_backups`, `list_schedules`, `list_osds`, `databridge_validations`, `databridge_cutovers`. Operator role, tenant-filtered where rows carry a tenant; `list_osds` is cluster-wide. No download URLs or secrets are returned.
- MCP: `ATLAS_MCP_TOOL_CALLS_PER_MIN`, a per-token budget for each tool, next to the per-token `ATLAS_MCP_CALLS_PER_MIN`. Refusals are audited as `mcp.tool.rate_limited`.
- MCP: guarded `silence_alert` (two-phase like `ack_alert`; 60 s to 24 h, default 1 h) behind `ATLAS_MCP_WRITE_ENABLE=1`.
- `atlas-io` agent MCP: `io_native`, `io_heatmap` and `io_coverage` read tools. `io_native` says `unavailable` when the native maps are not loaded.

### Security

- `pulldown-cmark` 0.13.5 → 0.13.6 (RUSTSEC-2026-0433, quadratic parsing with `ENABLE_WIKILINKS`). It is a build-time dependency via `prost-build`; Atlas does not use that option.

## [0.10.1] — 2026-11-01

### Added

- `deploy/helm/atlas-native/values-cache.yaml`: three pods, one copy of each extent, for recomputable data such as an inference KV-cache tier. The lab KV-cache smoke test passed 9/9 on it (`RF=1` selects it in `scripts/lab-kvcache-remote.sh`); node loss, space and speed were not measured.
- `atlas_data acl-sync`: set an artifact's readers from a source directory's POSIX ACL (`getfacl` text) and an operator-written principal map. Dry run unless `--apply`; unmapped principals are dropped, `other::` is never expanded, the ACL mask is honoured. Unit tested only; no live file server.
- `Dockerfile.data` (the `atlas_data` service, CLI and data-ready `gate-wait` as one non-root image), `deploy/k8s/atlas-data.yaml` and `deploy/k8s/atlas-data-gate-example.yaml`, and `deploy/data/gate-smoke.sh`. On the lab the image builds and `gate-wait` fails while data is unstaged and passes once staged; manifests pass a server-side dry run. Image not published; no pod has run on a cluster.
- `atlas_data`: optional Postgres catalog (`ATLAS_DATA_DATABASE_URL`) so several service replicas can share metadata; write transactions are serialised by an advisory lock. SQLite stays the default. Whole test suite passed on a lab Postgres 16, plus a two-replica reservation race test. Chunk bytes still need a shared volume.
- MCP read tools `policy_drift`, `orphan_backups` (tenant-filtered) and `list_events` (admin or unscoped only; a tenant-scoped token is refused because the feed has no tenant). `GET /policy-drift` rows now carry `tenant_id`.
- `ATLAS_MCP_CALLS_PER_MIN`: a per-token budget of MCP tool calls per minute. Calls over it are refused and audited as `mcp.tool.rate_limited`; off by default, per gateway pod.
- MCP read tools `osd_ok_to_stop`, `ceph_health_rollup`, `metrics_forecast`, `upgrade_preflight` and `protection_status`, wrapping the existing routes with the same role and tenant checks.
- Every MCP tool call now leaves an `mcp.tool.call` audit row with the caller, tool, outcome, token `jti` and role, written off the request path. `ATLAS_MCP_AUDIT_CALLS=0` turns it off. Before this only denials and guarded writes were audited.
- `docs/AI_INFERENCE.md`, `deploy/native/kvcache-smoke.sh`, `deploy/native/lab-kvcache.sh` and `scripts/lab-kvcache-remote.sh`: how to use the atlas-native mount, NFS and S3 interfaces as an inference KV-cache tier, and a smoke test of that I/O pattern (direct-I/O block files, rename publish, concurrent byte-exact reads, S3 put/get/range). Passed 9/9 on a lab three-node cluster; no inference engine was run and no performance is claimed.
- MCP read tools `native_reduction` and `volume_ransomware`, so an agent can read atlas-native savings and a filesystem volume's ransomware verdict. Operator role, tenant-scoped, read-only: protecting a volume stays an admin REST call.

### Changed

- `Dockerfile.data` is built by CI's `docker` job and, on a `v*` tag, published, signed and scanned as `ghcr.io/zyvorai/atlas-data` with the other images.
- MLPerf Storage harness now targets `mlcommons/storage` `v3.0`. The `v3.0` CLI rejects `h100` (accelerator types are `b200`/`mi355`), takes `--max-accelerators` for `datasize`, needs a system name and an initialised results directory, and uses a different directory flag per workload; `mlperf-run.sh` handles those (`MLPERF_SYSTEMNAME`, `MLPERF_ORG`, `--cache-dir` for kvcache, `--checkpoint-folder` for checkpointing). The image builds on the lab and `datasize` runs in it; no benchmark has run on a mount and there is no result.
- `rusty-s3` 0.10 → 0.11. Object listings report the size as optional now, so `atlas-driver-rgw` treats a listing entry without a size as 0 bytes.
- Kubernetes manifests pin `atlas-io-agent` to the 0.10.0 image instead of 0.9.0.

### Fixed

- A job could run twice: `enqueue` inserted the job as `pending` and then unconditionally set it `queued`, so if the startup recovery or the poller claimed it in between, that write turned the running job back into a claimable one. The queue step now only moves `pending` jobs. Found through a flaky `dedup.estimate` test (about 1 failure in 10 under CPU load; 0 in 150 after the fix).

## [0.10.0] — 2026-10-30

### Added

- `atlasctl issue-token --tool NAME` (repeatable): mint a tool-scoped agent token from the CLI.
- `atlas-native` (`rdma` feature): `RemoteDevice::with_rdma(gid, |session| ...)` opens a connection, upgrades it to RDMA and gives
  the closure a typed `append`/`read` session. It reports `Unsupported` when the node has RDMA off, so callers can use TCP. SoftRoCE-verified only.

- `atlasctl io-ai`: the gateway's `GET /api/atlas/v1/io/ai` (heuristic I/O shapes) from the CLI.
- `atlas_data`: `prefix_digests(token_ids, block_size)` (chained per-block prefix digests) and
  `KVAdapter.put_blocks` / `longest_prefix` for engine-side prefix caching over the KV cache. Engine-neutral;
  unit tested with a fake client, not run against an inference engine.
- `atlas-native` data node: with the `rdma` feature and `ATLAS_NATIVE_RDMA=1`, a client can send `RdmaUpgrade { gid_index }`
  on an ordinary connection; the node answers `RdmaReady` and serves the same request protocol over an RDMA queue pair
  (server side only; the client pool still uses TCP). Off by default; refused with an error otherwise. Verified on
  SoftRoCE only (append + read back, 200 kB), no RDMA NIC and no throughput numbers. `with_stream` now waits for a
  ready barrier on the control channel and uses a longer ACK timeout, because the first send could otherwise reach a peer
  queue pair that was not up yet.
- MLPerf Storage harness for atlas-native (`Dockerfile.mlperf`, `deploy/mlperf/mlperf-run.sh`, `docs/MLPERF.md`). Written
  but not yet built or run; no result and no submission.

- Scoped agent tokens: `POST /auth/tokens` accepts `tools`, minting a token valid only on the MCP edge and only for
  those tools (the role still applies; refused on REST, gRPC and `/metrics`). Denied calls are audited as
  `mcp.tool.denied`. Agent-safety scenario tests in `tests/mcp_agent.rs`.

- Console page **Fast storage** (NVMe wear, host sizing, OSD object store and version mix, I/O shapes) and
  `GET /io/ai` (operator) returning the atlas-io agent's heuristic I/O shapes, `unavailable` without an agent.

- `atlas-native` feature `rdma` (off by default, Linux): `rdma::device_names()` and a self-connected reliable-connection
  round trip over `libibverbs`, plus `rdma::with_stream`: a `Read`/`Write` byte stream over a reliable-connection queue pair
  between two endpoints (queue-pair endpoints exchanged as JSON over a TCP side channel). Foundation for an RDMA data-node
  transport, which does not exist yet; the data path is still TCP/TLS. Verified on SoftRoCE only.
- `atlas_data`: `DataReadyGate.wait_ready()` and `python3 -m atlas_data gate-wait JOB` block until a job's data is
  staged (Kubernetes init-container use); only "not ready" is retried and a timeout exits non-zero.
- `POST /ceph/nvmeof/namespaces` (admin, `confirm`) and `atlasctl ceph-nvmeof-create`: provision a new NVMe-oF namespace as a
  PVC from an `nvmeof.csi.ceph.com` StorageClass, as the ordinary `volume.create` job. REST and CLI only; not yet run on a
  live Rook cluster.
- Ceph NVMe (`docs/NVME.md`): read-only `GET /ceph/nvme`, `/ceph/osd-objectstore`, `/ceph/sizing`, `/ceph/nvmeof`
  with `atlasctl` commands and MCP tools; Ops Advisor rules for worn NVMe drives and undersized NVMe hosts; device
  class in the Disks picker; `POST /ceph/devices` accepts `db_device`, `db_size_mb`, `wal_size_mb`, `osds_per_device`.
  Not yet run against a live Rook cluster.
- `GET /osds/ok-to-stop?ids=0,1`: whether stopping the given OSDs together keeps every placement group available
  (`ceph osd ok-to-stop`), for checking a node before maintenance. Read-only.
- `GET /ceph/devices`: the drives Ceph tracks with their failure predictions, and a summary of those expected to
  fail within 90 days (`ceph device ls`). Read-only; predictions need Ceph's device-health module.
- `POST /volumes/{id}/import` and the `image.import` job: stream a raw disk image over HTTP(S) into an
  atlas-native volume, skipping all-zero blocks, resuming from recorded progress, and verifying the volume by
  reading it back against a caller-supplied SHA-256. Off until `ATLAS_IMPORT_ALLOWED_HOSTS` lists the hosts it
  may fetch from. Raw images and atlas-native volumes only; see `docs/IMAGE_IMPORT.md`. Imports run beside the
  job worker (`ATLAS_IMPORT_CONCURRENCY`, default 2) so a long import never holds up other jobs.
- `ATLAS_DATABRIDGE_PG_CA_FILE`: an extra PEM bundle of CA certificates to trust for `verify-*` Postgres sources.

### Security

- A data node no longer upgrades a TLS connection to RDMA, and `with_rdma` refuses a TLS client: RDMA traffic is not encrypted, so
  the upgrade would have silently dropped the configured TLS. (The RDMA server upgrade is off by default and needs `ATLAS_NATIVE_RDMA=1`.) The refusal itself has no automated test yet.

### Fixed

- DataBridge Postgres discovery ignored a source's `tls_mode` and always connected in plaintext
  (`sslmode=disable`), even for the default `require`. It now honours `disable`, `prefer`, `require`,
  `verify-ca` and `verify-full`; an unrecognised value is treated as `require`, never plaintext. Credentials are
  now passed as typed connection fields rather than interpolated into a connection string.

## [0.9.0] — 2026-10-19

### Added

- macOS lifecycle on a remote Mac through its agent: `?backend=bkd_macos_<name>` on the `/macos/*` routes, agent
  write endpoints behind `ATLAS_MAC_ALLOW_WRITES=1` (token required), refusals re-run on the Mac. Tested against an
  in-process agent with fake ops and, on a real Mac, against a throwaway disk image.
- macOS local snapshots of the Mac as a whole (`/macos/snapshots`, via `tmutil`; macOS cannot snapshot one volume).
- macOS container resize (`POST /macos/containers/{container}/resize`, agent `resize-container`) and a Mac section on the
  console Disks page (erase, add volume, resize, eject).

### Fixed

- `ATLAS_MAC_ALLOW_DISK_IMAGES=1` (and the new `ATLAS_MAC_ALLOW_WRITES=1`) were rejected by the agent's flag parser;
  they now accept `1`/`true`/`yes`.

## [0.8.0] — 2026-10-19

### Security

- `rustls` 0.23.46 (RUSTSEC-2026-0346: `Debug` for client session values exposed TLS secrets).

### Added

- **Retention locks and ransomware assessment** (`docs/WORM.md`): Raft-enforced, extend-only retention locks on
  atlas-native block and filesystem snapshots (`POST /snapshots/{id}/lock`, `atlasctl lock-snapshot`); compliance-mode
  object retention on the native S3 gateway; per-minute filesystem activity windows behind
  `GET /volumes/{id}/ransomware` and admin `POST …/ransomware/protect`; opt-in `ATLAS_RANSOMWARE_AUTOPROTECT=1`
  for `likely_ransomware` only. Snapshot locks are verified on the lab; activity, protect and S3 retention are
  unit/integration tested only.
- **Native data reduction** (`docs/NATIVE_DATA_REDUCTION.md`): opt-in LZ4 compression and extent deduplication, the
  node's `GET /v1/reduction`, the gateway's `GET /native/reduction` and `atlasctl native-reduction`. Not yet run on
  the lab; no throughput or CPU numbers.
- `atlas-client` crate: typed Rust client for products (`create_volume`, `list_volumes`, `get_job`, `wait_for_job`).
- `GET /io/heatmap` on the I/O sensor: per-minute latency columns per device and operation (fake source only).
- Experimental AI data services companion (`tools/atlas_data`, `docs/AI_DATA_SERVICES.md`): not part of the Rust
  gateway, its own auth and storage.
- Docs site pages for WORM, data reduction, AI data services and IO500.
- `docs/RELEASING.md` (tag, ghcr images, archives, visibility); macOS rows in STATUS, ROADMAP, ARCHITECTURE and COMPARISON.

### Fixed

- The `atlas-native-csi` node test no longer fails on macOS (it reads `/proc` mountinfo, so it runs on Linux only).

## [0.7.0] — 2026-10-17

### Fixed

- Job recovery at start-up no longer fails a job the same process already claimed. It ran on a spawned task and could
  race a job enqueued right after start (the `tests/disks.rs` flake that stopped full workspace runs).

### Added

- `docs/MACOS_CLIENT.md`: using Atlas storage from a Mac (NFS, SMB, `atlasctl`) and why the native FUSE mount
  is not available on macOS yet. The mount commands are documented, not yet run against a live gateway.
- Mac fleet: `atlas-mac-agent` (read-only HTTP agent per Mac, bearer token, TLS required off loopback,
  launchd installer, macOS release archives) and `RemoteMacosDriver`; the gateway registers each agent from
  `ATLAS_MACOS_AGENTS` as its own backend. See `docs/MACOS.md`.
- macOS volume lifecycle (`/macos/*`): erase an external disk, add/delete APFS volumes, eject. Admin only, typed
  confirmation, jobs and audit. Hard refusals (internal disks, the running system, system volumes, disk images,
  odd mounts) are checked in the route and again in the job; fake mode runs them against fixtures. See `docs/MACOS.md`.
- macOS backend (`atlas-driver-macos`, `ATLAS_MACOS_ENABLE`): APFS containers as pools, APFS volumes and other
  filesystem partitions as volumes, capacity/quota/mount and SMART health from `diskutil`; internal and external
  drives, read-only, fake/real modes, rescanned on the monitor interval. See `docs/MACOS.md`.

### Security

- Website: `postcss-selector-parser` forced to >= 7.1.6 (Dependabot #26); synced docs pages updated to 0.6.0.

## [0.6.0] — 2026-10-16

### Security

- `hickory-resolver` 0.26.3 (GHSA-5j98-2g5x-46v6, -6w6g-hm98-mhgm, -6f2x-v7q7-m7m5); website lockfile refreshed
  and `tinypool` forced to >= 2.1.2 (prototype-pollution RCE); `POST /volume-groups` takes at most 256 volumes.

### Added

- MCP `ack_alert` (guarded, behind `ATLAS_MCP_WRITE_ENABLE`): same two-phase, single-use, audited flow as
  `create_snapshot`, which now shares one gate with it.
- Optional LLM narratives for `GET /ai/anomalies` and `POST /ai/what-if` via `?mode=auto|llm` (default
  `local`, nothing sent). MCP tools stay local-only. The three narrative paths share one provider helper.
- MCP prompts and resources on the gateway (`triage`, `capacity_review`, `dr_readiness`; `atlas://docs/*`,
  `atlas://skill/ops`) and on the `atlas-io` agent (`io_triage`; I/O docs). Prompt arguments are validated;
  resources are embedded text only. `GET /.well-known/mcp` is a public, static discovery card.
- MCP read tools: `ceph_status`, `ceph_df`, `ceph_osd_tree` (summarised), `databridge_plans`,
  `databridge_cdc_streams`, `list_policies`, `list_audit`. Operator-gated where the REST route has no
  check, tenant-filtered where rows carry a tenant, output capped; audit entries omit request/result bodies.
- `docs/MCP.md` and `examples/agent/` (operator-token mint script, Hermes/Claude client configs,
  ops skill) for MCP-connected agents.
- MCP: opt-in (`ATLAS_MCP_WRITE_ENABLE=1`) guarded `create_snapshot` tool with a two-phase,
  single-use confirmation token and audit trail; no destructive tools (`docs/API.md`).

- `atlas-io-agent`: optional bearer token (`ATLAS_IO_TOKEN`) and, with the `mcp` feature, a read-only
  MCP endpoint at `/mcp`; the gateway sends `ATLAS_IO_AGENT_TOKEN` when fetching `/io/risk`.

- MCP: read-only `io_risk`, `dr_status`, `dr_preflight`, `list_dr_mirrors`, `dr_mirror_status`,
  `list_volume_groups`, `list_snapshots`, `list_jobs`, `get_job` tools (`docs/API.md`).

- Helm: optional Envoy front door via the Gateway API (`envoy.*` values, `Gateway` + `HTTPRoute`,
  HTTP→HTTPS redirect, no request timeout for MCP) and `deploy/envoy-lab/up.sh` (Envoy Gateway v1.9.2);
  `docs/ENVOY.md`.

- Ops Advisor: optional read-only `io_risk` block from `atlas-io-agent` (`ATLAS_IO_AGENT_URL`),
  informational and fail-open (`docs/AI_ADVISOR.md`).

- `atlas-io`: deterministic `risk` scorer (`score`, `RiskLevel`, `CapacitySignal`) combining RCA
  verdicts and queue-cause notes with an optional capacity signal; served at `GET /io/risk` and as `atlas_io_risk_level` (`docs/IO_RISK.md`).
- Application recovery operator tool (`PYTHONPATH=tools python3 -m atlas_recovery`):
  dependency-ordered snapshot capture and restore drills, trusted bounded application hooks,
  Native block-range checksum verification, RPO/RTO objectives, atomic private reports,
  conservative cleanup, latest-snapshot selection, and daily systemd examples.
- Recovery contract scenarios and actual gateway/Native-process smoke checks in CI.

### Changed

- Helm: the Envoy HTTPS listener moves from 443 to `envoy.httpsPort` (default `7443`); the HTTP→HTTPS
  redirect names the port. Set `envoy.httpsPort=443` to keep the old behaviour.
- `deploy/k8s/atlas-io-agent-live.yaml`: the live block-layer BPF variant of the agent DaemonSet
  (BPF/PERFMON, tracefs), matching what the lab runs; `atlas-io-agent.yaml` stays fake by default.
- I/O RCA distinguishes scheduler queue pressure from issue-to-complete service latency,
  handles insufficient or inconsistent queue evidence, and restricts hottest-issuer attribution
  to the known volume while preserving the existing response schema.

### Fixed

- MCP `list_snapshots` returned every tenant's snapshots to any operator; it is now limited to the caller's
  tenant unless admin.
- MCP: remote clients were rejected by the transport's loopback-only `Host` check; it is now
  lifted when auth is required, with `ATLAS_MCP_ALLOWED_HOSTS` to override.

### Documentation

- AI and agents are now visible: README section, website homepage (feature band, block, comparison row,
  footer link), `llms.txt`, and `docs/MCP_LISTING.md` (directory listing drafts, nothing submitted). Stale
  "advisory only / no write tools" wording corrected in ROADMAP, STATUS, API and ARCHITECTURE; COMPARISON
  gains the MCP row and a neutral note on other storage MCP servers.
- The website now copies `docs/ux/anim` into `static/anim`, which the homepage artwork already referenced
  but the repo never supplied.

## [0.5.0] — 2026-10-09

Documentation: a rewritten README with animated graphics, an animated landing page, and the full docs set published on the website.

### Added

- **Observe-first storage I/O sensor** (`crates/atlas-io`, binary `atlas-io-agent`):
  in-process bio pipeline (log2-µs histograms, cgroup/pid attribution, device→volume
  map, deterministic RCA, time-limited write-freeze leases that fail open). Default
  `ATLAS_IO_MODE=fake` so CI never needs `CAP_BPF`. Contract C sources live in
  `crates/atlas-io/bpf/`. `atlasctl io health|summary|histograms|workloads|rca|coverage|leases`.
  Optional DaemonSet: `deploy/k8s/atlas-io-agent.yaml`. See [docs/IO_EBPF.md](docs/IO_EBPF.md).
- **Live eBPF attach for `atlas-io`** (`bpf` feature, aya/CO-RE): block-layer tracepoints with
  queue time and error codes, plus the Atlas Native eBPF maps (per-process stats and a slow-I/O ring
  buffer), `GET /io/native`, `atlas_io_native_*` metrics and `atlasctl io native`. NFS, ZFS,
  io_uring and per-cgroup programs are still reported missing. Verified on a lab host (kernel 7.0).
- **Journal-mode and pool-mode RBD mirroring**: `mode=journal` enables and
  `GET`/`PUT /dr/pools/{pool}/mirroring`. A non-forced journal-mode promote needs
  `peer_replayed=1`, backed by `journal_peers_replayed` on the demoted site. Verified on the
  two-site Rook lab (`docs/DR.md`).
- **RBD consistency groups** (`/volume-groups`): crash-consistent group snapshots and a
  confirm-gated rollback job; migration `0035`. Local to one cluster; no released Ceph mirrors
  `rbd group`s across sites.

### Removed
- First-party **RustFS** product integration: `atlas-driver-rustfs`, Storage → RustFS console,
  `/rustfs/*` admin proxy, drive/instance jobs, vendored Helm subchart, and `deploy/rustfs-lab`.
  Object storage now defaults to Ceph RGW (`bkd_ceph_lab`). Bring-your-own S3 remains via
  `atlas-driver-rgw`. See `docs/RUSTFS.md`.
- Remaining RustFS leftovers: the ignored `ATLAS_RUSTFS_*` configuration and its startup warning,
  the `POST /backends/{id}/selftest` route (it could only ever answer "unsupported"), the
  `RUSTFS_ACCESS_KEY`/`RUSTFS_SECRET_KEY` credential-alias shim, the dead `/rustfs/*` console hooks and
  types, and the `ATLAS_RUSTFS_*` block in `.env.example`. Kept on purpose so existing data still
  loads: the `BackendType::Rustfs` value and the retired `bucket.*.rustfs` / `rustfs.*` job variants
  (they are rejected with a clear error), plus the rejection of the `bkd_rustfs_lab` backend id.

### Fixed
- `POST /dr/mirrors/{id}/promote?force=1` was rejected with a 400 even though the docs and the
  guard's error message say to use it. `force` and `peer_replayed` now accept `0`, `1`, `false`
  and `true`.
- DataBridge docs and the console's engine table still called MySQL CDC-only and SQL Server and
  Oracle discovery-only; all six engines were verified through cutover on 2026-10-04.
- The Helm chart's `s3.caSecretName` (trust a private CA for a bring-your-own S3 endpoint) set
  `ATLAS_S3_CA_CERT`, but the code only read the legacy `ATLAS_RUSTFS_CA_CERT`, so the setting had no
  effect. The code now reads `ATLAS_S3_CA_CERT`. **If you set `ATLAS_RUSTFS_CA_CERT` directly, rename it.**

### Changed
- Relicensed from the Zyvor Production License v1.0 to the **Apache License, Version 2.0**
  ([LICENSE](LICENSE), SPDX `Apache-2.0`): use, modification and redistribution — including production,
  SaaS and managed services — are permitted under the license's terms; there is no longer a commercial
  license requirement. Source headers, Cargo/npm metadata, `NOTICE`, `docs/LICENSING.md`, the README and the
  website were updated; `LICENSES/Apache-2.0.txt` replaces the old license text. Releases already published
  under an earlier license keep the terms they were published with (see `docs/LICENSING.md`). The CLA/DCO now
  refer to Apache-2.0; the CLA's grant wording should be reviewed by counsel.
- README restyled as a landing page (blue/white hero with light/dark variants, capability tiles, Day/Night console overview).

## [0.4.0] — 2026-09-21

### Upgrade and migration notes

- No database migration is required from 0.3.0 to 0.4.0. Starting a 0.4.0 gateway applies the same `migrations/` or `migrations-postgres/` tree it already applied on `main`; this release does not add a schema revision of its own.
- Artifacts tagged `v0.3.0` stay under AGPL-3.0 plus the Atlas Commercial License. Artifacts tagged `v0.4.0` use `LicenseRef-Zyvor-Production-1.0`. The current [`LICENSE`](LICENSE) is the Apache License 2.0; the terms of older tags are those published at the tag.
- Helm lab installs keep the `localhost/atlas-gateway:dev` default. Published images are `ghcr.io/zyvorai/atlas:0.4.0` and `ghcr.io/zyvorai/atlas-ceph:0.4.0`, selected with [`deploy/helm/atlas/values-release.yaml`](deploy/helm/atlas/values-release.yaml). Do not deploy the floating `:latest` tag. A lab `scripts/deploy-remote.sh` roll-out of this tree reported `GET /version` as `0.4.0` (`/health`, discovery, and live StorageClasses also succeeded). That image is the local `:dev` import, not the GHCR tag, which is published only when `v0.4.0` is pushed.

### Changed — Zyvor Production License v1.0

- Replaced the AGPL-3.0 + Atlas Commercial License dual license with the [Zyvor Production License v1.0](LICENSE). Non-production use is free. Production, SaaS, managed services, OEM, and redistribution require a separate paid commercial license. Published SKU prices are withdrawn; commercial terms are issued separately ([https://zyvor.dev](https://zyvor.dev)). Source headers use `LicenseRef-Zyvor-Production-1.0`. There is still no runtime license key. The v0.3.0 AGPL text is [`LICENSES/AGPL-3.0-only-v0.3.0.txt`](https://github.com/zyvorai/atlas/blob/v0.3.0/LICENSES/AGPL-3.0-only-v0.3.0.txt) (archived license texts were later removed from `main`, see [`docs/LICENSING.md`](docs/LICENSING.md)); the v0.3.0 commercial summary is [`LICENSES/LicenseRef-Atlas-Commercial-v0.3.0.md`](https://github.com/zyvorai/atlas/blob/v0.3.0/LICENSES/LicenseRef-Atlas-Commercial-v0.3.0.md).

### Added — operator Make targets

- `make help` lists targets. `make status` runs `atlasctl health`. `make deploy-remote H=<host> U=sus` deploys the gateway; `make deploy-ceph` deploys the real-Ceph gateway. `make ci` is unchanged.

### Added — NFS/ZFS real driver mode

- Added `RealNfsDriver`/`RealZfsDriver` alongside the existing fixture-only drivers, selected per
  backend via `ATLAS_NFS_DRIVER_MODE`/`ATLAS_ZFS_DRIVER_MODE` (`fake`, unchanged default, or
  `real`) — mirrors the existing `ATLAS_CEPH_DRIVER_MODE` Fake/Real split.
- Real NFS runs `showmount -e` to confirm the server is reachable and get its real export list; a
  configured export the server doesn't have is dropped, never fabricated. Per-export capacity comes
  from `df` when the export is already locally mounted, `None` otherwise.
- Real ZFS runs `zpool list -Hp`/`zfs list -Hp` locally on the gateway's own host (no remote/SSH
  support yet); a zpool that isn't actually locally importable is dropped, never fabricated.
- Both real drivers propagate a real error, never a silent fake-data fallback, when the target is
  unreachable. Helm chart gained `nfs.driverMode`/`zfs.driverMode` (default `fake`).

### Added — Cross-replica rate limiting

- `RateLimiter::allow()` stays synchronous and database-free (still safe to call from the gRPC
  path's `tonic::Interceptor`); cluster awareness now comes from a separate periodic background
  task (`ATLAS_RATE_LIMIT_SYNC_SECS`, default 2s) that syncs each replica's per-window count
  through a new `rate_limit_counters` table. An actor already over budget cluster-wide is denied on
  the next local check, even if that replica's own count hasn't hit the limit yet — eventually
  consistent within one sync interval. No effect on a single-replica SQLite deployment.

### Added — Atlas Ops Advisor

- Added `POST /api/atlas/v1/ai/advisor`: explainable risk scoring and prioritized, read-only
  runbooks from Atlas capacity, forecasts, recovery telemetry, alerts, and recent job failures.
- Added an optional OpenAI-compatible summary provider with HTTPS enforcement, bounded context and
  output, prompt-injection resistance, deterministic fallback, operator RBAC, and audit logging.
- Added local/provider mode documentation and unit plus REST/RBAC regression coverage.
- Added a Storage Center **Ops Advisor** page with question presets, explicit local/auto/LLM
  controls, risk visualization, evidence cards, and a prioritized non-executing runbook.
- Added `GET /ai/incidents` to correlate related alerts and recent failures into explainable
  incident families with bounded confidence and visible source signals.
- Added `POST /ai/what-if` plus console controls to compare baseline risk with capacity, growth,
  alert-resolution, and recovery-completion scenarios without changing live inventory.
- Added `GET /ai/anomalies` with model-free median/MAD detection for capacity, I/O, job, and alert
  surges; the console exposes explainable scores and adjustable sensitivity.
- `GET /ai/anomalies` now reports `telemetry_status` (`fresh`/`stale`/`unavailable`) and
  `latest_sample_age_minutes`, pausing detection with a warning when the latest sample is over
  15 minutes old or missing/invalid — an old spike is never presented as a current incident.
- Added `list_incidents`, `detect_anomalies`, and `what_if_capacity` MCP tools alongside
  `ops_advisor`, sharing one code path with their REST counterparts so the MCP edge can't drift;
  `GET /ai/incidents` also gained an opt-in `?mode=` narrative (local by default) reusing the
  advisor's existing OpenAI-compatible provider.

## [0.3.0] — 2026-09-14

### Changed — Dual license (AGPL-3.0 + ACL); remove trial JWT gate

- Open-source under [AGPL-3.0](https://github.com/zyvorai/atlas/blob/v0.3.0/LICENSE)
  ; commercial track via
  [Atlas Commercial License (ACL)](https://github.com/zyvorai/atlas/blob/v0.3.0/COMMERCIAL_LICENSE.md).
  The license notes that applied to this tag are [docs/LICENSING.md at v0.3.0](https://github.com/zyvorai/atlas/blob/v0.3.0/docs/LICENSING.md), not the current license document.
- Removed Ed25519 JWT trial stack: `atlas-license`, `atlas-license-tool`, gateway
  `license_middleware` / `GET /license/status`, `LicenseBanner`, deploy Secret wiring, and
  `ATLAS_LICENSE_ENFORCE`. AGPL self-host is ungated (same model as Aurora).
- Per-file `SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Atlas-Commercial` headers;
  [`LICENSES/` at v0.3.0](https://github.com/zyvorai/atlas/tree/v0.3.0/LICENSES), [`NOTICE`](https://github.com/zyvorai/atlas/blob/v0.3.0/NOTICE), [`CLA.md`](https://github.com/zyvorai/atlas/blob/v0.3.0/CLA.md), [`DCO.md`](https://github.com/zyvorai/atlas/blob/v0.3.0/DCO.md);
  `make headers` / CI license-header lint.

### Added — Relay product ownership

- Document `relay` as an Atlas product consumer in `docs/PRODUCTS.md` (`owner.product=relay`,
  `resource_type=database`, `role=data_disk`). Relay keeps its Postgres ledger; Atlas provisions
  the data PVC and optional RGW backups. Implementation lives in the Relay repo
  (`docs/ATLAS_STORAGE.md`, `scripts/atlas-provision-relay-storage.sh`).

### Added — Apple.com-style console redesign

- Redesigned the React console (side rail, top nav, all 32 routes across 5 page templates) to a
  light/dark Apple product-page aesthetic, layered on top of the existing "Soundings"
  bathymetric UI identity. Verified live against the real-Ceph gateway.

### Added — GitHub-native CI/CD and supply-chain hardening

- Dependabot (cargo/npm ×2/github-actions/docker), CODEOWNERS, issue/PR templates, `SECURITY.md`.
- CodeQL (JavaScript/TypeScript + Rust), `dependency-review` on PRs, OSSF Scorecard, PR-title
  and PR-labeler checks.
- `cargo-llvm-cov` / `vitest --coverage` as CI-artifact-only coverage (no external service).
- `rust-toolchain.toml` + `.nvmrc` pin the Rust and Node versions CI already resolves to.
- Every GitHub Action pinned to a commit SHA; every Docker base image pinned to a `sha256`
  digest; `npm install -g npm@<exact>` in both Dockerfiles.
- `docker-publish.yml` (GHCR push + keyless cosign signing + CycloneDX SBOM + Trivy scan) and
  `release.yml` (CHANGELOG-driven GitHub Releases + cross-platform `atlasctl` binaries + UI dist
  bundle), both gated on `v*` tags.
- Branch protection on `main`: required status checks, admin bypass preserved.

### Fixed — Security hardening

- Legacy `sha256$...` password hashes now upgrade to Argon2 transparently on successful login.
- Audit-log export refuses plaintext HTTP (loopback exempted for tests) — compliance-sensitive
  data no longer leaves the process over an unencrypted connection even if misconfigured.
- `cargo-deny` was silently scoped to `--all-features` by its GitHub Action's own default,
  defeating `deny.toml`'s documented default-features-only intent; corrected.
- Dependency bumps for known advisories surfaced once the above was fixed: `chacha20`, `h2`,
  `rustls` (RUSTSEC-2026-0285, published mid-development — TLS 1.3 handshake messages accepted
  across encryption level boundaries).

### Changed — README, docs site, social card

- Rewrote `README.md`: tech-stack badges, architecture diagram, "Why Atlas" comparison, Star
  History chart, new hero social card (`docs/social/atlas-share-card.svg`/`.png`, hand-authored
  from the project's own design tokens).
- Removed `Co-Authored-By` trailers from the full git history.

## [0.2.0] — 2026-08-25

### Added — Trial/licensing (Ed25519-signed JWT)

- Same design as sibling Zyvor products Veyron (`trial.rs`) and Aurora
  (`gtm_api.middleware.license`): a signed token carries who it was issued to and when it
  expires, verified against an embedded public key — no server-side clock, so deleting local
  state can't extend a trial. New `atlas-license` crate (verify/status, product tag
  `atlas-trial`) and `atlas-license-tool` (sales-only `keygen`/`issue` CLI).
- Gateway wiring: `license_middleware` gates the bearer-protected API with `402` once a trial
  expires; `GET /license/status` stays reachable alongside `/auth/login` and `/auth/oidc/*`
  so an expired install can still show *why*. `LicenseBanner.tsx` in the console UI.
  `Config::license_enforce` defaults to enforced (matching Aurora); local dev
  (`make run`/`make run-databridge`) and both `deploy/k8s/atlas-gateway*.yaml` manifests
  explicitly opt out until a real customer token exists. See `docs/LICENSING.md`.
- `Config::validate_for_start()` now warns (non-fatally) at boot if enforcement is on with no
  locatable token, instead of silently 402ing every protected route with no signal.

### Fixed — Cross-tenant write vulnerability across volumes, buckets, and direct RBD

A real, exploitable pre-existing gap: the tenant-scoping refactor (`require_tenant`/
`tenant_scope` in `auth.rs`) was applied to read handlers but never propagated to write
handlers. A tenant-scoped operator could create a volume or RBD image attributed to (and
quota-charged against) a *different* tenant, or expand/snapshot/clone/restore/resize/migrate/
flatten any tenant's volume or RBD image by id, or delete/prune/download any tenant's bucket,
backup, or bucket object — including minting a presigned S3 download URL for another tenant's
backup data. Fixed at every affected call site in `volumes.rs`, `object_store.rs`, and
`rbd.rs`; centralized in `object_store.rs`'s shared `bucket_s3_target()` helper so every object
operation is covered by one check. Admin-only operations are unchanged (admin is deliberately
global everywhere else in this codebase). New regression test
`operator_cannot_write_across_tenants` in `tenant_isolation.rs`.

### Added — UI lint, component tests, and CI gates

- `eslint.config.js` (flat config) for the gateway console — previously had none. CI now runs
  `npm run lint` + `npm run test` + `npm audit --audit-level=high` (previously only
  `npm run build`); the audit gate found and fixed 2 pre-existing high-severity advisories
  (nanoid, react-router) via a non-breaking patch bump.
- First component tests (`@testing-library/react` + jsdom) — `LicenseBanner.test.tsx`, guarding
  the licensed/expired/days-remaining states after that component shipped with zero tests and
  one real bug (see below) caught only by manual live verification.

### Fixed — License status couldn't distinguish "expired" from "never had a token"

Caught during live verification of the trial/licensing feature above, before it shipped:
`GET /license/status` reported an expired-but-authentically-signed token identically to no
token being present at all (`trial_expired: false` either way), because `jsonwebtoken`'s
built-in `validate_exp` rejected the token before its claims could be inspected. Since
`LicenseBanner.tsx`'s render logic branches on `trial_expired`, this would have silently kept
the "your trial has ended" message from ever appearing. Fixed by deferring expiry checking to
`atlas-license::status()` (which has the real `exp` claim to work from) instead of
`jsonwebtoken`'s decode-time rejection; regression-tested on both the Rust and TypeScript sides.

### Fixed — Real MySQL DataBridge CDC, unrunnable end-to-end before this pass

Live-verified `discover → full-load → cdc/start → validate` against a real Percona edge and a
real Kafka/Strimzi/Debezium stack for the first time; the code path had never been run against
live infra. Found and fixed 8 real bugs: `mysql_operator.rs`'s PXC CR builder never set
`allowUnsafeConfigurations` (blocks a single-node edge from ever reporting `ready`); `loader.rs`'s
`mysqldump` pipeline was missing `CREATE DATABASE` (target db doesn't exist yet), `--no-tablespaces`
(source creds lack `PROCESS`), `--skip-add-locks` (PXC's `pxc_strict_mode` rejects `LOCK TABLES`),
and `--set-gtid-purged=OFF` (conflicts with the edge's own GTID set); `streaming.rs`'s
`connect_spec()` used Strimzi's ~90s-to-kill default probe, too tight for a Debezium+JDBC Connect
image to boot; `streaming.rs`'s Debezium source config was missing `time.precision.mode: connect`;
`deploy/databridge/connect/Dockerfile` pinned Debezium 3.0.8.Final against a Kafka 4.3.0 base
image whose client library removed a method 3.0.8's schema-history recovery depends on
(`NoSuchMethodError`) — bumped to 3.3.0.Final. See `docs/DATABRIDGE.md` for two further
non-code operational findings surfaced getting a row to actually land on the edge: a failed
sink message permanently poisons its Kafka consumer offset (a task restart alone never skips
past it), and Debezium unconditionally encodes MySQL `TIMESTAMP` columns (not `DATETIME`) as
ISO-8601 strings the JDBC sink can't bind — a genuine open gap for any real schema using
`TIMESTAMP`, not yet fixed.
