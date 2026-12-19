<!-- Copyright (c) 2026 ZyvorAI Labs Private Limited. -->
<!-- SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0 -->
# Atlas Architecture

Atlas is a storage **control plane**: a stable API in front of pluggable storage backends.
Its job is to let every Zyvor product consume storage by *intent* while Atlas owns the messy
parts — backend drivers, discovery, normalized inventory, ownership mapping, and audit.

## Why a control plane (and not per-product Ceph clients)

Before Atlas, storage logic was scattered: `hyper2kvm` shipped its own ceph-csi StorageClasses,
`machina` shelled out to `rbd`, `v9s` drove raw PVCs, and everyone else passed a bare
`storage_class` string. That duplicates logic and couples every product to Ceph.

Atlas centralizes it:

- **One API** — products never talk to Ceph directly.
- **Pluggable drivers** — Ceph, NFS, ZFS, Longhorn, and macOS (`diskutil`, local or via a per-Mac agent; `docs/MACOS.md`), each with a fake (fixture,
  zero-dependency default) and real mode where applicable; SAN/cloud backends later, with no
  product changes. Object storage defaults to Ceph RGW; any S3-compatible endpoint is usable as a
  bring-your-own backend via `atlas-driver-rgw` (Atlas dropped its first-party RustFS integration —
  see `docs/RUSTFS.md`).
- **Backend-agnostic model** — a `StorageVolume` may be backed by RBD now and SAN tomorrow.
- **Ownership + audit** — every volume maps to product/resource/tenant/policy/pool/cluster.
- **Explainable AI Ops Advisor** — deterministic risk scoring, incident correlation, what-if
  capacity planning, and anomaly detection layered on the same inventory. The advisor response
  stays `can_execute: false`. `silence_alert` and `create_snapshot` set that flag on the action
  and run only through a separate two-person propose/confirm. The gateway exposes it, plus inventory, I/O risk, DR and job state, as 51
  read-only MCP tools (and three opt-in guarded writes, `create_snapshot`, `ack_alert` and `silence_alert`); the `atlas-io` agent serves 10 more at its
  own authenticated `/mcp` — see [MCP.md](MCP.md) and [AI_ADVISOR.md](AI_ADVISOR.md).

## Crate topology

```
atlas-api-types  ──────────────━ (DTOs: the shared contract)
        ▲                      │
        │                      ▼
atlas-common            atlas-driver-core ──► StorageDriver trait, DriverError, DriverRegistry
(config/error/ids)              ▲   ▲   ▲   ▲
        ▲                       │   │   │   │
        │            ┌──────────┘   │   │   └──────────┐
        │      atlas-driver-ceph    │   │         atlas-driver-k8s
        │      (real + fake)        │   │         (live StorageClass/PVC/PV)
        │            │       atlas-driver-nfs  atlas-driver-zfs
        │            │       (real + fake)     (real + fake)
        │            ▼
        │      atlas-driver-rgw (S3 client for RGW buckets/backups)
        │            ▲
        │      atlas-jobs (async job engine)  atlas-policy (intent → placement)
        │            ▲
        │      atlas-inventory (AnyPool model + audit: SQLite or Postgres)
        │            ▲
        │      atlas-discovery (driver → inventory)   atlas-monitor (alert rules + metrics scrape)
        │            ▲
        └───── atlas-gateway (axum server: state, auth, routes, ai.rs, mcp.rs)  ◄── atlasctl
                     ▲
               atlas-databridge (DB/object migration control plane, layered on the same job engine)
```

Dependency rule: the gateway and discovery worker depend only on the **`StorageDriver` trait**,
never on a concrete backend. Adding a backend = implementing the trait + registering it.

**DataBridge** (`atlas-databridge`) layers a cloud-to-edge DB migration control plane on the same
foundation — it reuses the job engine, inventory (`migrations/0011_databridge.sql`), gateway, and
console, adds source connectors + operator/Debezium CR builders, and a periodic **reconciler** (mirrors
`spawn_scheduler`) that advances long-running pipeline work (edge CR readiness, full-load/validation
Jobs, CDC health). It calls Atlas to provision Ceph-backed storage for the edge databases. See
[DATABRIDGE.md](DATABRIDGE.md).

**`atlas-io`** is a separate, optional node agent (`atlas-io-agent`) — deliberately *not* a crate the
gateway depends on, so the control plane never needs `CAP_BPF`/`CAP_PERFMON`. It runs its own HTTP API
(`/io/{health,summary,histograms,workloads,rca,leases,coverage,native,poll}`, `/metrics`) that the
gateway or an operator can poll; fake bio source by default, real CO-RE `block_rq_*` attach behind the
`bpf` feature (latency, queue time, pid/cgroup attribution, kernel-aggregated Atlas Native I/O; if
the host kernel is older than the program needs, it stays on the fake source and reports why).
See [IO.md](IO.md).

## Drivers

| Backend | Crate | What it does | Notes |
|---------|-------|--------------|-------|
| Ceph RBD / CephFS | `atlas-driver-ceph` | CSI PVC/PV/VolumeSnapshot via Kubernetes | Default for `production`/`database`/`shared` policies |
| Ceph RGW (object) | `atlas-driver-rgw` | Generic SigV4 S3 client (`S3Target`) for bucket/object CRUD, presigned URLs, Object Lock (bucket config + per-object retention/legal hold). Gateway exposes `GET /buckets/{id}/object-lock` and per-object retention/legal-hold endpoints. Named intents (`immutable-medical-images`, `audit-logs-7y`, …) map to mode + retention days. See [`OBJECT_LOCK.md`](OBJECT_LOCK.md). | Default backend for `POST /buckets` (`bkd_ceph_lab`, via Rook `ObjectBucketClaim`). Supports `object_lock` + `object_lock_mode` + `default_retention_days` at create time, or a `policy` intent. Also used for any bring-your-own S3-compatible endpoint (MinIO, Garage, AWS, a customer-run RustFS) — see `docs/RUSTFS.md` for the history of Atlas's now-removed first-party RustFS integration. |
| NFS | `atlas-driver-nfs` | NFS exports | |
| ZFS | `atlas-driver-zfs` | Local ZFS datasets | Remote ZFS not yet supported |
| Longhorn | `atlas-driver-longhorn` | Longhorn volumes | |
| Atlas Native | `atlas-driver-native` | Atlas Native block + filesystem | |
| SAN / Cloud | `atlas-driver-san`, `atlas-driver-cloudblock` | Future | |
| macOS | `atlas-mac-agent` | diskutil / APFS | |

## Intent policies

Products request an *intent* (`production`, `database`, `shared`, `development`, `ai`). Atlas resolves it to a StorageClass, access mode, and volume mode. Object-storage intents (`immutable-medical-images`, `audit-logs-7y`, `clinical-notes-3y`, `worm-backup`) map to S3 Object Lock mode and default retention days. See `crates/atlas-policy` and `docs/OBJECT_LOCK.md`.

## Object storage flow

1. `POST /buckets` (or `atlasctl create-bucket`)
2. Job creates Rook `ObjectBucketClaim`
3. If object lock or a named policy is requested, the unlocked bucket is deleted and recreated with `x-amz-bucket-object-lock-enabled`, then `PutBucketObjectLockConfiguration` is applied
4. Inventory records the bound bucket
5. Per-object retention and legal hold are available via gateway routes

See `docs/OBJECT_LOCK.md` for the full API and CLI reference.
