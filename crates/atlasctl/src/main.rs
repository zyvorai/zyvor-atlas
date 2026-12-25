// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! `atlasctl` — a thin REST client for the Atlas gateway.

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

mod checkpoint;
mod jobwait;

#[derive(Parser)]
#[command(name = "atlasctl", version, about = "Atlas storage control-plane CLI")]
struct Cli {
    /// Gateway base URL.
    #[arg(long, env = "ATLAS_BASE_URL", default_value = "http://127.0.0.1:5110")]
    base_url: String,

    /// Optional bearer token (when the gateway has auth enabled).
    #[arg(long, env = "ATLAS_TOKEN")]
    token: Option<String>,

    /// Observe-first I/O agent base URL (`atlas-io-agent`, not the gateway).
    #[arg(long, env = "ATLAS_IO_URL", default_value = "http://127.0.0.1:5111")]
    io_url: String,

    /// Seconds to follow a job the gateway queued: a failed or cancelled job exits 1. A job still
    /// unfinished after that exits 0 with a notice on stderr. 0 returns as soon as it is queued.
    #[arg(long, env = "ATLAS_WAIT_SECS", default_value_t = 30, global = true)]
    wait_secs: u64,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// GET /health
    Health,
    /// GET /readyz — readiness deep-check (DB + driver + k8s)
    Ready,
    /// GET /doctor — operator one-pager (ready + inventory + alerts + jobs)
    Doctor,
    /// GET /api/atlas/v1/support-bundle (admin) — redacted diagnostics as one JSON document
    SupportBundle {
        /// Write to this file instead of stdout. It must not exist yet; only you can read it.
        #[arg(long, short)]
        output: Option<std::path::PathBuf>,
    },
    /// GET /version
    Version,
    /// GET /api/atlas/v1/backends
    Backends,
    /// GET /api/atlas/v1/backends/summary — per-backend breakdown (type, counts, capacity)
    BackendsSummary,
    /// POST /api/atlas/v1/backends/{id}/discover (default backend: bkd_ceph_lab)
    Discover {
        #[arg(default_value = "bkd_ceph_lab")]
        backend: String,
    },
    /// GET /api/atlas/v1/clusters
    Clusters,
    /// GET /api/atlas/v1/pools
    Pools,
    /// GET /api/atlas/v1/osds
    Osds,
    /// GET /api/atlas/v1/osd-replacements/plan — which OSD, host and device a replacement affects
    OsdReplacePlan { osd_id: i64 },
    /// POST /api/atlas/v1/osd-replacements — start a guided disk replacement (admin)
    OsdReplaceStart {
        osd_id: i64,
        /// Typed phrase from `osd-replace-plan`: "replace osd.N on HOST"
        #[arg(long)]
        confirm: String,
    },
    /// GET /api/atlas/v1/osd-replacements
    OsdReplacements,
    /// GET /api/atlas/v1/osd-replacements/{id} — current step, instructions and safety check
    OsdReplaceShow { id: String },
    /// POST /api/atlas/v1/osd-replacements/{id}/advance — run or acknowledge the current step
    OsdReplaceAdvance {
        id: String,
        /// The step `osd-replace-show` reports
        #[arg(long)]
        step: String,
        /// Typed phrase, for steps that need one
        #[arg(long, default_value = "")]
        confirm: String,
    },
    /// POST /api/atlas/v1/osd-replacements/{id}/abort — stop a replacement (undoes nothing)
    OsdReplaceAbort {
        id: String,
        /// "abort osd.N"
        #[arg(long)]
        confirm: String,
    },
    /// GET /api/atlas/v1/volumes (--limit 1-1000 / --offset page it; a footer on stderr shows N of TOTAL)
    Volumes {
        /// Page size, 1-1000 (default: the whole list)
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1000))]
        limit: Option<u32>,
        /// Rows to skip before the page
        #[arg(long)]
        offset: Option<u32>,
    },
    /// GET /api/atlas/v1/storage-classes (live from Kubernetes)
    StorageClasses,
    /// GET /api/atlas/v1/metrics/summary
    Metrics,
    /// GET /api/atlas/v1/alerts (optionally filter by --state open|resolved)
    Alerts {
        #[arg(long)]
        state: Option<String>,
    },
    /// GET /api/atlas/v1/metrics/ceph (latest scraped Ceph metrics; --prefix to filter)
    CephMetrics {
        #[arg(long)]
        prefix: Option<String>,
    },
    /// GET /api/atlas/v1/ceph/status — live `ceph status` (health, quorum, osdmap, pgmap, I/O)
    CephStatus,
    /// GET /api/atlas/v1/ceph/osd-tree — the CRUSH hierarchy (roots → hosts → OSDs)
    CephOsdTree,
    /// GET /api/atlas/v1/ceph/osd-df — per-OSD utilization (size/used/avail/%, PG count)
    CephOsdDf,
    /// GET /api/atlas/v1/ceph/devices — drives Ceph tracks and the ones predicted to fail soon
    CephDevices,
    /// GET /api/atlas/v1/ceph/nvme — NVMe wear, media errors and spare from SMART scrapes
    CephNvme,
    /// GET /api/atlas/v1/ceph/nvmeof — Rook NVMe-oF gateways, their pods and NVMe-oF StorageClasses
    CephNvmeof,
    /// POST /api/atlas/v1/ceph/nvmeof/namespaces — provision a new NVMe-oF namespace: a PVC from an
    /// NVMe-oF StorageClass (admin; `--yes` confirms)
    CephNvmeofCreate {
        name: String,
        /// An `nvmeof.csi.ceph.com` StorageClass (see `ceph-nvmeof`).
        #[arg(long)]
        storage_class: String,
        /// Size in GiB.
        #[arg(long, default_value_t = 2)]
        size_gib: i64,
        #[arg(long, default_value = "default")]
        namespace: String,
        #[arg(long, default_value = "tenant_default")]
        tenant: String,
        #[arg(long)]
        yes: bool,
    },
    /// GET /api/atlas/v1/ceph/osd-objectstore — each OSD's object store and Ceph version
    CephOsdObjectstore,
    /// GET /api/atlas/v1/ceph/sizing — NVMe hosts against the CPU/RAM rule of thumb
    CephSizing,
    /// GET /api/atlas/v1/io/ai — heuristic AI I/O shape per device, via the gateway's atlas-io agent
    IoAi,
    /// GET /api/atlas/v1/io/gpu — GPU utilisation vs storage latency, via the gateway's atlas-io agent
    IoGpu,
    /// GET /api/atlas/v1/ceph/df — cluster + per-pool capacity/usage/objects
    CephDf,
    /// GET /api/atlas/v1/metrics/history — persisted capacity/IO/job time-series (--minutes)
    History {
        #[arg(long, default_value_t = 60)]
        minutes: i64,
    },
    /// GET /api/atlas/v1/metrics/forecast — least-squares days-until-full projection (--minutes)
    Forecast {
        #[arg(long, default_value_t = 1440)]
        minutes: i64,
    },
    /// GET /api/atlas/v1/capacity/forecast — time-to-full with trend and confidence from stored history
    CapacityForecast {
        #[arg(long, default_value_t = 10080)]
        minutes: i64,
    },
    /// POST /api/atlas/v1/capacity/forecast — time-to-full per pool from a JSON file of usage samples
    CapacityForecastFile { file: String },
    /// GET /api/atlas/v1/dr/readiness — DR readiness score and explicit gaps (read-only)
    DrReadiness {
        #[arg(long)]
        target_rpo_secs: Option<i64>,
        #[arg(long)]
        drill_max_age_days: Option<i64>,
    },
    /// POST /api/atlas/v1/maintenance/scrub-plan — dry-run scrub ordering from a JSON file (starts nothing)
    ScrubPlan { file: String },
    /// GET /api/atlas/v1/snapshots/hygiene — orphan, failed, stuck, over-retained, old and lock-expiry snapshot findings (read-only)
    SnapshotHygiene {
        #[arg(long)]
        stale_days: Option<i64>,
        #[arg(long)]
        max_per_volume: Option<i64>,
        #[arg(long)]
        lock_warn_days: Option<i64>,
        #[arg(long)]
        stuck_minutes: Option<i64>,
    },
    /// GET /api/atlas/v1/tenants/quota-headroom — every tenant's usage against its quota, most urgent first
    QuotaHeadroom {
        #[arg(long)]
        warn_percent: Option<f64>,
        #[arg(long)]
        critical_percent: Option<f64>,
    },
    /// GET /api/atlas/v1/schedules/coverage — volumes with no enabled schedule, orphan/stalled/disabled schedules
    ScheduleCoverage {
        #[arg(long)]
        min_keep: Option<i64>,
        #[arg(long)]
        overdue_intervals: Option<i64>,
    },
    /// Explain Ceph health-check codes: --codes A,B (GET), or --file with `ceph health detail -f json` or {"codes":[..]} (POST); neither lists the table
    CephHealthExplain {
        #[arg(long)]
        codes: Option<String>,
        #[arg(long)]
        file: Option<String>,
    },
    /// GET /metrics — Atlas's own state in Prometheus text-exposition format
    SelfMetrics,
    /// GET /api/atlas/v1/policies
    Policies,
    /// POST /api/atlas/v1/volumes/{id}/schedule — periodic snapshots for a volume
    ScheduleSnapshots {
        volume_id: String,
        #[arg(long)]
        interval_secs: i64,
        #[arg(long, default_value_t = 0)]
        keep: i64,
    },
    /// POST /api/atlas/v1/volumes/{id}/schedule — periodic backups to a bucket
    ScheduleBackups {
        volume_id: String,
        #[arg(long)]
        bucket_id: String,
        #[arg(long)]
        interval_secs: i64,
        #[arg(long, default_value_t = 0)]
        keep: i64,
        #[arg(long, default_value = "data")]
        mode: String,
    },
    /// GET /api/atlas/v1/schedules (optionally --volume-id)
    Schedules {
        #[arg(long)]
        volume_id: Option<String>,
    },
    /// DELETE /api/atlas/v1/schedules/{id}
    DeleteSchedule { id: String },
    /// POST /api/atlas/v1/auth/tokens — mint a service-account JWT (admin)
    IssueToken {
        subject: String,
        #[arg(long, default_value = "viewer")]
        role: String,
        #[arg(long, default_value_t = 3600)]
        ttl_secs: u64,
        /// Scope the token to this MCP tool (repeat for several). A scoped token works only on the
        /// MCP edge, never on REST, gRPC or /metrics.
        #[arg(long = "tool")]
        tools: Vec<String>,
        /// Resource scope: a volume id or glob (`*` matches anything) the token may name (repeat).
        /// Any scope makes the token MCP-only and denies every resource not listed.
        #[arg(long = "volume")]
        volumes: Vec<String>,
        /// Snapshot id or glob the token may name (repeat).
        #[arg(long = "snapshot")]
        snapshots: Vec<String>,
        /// Workspace id or glob the token may name (repeat), e.g. `ws_*`.
        #[arg(long = "workspace")]
        workspaces: Vec<String>,
        /// Path or glob the token may name in a `path`/`paths` tool argument (repeat).
        #[arg(long = "path")]
        paths: Vec<String>,
        /// Budget: the most bytes (sum of `max_bytes`) of live workspaces this agent may hold.
        #[arg(long)]
        workspace_bytes: Option<i64>,
    },
    /// POST /api/atlas/v1/rbd-usage/refresh — recompute used_bytes via rbd du
    RefreshUsage,
    /// GET /api/atlas/v1/rbd-images?pool= — list raw RBD images in a pool
    RbdImages {
        #[arg(long)]
        pool: Option<String>,
    },
    /// POST /api/atlas/v1/rbd-images — provision a raw RBD image (bypassing CSI)
    CreateRbdImage {
        name: String,
        #[arg(long, default_value_t = 1)]
        size_gib: i64,
        #[arg(long)]
        pool: Option<String>,
    },
    /// DELETE /api/atlas/v1/rbd-images/{pool}/{image}
    DeleteRbdImage { pool: String, image: String },
    /// POST /api/atlas/v1/rbd-images/{pool}/{image}/clone — COW clone (golden image)
    CloneRbdImage {
        pool: String,
        image: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        snap: Option<String>,
    },
    /// POST /api/atlas/v1/rbd-images/{pool}/{image}/resize — grow a raw RBD image
    ResizeRbdImage {
        pool: String,
        image: String,
        #[arg(long)]
        size_gib: i64,
    },
    /// POST /api/atlas/v1/rbd-images/{pool}/{image}/flatten — detach a clone from its parent
    FlattenRbdImage { pool: String, image: String },
    /// GET/POST /api/atlas/v1/rbd-images/{pool}/{image}/snapshots (--name to create)
    RbdSnaps {
        pool: String,
        image: String,
        #[arg(long)]
        name: Option<String>,
    },
    /// POST /api/atlas/v1/rbd-images/{pool}/{image}/rollback — roll back to a snapshot
    RollbackRbdImage {
        pool: String,
        image: String,
        #[arg(long)]
        snap: String,
    },
    /// GET /api/atlas/v1/buckets/{id}/stats — RGW usage + quota
    BucketStats { id: String },
    /// GET /api/atlas/v1/buckets/{id}/objects (optional --prefix)
    BucketObjects {
        id: String,
        #[arg(long)]
        prefix: Option<String>,
    },
    /// GET /api/atlas/v1/tenants — overview of tenants (usage + quota)
    Tenants,
    /// GET /api/atlas/v1/volumes/{id}/bindings — product ownership for a volume
    VolumeBindings { id: String },
    /// GET /api/atlas/v1/owners/{id}/workflows — recorded owner intents (newest first)
    OwnerWorkflows { id: String },
    /// GET /api/atlas/v1/volumes/{id}/labels
    VolumeLabels { id: String },
    /// PUT /api/atlas/v1/volumes/{id}/labels — merge one label (--key --value)
    SetVolumeLabel {
        id: String,
        #[arg(long)]
        key: String,
        #[arg(long)]
        value: String,
    },
    /// GET /api/atlas/v1/audit — query the audit trail (filters + --limit)
    Audit {
        #[arg(long)]
        actor: Option<String>,
        #[arg(long)]
        action: Option<String>,
        #[arg(long)]
        resource_type: Option<String>,
        #[arg(long)]
        resource_id: Option<String>,
        /// Only rows made under this agent run id (X-Atlas-Run-Id)
        #[arg(long)]
        run_id: Option<String>,
        #[arg(long, default_value_t = 100)]
        limit: i64,
    },
    /// GET /api/atlas/v1/tenants/{id}/policies — a tenant's intent overrides
    TenantPolicies { tenant_id: String },
    /// PUT /api/atlas/v1/tenants/{id}/policies/{intent} — override an intent's placement (admin)
    SetTenantPolicy {
        tenant_id: String,
        intent: String,
        #[arg(long)]
        storage_class: String,
        #[arg(long, default_value = "ReadWriteOnce")]
        access_mode: String,
        #[arg(long, default_value = "Filesystem")]
        volume_mode: String,
    },
    /// GET /api/atlas/v1/tenants/{id}/quota — a tenant's quota + usage
    Quota { tenant_id: String },
    /// PUT /api/atlas/v1/tenants/{id}/quota — set a tenant's quota (0 = unlimited)
    SetQuota {
        tenant_id: String,
        #[arg(long, default_value_t = 0)]
        max_bytes: i64,
        #[arg(long, default_value_t = 0)]
        max_volumes: i64,
    },
    /// GET /api/atlas/v1/jobs  (or a single job with an id); newest first, 100 by default
    Jobs {
        id: Option<String>,
        /// Only jobs in this state (queued|running|succeeded|failed|cancelled)
        #[arg(long)]
        state: Option<String>,
        /// Page size, 1-1000
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1000))]
        limit: Option<u32>,
        /// Rows to skip before the page
        #[arg(long)]
        offset: Option<u32>,
    },
    /// POST /api/atlas/v1/jobs/{id}/cancel — admin escape hatch for a wedged job (409 if terminal)
    CancelJob { id: String },
    /// GET /api/atlas/v1/snapshots (--limit 1-1000 / --offset page it; a footer on stderr shows N of TOTAL)
    Snapshots {
        /// Page size, 1-1000 (default: the whole list)
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=1000))]
        limit: Option<u32>,
        /// Rows to skip before the page
        #[arg(long)]
        offset: Option<u32>,
    },
    /// POST /api/atlas/v1/volumes — create a volume: a Ceph-backed PVC by default, or directly on
    /// another backend with `--backend` (e.g. `bkd_native`)
    CreateVolume {
        name: String,
        /// Size in GiB (atlas-native filesystems have no size limit and ignore it).
        #[arg(long, default_value_t = 2)]
        size_gib: i64,
        /// `block` or `filesystem`.
        #[arg(long, default_value = "block")]
        kind: String,
        /// Create on this backend instead of provisioning a PVC.
        #[arg(long)]
        backend: Option<String>,
        #[arg(long, default_value = "database")]
        policy: String,
        #[arg(long, default_value = "default")]
        namespace: String,
        #[arg(long, default_value = "tenant_default")]
        tenant: String,
    },
    /// POST /api/atlas/v1/volumes/{id}/snapshots
    SnapshotVolume {
        volume_id: String,
        #[arg(long)]
        name: Option<String>,
    },
    /// DELETE /api/atlas/v1/volumes/{id} (admin; production-class volumes also need `--yes`)
    DeleteVolume {
        id: String,
        /// Confirm the deletion of a production-class (protected) volume.
        #[arg(long)]
        yes: bool,
    },
    /// POST /api/atlas/v1/snapshots/{id}/clone
    CloneSnapshot {
        snapshot_id: String,
        #[arg(long)]
        name: String,
        #[arg(long)]
        namespace: Option<String>,
    },
    /// POST /api/atlas/v1/snapshots/{id}/restore
    RestoreSnapshot {
        snapshot_id: String,
        #[arg(long)]
        name: Option<String>,
    },
    /// DELETE /api/atlas/v1/snapshots/{id}  (use --force if it has dependents)
    DeleteSnapshot {
        id: String,
        #[arg(long)]
        force: bool,
    },
    /// POST /api/atlas/v1/snapshots/{id}/lock  (WORM: cannot be deleted until it expires; atlas-native)
    LockSnapshot {
        id: String,
        /// Retention in seconds from now; a lock can be extended, never shortened.
        #[arg(long)]
        retain_secs: u64,
    },
    /// GET /api/atlas/v1/kv-cache  (registered inference KV-cache locations)
    KvCaches,
    /// POST /api/atlas/v1/kv-cache  (register a bucket prefix; deletes nothing)
    KvCacheAdd {
        name: String,
        #[arg(long)]
        bucket_id: String,
        /// Key prefix ending in '/'.
        #[arg(long)]
        prefix: String,
        /// Size target for cleanup; 0 = none.
        #[arg(long, default_value_t = 0)]
        max_bytes: i64,
        /// Cleanup evicts objects written longer ago than this; 0 = none.
        #[arg(long, default_value_t = 0)]
        max_age_secs: i64,
        /// Engine Prometheus endpoint for the hit rate (platform admin).
        #[arg(long)]
        metrics_url: Option<String>,
    },
    /// PUT /api/atlas/v1/kv-cache/{id}
    KvCacheSet {
        id: String,
        #[arg(long)]
        max_bytes: Option<i64>,
        #[arg(long)]
        max_age_secs: Option<i64>,
        #[arg(long)]
        metrics_url: Option<String>,
        /// Turn scheduled cleanup on or off (off by default).
        #[arg(long)]
        auto_cleanup: Option<bool>,
        /// Seconds between scheduled runs (300 to 2592000).
        #[arg(long)]
        cleanup_interval_secs: Option<i64>,
    },
    /// GET /api/atlas/v1/kv-cache/{id}/hard-limit  (the RGW bucket quota, if any)
    KvCacheHardLimit { id: String },
    /// PUT /api/atlas/v1/kv-cache/{id}/hard-limit  (caps the whole bucket; platform admin)
    KvCacheHardLimitSet {
        id: String,
        #[arg(long)]
        max_bytes: i64,
    },
    /// DELETE /api/atlas/v1/kv-cache/{id}/hard-limit  (switches the bucket quota off)
    KvCacheHardLimitRemove { id: String },
    /// DELETE /api/atlas/v1/kv-cache/{id}  (forgets the location; keeps its objects)
    KvCacheRemove { id: String },
    /// GET /api/atlas/v1/kv-cache/{id}/usage
    KvCacheUsage { id: String },
    /// GET /api/atlas/v1/kv-cache/{id}/hit-rate  (from the engine's metrics)
    KvCacheHitRate { id: String },
    /// POST /api/atlas/v1/kv-cache/{id}/cleanup  (dry run unless --apply)
    KvCacheCleanup {
        id: String,
        /// Delete the planned objects. This cannot be undone.
        #[arg(long)]
        apply: bool,
        /// Delete at most this many objects (1-1000).
        #[arg(long)]
        max_delete: Option<usize>,
    },
    /// GET /api/atlas/v1/native/reduction  (atlas-native compression and sharing savings)
    NativeReduction,
    /// GET /api/atlas/v1/native/health  (atlas-native node, group and data-node health, stopped
    /// replicas, rebuild backlog and limits)
    NativeHealth,
    /// GET /api/atlas/v1/workspaces/{id}/changes  (paths a filesystem workspace changed since its
    /// base snapshot; metadata only)
    WorkspaceChanges {
        id: String,
        /// `next_cursor` of the previous page.
        #[arg(long)]
        cursor: Option<String>,
        /// Changes per page, 1 to 10000 (default 1000).
        #[arg(long)]
        limit: Option<u32>,
    },
    /// GET /api/atlas/v1/pools/{id}/dedup-estimate  (what dedup would save; reads data, admin only)
    DedupEstimate {
        pool_id: String,
        /// Stop after examining this many bytes (block-scan backends such as Ceph).
        #[arg(long)]
        max_bytes: Option<u64>,
        /// Seconds before giving up (ZFS's `zdb -S` reads every block).
        #[arg(long)]
        max_secs: Option<u64>,
        /// Queue it as a background job (POST) and print the job; poll it with `atlasctl jobs <id>`.
        #[arg(long)]
        background: bool,
    },
    /// GET /api/atlas/v1/buckets
    Buckets,
    /// DELETE /api/atlas/v1/buckets/{id}  (--force if it still holds backups)
    DeleteBucket {
        id: String,
        #[arg(long)]
        force: bool,
    },
    /// POST /api/atlas/v1/buckets — provision an RGW bucket
    CreateBucket {
        name: String,
        #[arg(long)]
        namespace: Option<String>,
        /// RGW quota: max object count.
        #[arg(long)]
        max_objects: Option<i64>,
        /// RGW quota: max size (e.g. 2G).
        #[arg(long)]
        max_size: Option<String>,
    },
    /// GET /api/atlas/v1/ceph/pools — live CephBlockPool CRs
    CephPools,
    /// POST /api/atlas/v1/ceph/pools — create a CephBlockPool + StorageClass
    CreateCephPool {
        name: String,
        #[arg(long)]
        namespace: Option<String>,
        #[arg(long)]
        storage_class: Option<String>,
        #[arg(long)]
        replicated_size: Option<i64>,
        #[arg(long)]
        failure_domain: Option<String>,
        #[arg(long)]
        device_class: Option<String>,
    },
    /// DELETE /api/atlas/v1/ceph/pools/{name}  (--force if volumes still reference it)
    DeleteCephPool {
        name: String,
        #[arg(long)]
        force: bool,
    },
    /// GET /api/atlas/v1/ceph/filesystems — live CephFilesystem CRs
    CephFilesystems,
    /// POST /api/atlas/v1/ceph/filesystems — create a CephFilesystem (RWX) + StorageClass
    CreateCephFilesystem {
        name: String,
        #[arg(long)]
        namespace: Option<String>,
        #[arg(long)]
        storage_class: Option<String>,
        #[arg(long)]
        data_pool_name: Option<String>,
        #[arg(long)]
        replicated_size: Option<i64>,
    },
    /// DELETE /api/atlas/v1/ceph/filesystems/{name}  (--force if volumes still reference it)
    DeleteCephFilesystem {
        name: String,
        #[arg(long)]
        force: bool,
    },
    /// GET /api/atlas/v1/ceph/object-stores — live CephObjectStore CRs
    CephObjectStores,
    /// POST /api/atlas/v1/ceph/object-stores — create a CephObjectStore (RGW) + StorageClass
    CreateCephObjectStore {
        name: String,
        #[arg(long)]
        namespace: Option<String>,
        #[arg(long)]
        storage_class: Option<String>,
        #[arg(long)]
        replicated_size: Option<i64>,
        #[arg(long)]
        gateway_port: Option<i64>,
        #[arg(long)]
        gateway_instances: Option<i64>,
    },
    /// DELETE /api/atlas/v1/ceph/object-stores/{name}  (--force if buckets still reference it)
    DeleteCephObjectStore {
        name: String,
        #[arg(long)]
        force: bool,
    },
    /// POST /api/atlas/v1/backup-jobs — back up a volume to a bucket
    BackupVolume {
        volume_id: String,
        #[arg(long)]
        bucket_id: String,
        /// "data" (default; exports the RBD image to S3), "incremental" (changes only) or
        /// "manifest" (metadata only).
        #[arg(long, default_value = "data")]
        mode: String,
        /// Retain only the most recent N backups for this volume (0 = config default).
        #[arg(long, default_value_t = 0)]
        keep: i64,
        /// Prune backups older than this many seconds (0 = config default).
        #[arg(long, default_value_t = 0)]
        max_age_secs: i64,
    },
    /// GET /api/atlas/v1/backups
    Backups,
    /// DELETE /api/atlas/v1/backups/{id}
    DeleteBackup { id: String },
    /// GET /api/atlas/v1/backups/{id}/download — presigned URL (--what data|manifest)
    BackupDownload {
        id: String,
        #[arg(long, default_value = "manifest")]
        what: String,
    },
    /// POST /api/atlas/v1/restore-jobs — restore a volume from a backup
    RestoreBackup {
        backup_id: String,
        #[arg(long)]
        name: Option<String>,
        /// "snapshot" or "data" (reconstruct from the RBD diff in S3). Default: snapshot, or data
        /// for an imported backup.
        #[arg(long)]
        mode: Option<String>,
        /// Namespace for the new PVC (required for an imported backup).
        #[arg(long)]
        namespace: Option<String>,
        /// Data mode: PVC size in bytes, when Atlas does not know the backed-up volume's size.
        #[arg(long)]
        size_bytes: Option<i64>,
    },
    /// POST /api/atlas/v1/backup-targets/{id}/import — recreate backup records from an external
    /// target's bucket
    ImportBackups {
        bucket_id: String,
        /// Report only; record nothing.
        #[arg(long)]
        dry_run: bool,
    },

    // ---- Day-2 / DR / DataBridge (parity with REST) ----
    /// GET /api/atlas/v1/maintenance — worker pause flag
    Maintenance,
    /// POST /api/atlas/v1/maintenance — pause or resume the job worker
    SetMaintenance {
        #[arg(long, action = clap::ArgAction::Set)]
        paused: bool,
    },
    /// POST /api/atlas/v1/backends/{id}/cordon — stop new provisioning
    CordonBackend { id: String },
    /// POST /api/atlas/v1/backends/{id}/uncordon
    UncordonBackend { id: String },
    /// GET /api/atlas/v1/upgrade/preflight
    UpgradePreflight,
    /// GET /api/atlas/v1/maintenance/orphans
    Orphans,
    /// GET /api/atlas/v1/dr/peers
    DrPeers,
    /// POST /api/atlas/v1/dr/peers — register a mirroring peer
    DrRegisterPeer {
        name: String,
        #[arg(long)]
        cluster_fsid: Option<String>,
        #[arg(long)]
        secret_ref: Option<String>,
    },
    /// GET /api/atlas/v1/dr/preflight
    DrPreflight,
    /// GET /api/atlas/v1/dr/status
    DrStatus,
    /// GET /api/atlas/v1/dr/mirrors
    DrMirrors,
    /// GET /api/atlas/v1/dr/mirrors/{id}/status — live rbd status and whether a promote is clean
    DrMirrorStatus { id: String },
    /// GET /api/atlas/v1/dr/pools/{pool}/mirroring — pool mirroring mode and peers
    DrPoolMirroring { pool: String },
    /// PUT /api/atlas/v1/dr/pools/{pool}/mirroring — set the pool mode (`image` or `pool`)
    DrSetPoolMirroring { pool: String, mode: String },
    /// GET /api/atlas/v1/app-recovery-points — application recovery points
    RecoveryPoints,
    /// GET /api/atlas/v1/app-recovery-points/{id} — also finishes a pending point
    RecoveryPoint { id: String },
    /// POST /api/atlas/v1/app-recovery-points — snapshot a namespace's PVCs and manifests
    RecoveryPointCreate {
        name: String,
        namespace: String,
        /// Run the administrator's pre/post snapshot hooks for the namespace.
        #[arg(long)]
        application_consistent: bool,
        #[arg(long)]
        snapshot_class: Option<String>,
    },
    /// POST /api/atlas/v1/app-recovery-points/{id}/restore — into a new namespace
    RecoveryPointRestore {
        id: String,
        target_namespace: String,
        /// Keep the captured replica counts instead of restoring scaled to zero.
        #[arg(long)]
        start_workloads: bool,
    },
    /// DELETE /api/atlas/v1/app-recovery-points/{id} — and its snapshots, needs `--yes`
    RecoveryPointDelete {
        id: String,
        /// Confirm destroying the snapshots.
        #[arg(long)]
        yes: bool,
    },
    /// GET /api/atlas/v1/volume-groups
    VolumeGroups,
    /// POST /api/atlas/v1/volume-groups — consistency group from direct-RBD volumes
    VolumeGroupCreate {
        name: String,
        #[arg(required = true)]
        volume_ids: Vec<String>,
    },
    /// GET /api/atlas/v1/volume-groups/{id}
    VolumeGroup { id: String },
    /// DELETE /api/atlas/v1/volume-groups/{id} (the volumes stay)
    VolumeGroupDelete { id: String },
    /// POST /api/atlas/v1/volume-groups/{id}/members — add a direct-RBD volume to a group
    VolumeGroupAddMember { id: String, volume_id: String },
    /// DELETE /api/atlas/v1/volume-groups/{id}/members/{volume_id} (the volume stays)
    VolumeGroupRemoveMember { id: String, volume_id: String },
    /// POST /api/atlas/v1/volume-groups/{id}/snapshots — crash-consistent snapshot of every member
    VolumeGroupSnapshot { id: String, name: String },
    /// DELETE /api/atlas/v1/volume-groups/{id}/snapshots/{name}
    VolumeGroupSnapshotDelete { id: String, name: String },
    /// POST /api/atlas/v1/volume-groups/{id}/snapshots/{name}/rollback — destructive, needs `--yes`
    VolumeGroupRollback {
        id: String,
        name: String,
        /// Confirm discarding every member's writes since the snapshot.
        #[arg(long)]
        yes: bool,
    },
    /// POST /api/atlas/v1/dr/mirrors/{id}/promote [--force] [--peer-replayed]
    DrPromote {
        id: String,
        #[arg(long)]
        force: bool,
        /// Journal mode: the peer reported journal_peers_replayed: true
        #[arg(long)]
        peer_replayed: bool,
    },
    /// POST /api/atlas/v1/dr/mirrors/{id}/demote
    DrDemote { id: String },
    /// POST /api/atlas/v1/dr/failover — failover runbook, needs `--yes`
    DrFailover {
        mirror_id: String,
        /// Confirm the failover.
        #[arg(long)]
        yes: bool,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        peer_replayed: bool,
    },
    /// POST /api/atlas/v1/dr/mirrors/{id}/rpo
    DrSetRpo {
        id: String,
        #[arg(long)]
        rpo_seconds: i64,
    },
    /// POST /api/atlas/v1/volumes/{id}/mirror — enable RBD mirroring
    VolumeMirrorEnable {
        id: String,
        #[arg(long)]
        peer: String,
        #[arg(long, default_value = "snapshot")]
        mode: String,
    },
    /// DELETE /api/atlas/v1/volumes/{id}/mirror
    VolumeMirrorDisable { id: String },
    /// GET /api/atlas/v1/databridge/sources
    DatabridgeSources,
    /// GET /api/atlas/v1/databridge/plans
    DatabridgePlans,
    /// POST /api/atlas/v1/databridge/plans/{id}/{stage} — stage ∈ assess|provision|full-load|cdc-start|cdc-stop|cdc-restart|validate|cutover|rollback.
    /// `rollback-drill` is a GET that prints the reverse-cutover steps and does not run them.
    DatabridgeStage { plan_id: String, stage: String },
    /// Training checkpoints on atlas-native filesystems (seal = snapshot + retention lock + prune)
    Checkpoint {
        #[command(subcommand)]
        cmd: checkpoint::CheckpointCommand,
    },
    /// Talk to atlas-io-agent (eBPF storage sensor)
    Io {
        #[command(subcommand)]
        cmd: IoCommand,
    },
}

#[derive(Subcommand)]
enum IoCommand {
    /// GET /io/health
    Health,
    /// GET /io/summary
    Summary,
    /// GET /io/histograms
    Histograms,
    /// GET /io/workloads
    Workloads,
    /// GET /io/rca
    Rca {
        #[arg(long)]
        volume: Option<String>,
    },
    /// GET /io/ai — heuristic I/O shape per device (checkpoint-like writes, bulk reads, small reads)
    Ai,
    /// GET /io/gpu — read-only GPU telemetry
    Gpu,
    /// GET /io/gpu-correlation — GPU utilisation next to the storage latency of the same processes
    GpuCorrelation,
    /// GET /io/gpu-health — ECC, temperature and memory findings
    GpuHealth,
    /// GET /io/gpu-xid — recent NVIDIA Xid events from the kernel log
    GpuXid,
    /// GET /io/gpu-whatif — can this storage bandwidth feed N GPUs (arithmetic on the rates you give)
    GpuWhatIf {
        #[arg(long)]
        gpus: u32,
        /// MB/s each GPU ingests
        #[arg(long)]
        per_gpu_mbps: u64,
        /// MB/s the storage sustains
        #[arg(long)]
        storage_mbps: u64,
    },
    /// GET /io/coverage
    Coverage,
    /// GET /io/native — kernel-aggregated Atlas Native I/O and recent slow requests
    Native,
    /// GET /io/leases
    Leases,
    /// GET /metrics
    Metrics,
}

async fn io_request(
    client: &reqwest::Client,
    io_url: &str,
    token: Option<&str>,
    cmd: &IoCommand,
) -> Result<()> {
    let base = io_url.trim_end_matches('/');
    let path = match cmd {
        IoCommand::Health => "/io/health",
        IoCommand::Summary => "/io/summary",
        IoCommand::Histograms => "/io/histograms",
        IoCommand::Workloads => "/io/workloads",
        IoCommand::Rca { volume } => {
            return get_print(
                client,
                token,
                &match volume {
                    Some(v) => format!("{base}/io/rca?volume={v}"),
                    None => format!("{base}/io/rca"),
                },
            )
            .await;
        }
        IoCommand::Ai => "/io/ai",
        IoCommand::Gpu => "/io/gpu",
        IoCommand::GpuCorrelation => "/io/gpu-correlation",
        IoCommand::GpuHealth => "/io/gpu-health",
        IoCommand::GpuXid => "/io/gpu-xid",
        IoCommand::GpuWhatIf {
            gpus,
            per_gpu_mbps,
            storage_mbps,
        } => {
            return get_print(
                client,
                token,
                &format!(
                    "{base}/io/gpu-whatif?gpus={gpus}&per_gpu_mbps={per_gpu_mbps}&storage_mbps={storage_mbps}"
                ),
            )
            .await;
        }
        IoCommand::Coverage => "/io/coverage",
        IoCommand::Native => "/io/native",
        IoCommand::Leases => "/io/leases",
        IoCommand::Metrics => "/metrics",
    };
    get_print(client, token, &format!("{base}{path}")).await
}

/// Body of `POST /auth/tokens`. `tools` and the resource `scope` are sent only when non-empty: an
/// absent field mints an ordinary, unscoped token, while any value scopes it to the MCP edge.
fn issue_token_body(
    subject: &str,
    role: &str,
    ttl_secs: u64,
    tools: &[String],
    scope: &[(&str, &[String])],
    workspace_bytes: Option<i64>,
) -> serde_json::Value {
    let mut body = serde_json::json!({ "subject": subject, "role": role, "ttl_secs": ttl_secs });
    if !tools.is_empty() {
        body["tools"] = serde_json::json!(tools);
    }
    let mut sc = serde_json::Map::new();
    for (kind, list) in scope {
        if !list.is_empty() {
            sc.insert((*kind).into(), serde_json::json!(list));
        }
    }
    if !sc.is_empty() {
        body["scope"] = serde_json::Value::Object(sc);
    }
    if let Some(b) = workspace_bytes {
        body["workspace_bytes"] = serde_json::json!(b);
    }
    body
}

async fn get_print(client: &reqwest::Client, token: Option<&str>, url: &str) -> Result<()> {
    let mut req = client.get(url);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("request to {url}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    match serde_json::from_str::<serde_json::Value>(&body) {
        Ok(v) => println!("{}", serde_json::to_string_pretty(&v)?),
        Err(_) => println!("{body}"),
    }
    if !status.is_success() {
        anyhow::bail!("request failed: HTTP {status}");
    }
    Ok(())
}

/// `atlasctl doctor`: with a token, the report with install checks; a token that may not see them
/// (or an older gateway) falls back to the public `/doctor`.
async fn doctor_request(client: &reqwest::Client, base: &str, token: Option<&str>) -> Result<()> {
    let mut resp = None;
    if let Some(token) = token {
        let url = format!("{base}/api/atlas/v1/doctor");
        let full = client
            .get(&url)
            .bearer_auth(token)
            .send()
            .await
            .with_context(|| format!("request to {url}"))?;
        if !matches!(full.status().as_u16(), 401 | 403 | 404) {
            resp = Some(full);
        }
    }
    let resp = match resp {
        Some(r) => r,
        None => {
            let url = format!("{base}/doctor");
            client
                .get(&url)
                .send()
                .await
                .with_context(|| format!("request to {url}"))?
        }
    };
    let status = resp.status();
    let report: serde_json::Value = resp.json().await.context("doctor response was not JSON")?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    if !status.is_success() {
        anyhow::bail!("request failed: HTTP {status}");
    }
    Ok(())
}

/// `atlasctl support-bundle`: print the bundle, or save it for attaching to a support request.
async fn support_bundle_request(
    client: &reqwest::Client,
    base: &str,
    token: Option<&str>,
    output: Option<&std::path::Path>,
) -> Result<()> {
    let url = format!("{base}/api/atlas/v1/support-bundle");
    let mut req = client.get(&url);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let resp = req
        .send()
        .await
        .with_context(|| format!("request to {url}"))?;
    let status = resp.status();
    let body = resp.text().await.context("reading the response")?;
    if !status.is_success() {
        anyhow::bail!("request failed: HTTP {status}: {body}");
    }
    let bundle: serde_json::Value =
        serde_json::from_str(&body).context("the support bundle was not JSON")?;
    let text = serde_json::to_string_pretty(&bundle)?;
    let Some(path) = output else {
        println!("{text}");
        return Ok(());
    };
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    std::io::Write::write_all(&mut file, text.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    eprintln!("wrote {}", path.display());
    Ok(())
}

#[tokio::main]
async fn main() -> Result<()> {
    // reqwest is built with `rustls-no-provider` (see Cargo.toml); install ring before any client.
    #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
    let _ = rustls::crypto::ring::default_provider().install_default();
    let cli = Cli::parse();
    let client = reqwest::Client::new();
    let base = cli.base_url.trim_end_matches('/');

    if let Command::Checkpoint { .. } = &cli.command {
        let Command::Checkpoint { cmd } = cli.command else {
            unreachable!()
        };
        let code = checkpoint::run(&client, base, cli.token.as_deref(), cmd).await?;
        if code != 0 {
            std::process::exit(code);
        }
        return Ok(());
    }

    if let Command::Doctor = cli.command {
        return doctor_request(&client, base, cli.token.as_deref()).await;
    }

    if let Command::SupportBundle { output } = &cli.command {
        return support_bundle_request(&client, base, cli.token.as_deref(), output.as_deref())
            .await;
    }

    if let Command::Io { cmd } = &cli.command {
        return io_request(&client, &cli.io_url, cli.token.as_deref(), cmd).await;
    }

    let (method, path, body): (&str, String, Option<serde_json::Value>) = match &cli.command {
        Command::Health => ("GET", "/health".to_string(), None),
        Command::Ready => ("GET", "/readyz".to_string(), None),
        Command::Doctor | Command::SupportBundle { .. } => unreachable!("handled above"),
        Command::Version => ("GET", "/version".to_string(), None),
        Command::Backends => ("GET", "/api/atlas/v1/backends".to_string(), None),
        Command::BackendsSummary => ("GET", "/api/atlas/v1/backends/summary".to_string(), None),
        Command::Discover { backend } => (
            "POST",
            format!("/api/atlas/v1/backends/{backend}/discover"),
            None,
        ),
        Command::Clusters => ("GET", "/api/atlas/v1/clusters".to_string(), None),
        Command::Pools => ("GET", "/api/atlas/v1/pools".to_string(), None),
        Command::Osds => ("GET", "/api/atlas/v1/osds".to_string(), None),
        Command::OsdReplacePlan { osd_id } => (
            "GET",
            format!("/api/atlas/v1/osd-replacements/plan?osd_id={osd_id}"),
            None,
        ),
        Command::OsdReplaceStart { osd_id, confirm } => (
            "POST",
            "/api/atlas/v1/osd-replacements".to_string(),
            Some(serde_json::json!({ "osd_id": osd_id, "confirm": confirm })),
        ),
        Command::OsdReplacements => ("GET", "/api/atlas/v1/osd-replacements".to_string(), None),
        Command::OsdReplaceShow { id } => {
            ("GET", format!("/api/atlas/v1/osd-replacements/{id}"), None)
        }
        Command::OsdReplaceAdvance { id, step, confirm } => (
            "POST",
            format!("/api/atlas/v1/osd-replacements/{id}/advance"),
            Some(serde_json::json!({ "step": step, "confirm": confirm })),
        ),
        Command::OsdReplaceAbort { id, confirm } => (
            "POST",
            format!("/api/atlas/v1/osd-replacements/{id}/abort"),
            Some(serde_json::json!({ "confirm": confirm })),
        ),
        Command::Volumes { limit, offset } => (
            "GET",
            paged_path("/api/atlas/v1/volumes", None, *limit, *offset),
            None,
        ),
        Command::StorageClasses => ("GET", "/api/atlas/v1/storage-classes".to_string(), None),
        Command::Metrics => ("GET", "/api/atlas/v1/metrics/summary".to_string(), None),
        Command::Alerts { state } => (
            "GET",
            match state {
                Some(st) => format!("/api/atlas/v1/alerts?state={st}"),
                None => "/api/atlas/v1/alerts".to_string(),
            },
            None,
        ),
        Command::CephMetrics { prefix } => (
            "GET",
            match prefix {
                Some(p) => format!("/api/atlas/v1/metrics/ceph?prefix={p}"),
                None => "/api/atlas/v1/metrics/ceph".to_string(),
            },
            None,
        ),
        Command::History { minutes } => (
            "GET",
            format!("/api/atlas/v1/metrics/history?minutes={minutes}"),
            None,
        ),
        Command::Forecast { minutes } => (
            "GET",
            format!("/api/atlas/v1/metrics/forecast?minutes={minutes}"),
            None,
        ),
        Command::CapacityForecast { minutes } => (
            "GET",
            format!("/api/atlas/v1/capacity/forecast?minutes={minutes}"),
            None,
        ),
        Command::CapacityForecastFile { file } => (
            "POST",
            "/api/atlas/v1/capacity/forecast".to_string(),
            Some(read_json_file(file)?),
        ),
        Command::DrReadiness {
            target_rpo_secs,
            drill_max_age_days,
        } => {
            let mut q = Vec::new();
            if let Some(v) = target_rpo_secs {
                q.push(format!("target_rpo_secs={v}"));
            }
            if let Some(v) = drill_max_age_days {
                q.push(format!("drill_max_age_days={v}"));
            }
            let q = if q.is_empty() {
                String::new()
            } else {
                format!("?{}", q.join("&"))
            };
            ("GET", format!("/api/atlas/v1/dr/readiness{q}"), None)
        }
        Command::SnapshotHygiene {
            stale_days,
            max_per_volume,
            lock_warn_days,
            stuck_minutes,
        } => (
            "GET",
            with_query(
                "/api/atlas/v1/snapshots/hygiene",
                &[
                    ("stale_days", stale_days.map(|v| v.to_string())),
                    ("max_per_volume", max_per_volume.map(|v| v.to_string())),
                    ("lock_warn_days", lock_warn_days.map(|v| v.to_string())),
                    ("stuck_minutes", stuck_minutes.map(|v| v.to_string())),
                ],
            ),
            None,
        ),
        Command::QuotaHeadroom {
            warn_percent,
            critical_percent,
        } => (
            "GET",
            with_query(
                "/api/atlas/v1/tenants/quota-headroom",
                &[
                    ("warn_percent", warn_percent.map(|v| v.to_string())),
                    ("critical_percent", critical_percent.map(|v| v.to_string())),
                ],
            ),
            None,
        ),
        Command::ScheduleCoverage {
            min_keep,
            overdue_intervals,
        } => (
            "GET",
            with_query(
                "/api/atlas/v1/schedules/coverage",
                &[
                    ("min_keep", min_keep.map(|v| v.to_string())),
                    (
                        "overdue_intervals",
                        overdue_intervals.map(|v| v.to_string()),
                    ),
                ],
            ),
            None,
        ),
        Command::CephHealthExplain { codes, file } => match file {
            Some(f) => (
                "POST",
                "/api/atlas/v1/ceph/health-explain".to_string(),
                Some(read_json_file(f)?),
            ),
            None => (
                "GET",
                with_query(
                    "/api/atlas/v1/ceph/health-explain",
                    &[("codes", codes.clone())],
                ),
                None,
            ),
        },
        Command::ScrubPlan { file } => (
            "POST",
            "/api/atlas/v1/maintenance/scrub-plan".to_string(),
            Some(read_json_file(file)?),
        ),
        Command::SelfMetrics => ("GET", "/metrics".to_string(), None),
        Command::CephStatus => ("GET", "/api/atlas/v1/ceph/status".to_string(), None),
        Command::CephOsdTree => ("GET", "/api/atlas/v1/ceph/osd-tree".to_string(), None),
        Command::CephOsdDf => ("GET", "/api/atlas/v1/ceph/osd-df".to_string(), None),
        Command::CephDevices => ("GET", "/api/atlas/v1/ceph/devices".to_string(), None),
        Command::CephNvme => ("GET", "/api/atlas/v1/ceph/nvme".to_string(), None),
        Command::CephNvmeof => ("GET", "/api/atlas/v1/ceph/nvmeof".to_string(), None),
        Command::CephNvmeofCreate {
            name,
            storage_class,
            size_gib,
            namespace,
            tenant,
            yes,
        } => (
            "POST",
            "/api/atlas/v1/ceph/nvmeof/namespaces".to_string(),
            Some(serde_json::json!({
                "tenant_id": tenant,
                "name": name,
                "namespace": namespace,
                "storage_class": storage_class,
                "size_bytes": size_gib * 1024 * 1024 * 1024,
                "confirm": yes,
            })),
        ),
        Command::CephOsdObjectstore => (
            "GET",
            "/api/atlas/v1/ceph/osd-objectstore".to_string(),
            None,
        ),
        Command::CephSizing => ("GET", "/api/atlas/v1/ceph/sizing".to_string(), None),
        Command::IoAi => ("GET", "/api/atlas/v1/io/ai".to_string(), None),
        Command::IoGpu => ("GET", "/api/atlas/v1/io/gpu".to_string(), None),
        Command::CephDf => ("GET", "/api/atlas/v1/ceph/df".to_string(), None),
        Command::Policies => ("GET", "/api/atlas/v1/policies".to_string(), None),
        Command::ScheduleSnapshots {
            volume_id,
            interval_secs,
            keep,
        } => (
            "POST",
            format!("/api/atlas/v1/volumes/{volume_id}/schedule"),
            Some(serde_json::json!({ "interval_secs": interval_secs, "keep": keep })),
        ),
        Command::ScheduleBackups {
            volume_id,
            bucket_id,
            interval_secs,
            keep,
            mode,
        } => (
            "POST",
            format!("/api/atlas/v1/volumes/{volume_id}/schedule"),
            Some(serde_json::json!({
                "kind": "backup", "bucket_id": bucket_id,
                "interval_secs": interval_secs, "keep": keep, "mode": mode
            })),
        ),
        Command::Schedules { volume_id } => (
            "GET",
            match volume_id {
                Some(v) => format!("/api/atlas/v1/schedules?volume_id={v}"),
                None => "/api/atlas/v1/schedules".to_string(),
            },
            None,
        ),
        Command::DeleteSchedule { id } => ("DELETE", format!("/api/atlas/v1/schedules/{id}"), None),
        Command::IssueToken {
            subject,
            role,
            ttl_secs,
            tools,
            volumes,
            snapshots,
            workspaces,
            paths,
            workspace_bytes,
        } => (
            "POST",
            "/api/atlas/v1/auth/tokens".to_string(),
            Some(issue_token_body(
                subject,
                role,
                *ttl_secs,
                tools,
                &[
                    ("volumes", volumes.as_slice()),
                    ("snapshots", snapshots.as_slice()),
                    ("workspaces", workspaces.as_slice()),
                    ("paths", paths.as_slice()),
                ],
                *workspace_bytes,
            )),
        ),
        Command::RefreshUsage => ("POST", "/api/atlas/v1/rbd-usage/refresh".to_string(), None),
        Command::RbdImages { pool } => (
            "GET",
            match pool {
                Some(p) => format!("/api/atlas/v1/rbd-images?pool={p}"),
                None => "/api/atlas/v1/rbd-images".to_string(),
            },
            None,
        ),
        Command::CreateRbdImage {
            name,
            size_gib,
            pool,
        } => (
            "POST",
            "/api/atlas/v1/rbd-images".to_string(),
            Some(serde_json::json!({
                "name": name, "size_bytes": size_gib * 1024 * 1024 * 1024, "pool": pool
            })),
        ),
        Command::DeleteRbdImage { pool, image } => (
            "DELETE",
            format!("/api/atlas/v1/rbd-images/{pool}/{image}"),
            None,
        ),
        Command::CloneRbdImage {
            pool,
            image,
            name,
            snap,
        } => (
            "POST",
            format!("/api/atlas/v1/rbd-images/{pool}/{image}/clone"),
            Some(serde_json::json!({ "name": name, "snap": snap })),
        ),
        Command::ResizeRbdImage {
            pool,
            image,
            size_gib,
        } => (
            "POST",
            format!("/api/atlas/v1/rbd-images/{pool}/{image}/resize"),
            Some(serde_json::json!({ "size_bytes": size_gib * 1024 * 1024 * 1024 })),
        ),
        Command::FlattenRbdImage { pool, image } => (
            "POST",
            format!("/api/atlas/v1/rbd-images/{pool}/{image}/flatten"),
            None,
        ),
        Command::RbdSnaps { pool, image, name } => match name {
            Some(n) => (
                "POST",
                format!("/api/atlas/v1/rbd-images/{pool}/{image}/snapshots"),
                Some(serde_json::json!({ "name": n })),
            ),
            None => (
                "GET",
                format!("/api/atlas/v1/rbd-images/{pool}/{image}/snapshots"),
                None,
            ),
        },
        Command::RollbackRbdImage { pool, image, snap } => (
            "POST",
            format!("/api/atlas/v1/rbd-images/{pool}/{image}/rollback"),
            Some(serde_json::json!({ "name": snap })),
        ),
        Command::BucketStats { id } => ("GET", format!("/api/atlas/v1/buckets/{id}/stats"), None),
        Command::BucketObjects { id, prefix } => (
            "GET",
            match prefix {
                Some(p) => format!("/api/atlas/v1/buckets/{id}/objects?prefix={p}"),
                None => format!("/api/atlas/v1/buckets/{id}/objects"),
            },
            None,
        ),
        Command::Tenants => ("GET", "/api/atlas/v1/tenants".to_string(), None),
        Command::VolumeBindings { id } => {
            ("GET", format!("/api/atlas/v1/volumes/{id}/bindings"), None)
        }
        Command::OwnerWorkflows { id } => {
            ("GET", format!("/api/atlas/v1/owners/{id}/workflows"), None)
        }
        Command::VolumeLabels { id } => ("GET", format!("/api/atlas/v1/volumes/{id}/labels"), None),
        Command::SetVolumeLabel { id, key, value } => (
            "PUT",
            format!("/api/atlas/v1/volumes/{id}/labels"),
            Some(serde_json::json!({ key: value })),
        ),
        Command::Audit {
            actor,
            action,
            resource_type,
            resource_id,
            run_id,
            limit,
        } => {
            let mut qs = vec![format!("limit={limit}")];
            if let Some(r) = run_id {
                qs.push(format!("run_id={r}"));
            }
            if let Some(a) = actor {
                qs.push(format!("actor={a}"));
            }
            if let Some(a) = action {
                qs.push(format!("action={a}"));
            }
            if let Some(t) = resource_type {
                qs.push(format!("resource_type={t}"));
            }
            if let Some(r) = resource_id {
                qs.push(format!("resource_id={r}"));
            }
            ("GET", format!("/api/atlas/v1/audit?{}", qs.join("&")), None)
        }
        Command::TenantPolicies { tenant_id } => (
            "GET",
            format!("/api/atlas/v1/tenants/{tenant_id}/policies"),
            None,
        ),
        Command::SetTenantPolicy {
            tenant_id,
            intent,
            storage_class,
            access_mode,
            volume_mode,
        } => (
            "PUT",
            format!("/api/atlas/v1/tenants/{tenant_id}/policies/{intent}"),
            Some(serde_json::json!({
                "storage_class": storage_class, "access_mode": access_mode, "volume_mode": volume_mode
            })),
        ),
        Command::Quota { tenant_id } => (
            "GET",
            format!("/api/atlas/v1/tenants/{tenant_id}/quota"),
            None,
        ),
        Command::SetQuota {
            tenant_id,
            max_bytes,
            max_volumes,
        } => (
            "PUT",
            format!("/api/atlas/v1/tenants/{tenant_id}/quota"),
            Some(serde_json::json!({ "max_bytes": max_bytes, "max_volumes": max_volumes })),
        ),
        Command::Jobs {
            id,
            state,
            limit,
            offset,
        } => match id {
            Some(id) => ("GET", format!("/api/atlas/v1/jobs/{id}"), None),
            None => (
                "GET",
                paged_path("/api/atlas/v1/jobs", state.as_deref(), *limit, *offset),
                None,
            ),
        },
        Command::CancelJob { id } => ("POST", format!("/api/atlas/v1/jobs/{id}/cancel"), None),
        Command::Snapshots { limit, offset } => (
            "GET",
            paged_path("/api/atlas/v1/snapshots", None, *limit, *offset),
            None,
        ),
        Command::CreateVolume {
            name,
            size_gib,
            kind,
            backend,
            policy,
            namespace,
            tenant,
        } => (
            "POST",
            "/api/atlas/v1/volumes".to_string(),
            Some(serde_json::json!({
                "tenant_id": tenant,
                "name": name,
                "size_bytes": size_gib * 1024 * 1024 * 1024,
                "kind": kind,
                "policy": policy,
                "kubernetes": {
                    "namespace": namespace,
                    "create_pvc": backend.is_none(),
                    "backend_id": backend,
                }
            })),
        ),
        Command::SnapshotVolume { volume_id, name } => (
            "POST",
            format!("/api/atlas/v1/volumes/{volume_id}/snapshots"),
            Some(serde_json::json!({ "name": name })),
        ),
        Command::DeleteVolume { id, yes } => (
            "DELETE",
            format!("/api/atlas/v1/volumes/{id}?confirm={yes}"),
            None,
        ),
        Command::CloneSnapshot {
            snapshot_id,
            name,
            namespace,
        } => (
            "POST",
            format!("/api/atlas/v1/snapshots/{snapshot_id}/clone"),
            Some(serde_json::json!({ "name": name, "namespace": namespace })),
        ),
        Command::RestoreSnapshot { snapshot_id, name } => (
            "POST",
            format!("/api/atlas/v1/snapshots/{snapshot_id}/restore"),
            Some(serde_json::json!({ "name": name })),
        ),
        Command::DeleteSnapshot { id, force } => (
            "DELETE",
            format!("/api/atlas/v1/snapshots/{id}?force={force}"),
            None,
        ),
        Command::LockSnapshot { id, retain_secs } => (
            "POST",
            format!("/api/atlas/v1/snapshots/{id}/lock"),
            Some(serde_json::json!({ "retain_secs": retain_secs })),
        ),
        Command::KvCaches => ("GET", "/api/atlas/v1/kv-cache".to_string(), None),
        Command::KvCacheAdd {
            name,
            bucket_id,
            prefix,
            max_bytes,
            max_age_secs,
            metrics_url,
        } => (
            "POST",
            "/api/atlas/v1/kv-cache".to_string(),
            Some(serde_json::json!({
                "name": name, "bucket_id": bucket_id, "prefix": prefix,
                "max_bytes": max_bytes, "max_age_secs": max_age_secs,
                "metrics_url": metrics_url.as_deref().unwrap_or_default()
            })),
        ),
        Command::KvCacheSet {
            id,
            max_bytes,
            max_age_secs,
            metrics_url,
            auto_cleanup,
            cleanup_interval_secs,
        } => (
            "PUT",
            format!("/api/atlas/v1/kv-cache/{id}"),
            Some(serde_json::json!({
                "max_bytes": max_bytes, "max_age_secs": max_age_secs, "metrics_url": metrics_url,
                "auto_cleanup": auto_cleanup, "cleanup_interval_secs": cleanup_interval_secs
            })),
        ),
        Command::KvCacheHardLimit { id } => (
            "GET",
            format!("/api/atlas/v1/kv-cache/{id}/hard-limit"),
            None,
        ),
        Command::KvCacheHardLimitSet { id, max_bytes } => (
            "PUT",
            format!("/api/atlas/v1/kv-cache/{id}/hard-limit"),
            Some(serde_json::json!({ "max_bytes": max_bytes })),
        ),
        Command::KvCacheHardLimitRemove { id } => (
            "DELETE",
            format!("/api/atlas/v1/kv-cache/{id}/hard-limit"),
            None,
        ),
        Command::KvCacheRemove { id } => ("DELETE", format!("/api/atlas/v1/kv-cache/{id}"), None),
        Command::KvCacheUsage { id } => ("GET", format!("/api/atlas/v1/kv-cache/{id}/usage"), None),
        Command::KvCacheHitRate { id } => {
            ("GET", format!("/api/atlas/v1/kv-cache/{id}/hit-rate"), None)
        }
        Command::KvCacheCleanup {
            id,
            apply,
            max_delete,
        } => (
            "POST",
            format!("/api/atlas/v1/kv-cache/{id}/cleanup"),
            Some(serde_json::json!({ "apply": apply, "max_delete": max_delete })),
        ),
        Command::NativeReduction => ("GET", "/api/atlas/v1/native/reduction".to_string(), None),
        Command::NativeHealth => ("GET", "/api/atlas/v1/native/health".to_string(), None),
        Command::WorkspaceChanges { id, cursor, limit } => {
            let mut params = Vec::new();
            if let Some(c) = cursor {
                params.push(format!("cursor={c}"));
            }
            if let Some(l) = limit {
                params.push(format!("limit={l}"));
            }
            let qs = if params.is_empty() {
                String::new()
            } else {
                format!("?{}", params.join("&"))
            };
            (
                "GET",
                format!("/api/atlas/v1/workspaces/{id}/changes{qs}"),
                None,
            )
        }
        Command::DedupEstimate {
            pool_id,
            max_bytes,
            max_secs,
            background: true,
        } => (
            "POST",
            format!("/api/atlas/v1/pools/{pool_id}/dedup-estimate"),
            Some(serde_json::json!({ "max_bytes": max_bytes, "max_secs": max_secs })),
        ),
        Command::DedupEstimate {
            pool_id,
            max_bytes,
            max_secs,
            background: false,
        } => {
            let mut params = Vec::new();
            if let Some(b) = max_bytes {
                params.push(format!("max_bytes={b}"));
            }
            if let Some(t) = max_secs {
                params.push(format!("max_secs={t}"));
            }
            let qs = if params.is_empty() {
                String::new()
            } else {
                format!("?{}", params.join("&"))
            };
            (
                "GET",
                format!("/api/atlas/v1/pools/{pool_id}/dedup-estimate{qs}"),
                None,
            )
        }
        Command::Buckets => ("GET", "/api/atlas/v1/buckets".to_string(), None),
        Command::DeleteBucket { id, force } => (
            "DELETE",
            format!("/api/atlas/v1/buckets/{id}?force={force}"),
            None,
        ),
        Command::CreateBucket {
            name,
            namespace,
            max_objects,
            max_size,
        } => (
            "POST",
            "/api/atlas/v1/buckets".to_string(),
            Some(serde_json::json!({
                "name": name, "namespace": namespace,
                "max_objects": max_objects, "max_size": max_size
            })),
        ),
        Command::CephPools => ("GET", "/api/atlas/v1/ceph/pools".to_string(), None),
        Command::CreateCephPool {
            name,
            namespace,
            storage_class,
            replicated_size,
            failure_domain,
            device_class,
        } => (
            "POST",
            "/api/atlas/v1/ceph/pools".to_string(),
            Some(serde_json::json!({
                "name": name, "namespace": namespace, "storage_class": storage_class,
                "replicated_size": replicated_size, "failure_domain": failure_domain,
                "device_class": device_class
            })),
        ),
        Command::DeleteCephPool { name, force } => (
            "DELETE",
            format!("/api/atlas/v1/ceph/pools/{name}?force={force}"),
            None,
        ),
        Command::CephFilesystems => ("GET", "/api/atlas/v1/ceph/filesystems".to_string(), None),
        Command::CreateCephFilesystem {
            name,
            namespace,
            storage_class,
            data_pool_name,
            replicated_size,
        } => (
            "POST",
            "/api/atlas/v1/ceph/filesystems".to_string(),
            Some(serde_json::json!({
                "name": name, "namespace": namespace, "storage_class": storage_class,
                "data_pool_name": data_pool_name, "replicated_size": replicated_size
            })),
        ),
        Command::DeleteCephFilesystem { name, force } => (
            "DELETE",
            format!("/api/atlas/v1/ceph/filesystems/{name}?force={force}"),
            None,
        ),
        Command::CephObjectStores => ("GET", "/api/atlas/v1/ceph/object-stores".to_string(), None),
        Command::CreateCephObjectStore {
            name,
            namespace,
            storage_class,
            replicated_size,
            gateway_port,
            gateway_instances,
        } => (
            "POST",
            "/api/atlas/v1/ceph/object-stores".to_string(),
            Some(serde_json::json!({
                "name": name, "namespace": namespace, "storage_class": storage_class,
                "replicated_size": replicated_size, "gateway_port": gateway_port,
                "gateway_instances": gateway_instances
            })),
        ),
        Command::DeleteCephObjectStore { name, force } => (
            "DELETE",
            format!("/api/atlas/v1/ceph/object-stores/{name}?force={force}"),
            None,
        ),
        Command::BackupVolume {
            volume_id,
            bucket_id,
            mode,
            keep,
            max_age_secs,
        } => (
            "POST",
            "/api/atlas/v1/backup-jobs".to_string(),
            Some(serde_json::json!({
                "volume_id": volume_id, "bucket_id": bucket_id, "mode": mode,
                "keep": keep, "max_age_secs": max_age_secs
            })),
        ),
        Command::Backups => ("GET", "/api/atlas/v1/backups".to_string(), None),
        Command::DeleteBackup { id } => ("DELETE", format!("/api/atlas/v1/backups/{id}"), None),
        Command::BackupDownload { id, what } => (
            "GET",
            format!("/api/atlas/v1/backups/{id}/download?what={what}"),
            None,
        ),
        Command::RestoreBackup {
            backup_id,
            name,
            mode,
            namespace,
            size_bytes,
        } => (
            "POST",
            "/api/atlas/v1/restore-jobs".to_string(),
            Some(serde_json::json!({
                "backup_id": backup_id, "name": name, "mode": mode,
                "namespace": namespace, "size_bytes": size_bytes
            })),
        ),
        Command::ImportBackups { bucket_id, dry_run } => (
            "POST",
            format!("/api/atlas/v1/backup-targets/{bucket_id}/import"),
            Some(serde_json::json!({ "dry_run": dry_run })),
        ),
        Command::Maintenance => ("GET", "/api/atlas/v1/maintenance".to_string(), None),
        Command::SetMaintenance { paused } => (
            "POST",
            "/api/atlas/v1/maintenance".to_string(),
            Some(serde_json::json!({ "paused": paused })),
        ),
        Command::CordonBackend { id } => {
            ("POST", format!("/api/atlas/v1/backends/{id}/cordon"), None)
        }
        Command::UncordonBackend { id } => (
            "POST",
            format!("/api/atlas/v1/backends/{id}/uncordon"),
            None,
        ),
        Command::UpgradePreflight => ("GET", "/api/atlas/v1/upgrade/preflight".to_string(), None),
        Command::Orphans => ("GET", "/api/atlas/v1/maintenance/orphans".to_string(), None),
        Command::DrPeers => ("GET", "/api/atlas/v1/dr/peers".to_string(), None),
        Command::DrRegisterPeer {
            name,
            cluster_fsid,
            secret_ref,
        } => (
            "POST",
            "/api/atlas/v1/dr/peers".to_string(),
            Some(serde_json::json!({
                "name": name, "cluster_fsid": cluster_fsid, "secret_ref": secret_ref
            })),
        ),
        Command::DrPreflight => ("GET", "/api/atlas/v1/dr/preflight".to_string(), None),
        Command::DrStatus => ("GET", "/api/atlas/v1/dr/status".to_string(), None),
        Command::DrMirrors => ("GET", "/api/atlas/v1/dr/mirrors".to_string(), None),
        Command::DrMirrorStatus { id } => {
            ("GET", format!("/api/atlas/v1/dr/mirrors/{id}/status"), None)
        }
        Command::DrPoolMirroring { pool } => (
            "GET",
            format!("/api/atlas/v1/dr/pools/{pool}/mirroring"),
            None,
        ),
        Command::DrSetPoolMirroring { pool, mode } => (
            "PUT",
            format!("/api/atlas/v1/dr/pools/{pool}/mirroring"),
            Some(serde_json::json!({ "mode": mode })),
        ),
        Command::RecoveryPoints => ("GET", "/api/atlas/v1/app-recovery-points".to_string(), None),
        Command::RecoveryPoint { id } => (
            "GET",
            format!("/api/atlas/v1/app-recovery-points/{id}"),
            None,
        ),
        Command::RecoveryPointCreate {
            name,
            namespace,
            application_consistent,
            snapshot_class,
        } => (
            "POST",
            "/api/atlas/v1/app-recovery-points".to_string(),
            Some(serde_json::json!({
                "name": name, "namespace": namespace,
                "application_consistent": application_consistent,
                "snapshot_class": snapshot_class
            })),
        ),
        Command::RecoveryPointRestore {
            id,
            target_namespace,
            start_workloads,
        } => (
            "POST",
            format!("/api/atlas/v1/app-recovery-points/{id}/restore"),
            Some(serde_json::json!({
                "target_namespace": target_namespace, "start_workloads": start_workloads
            })),
        ),
        Command::RecoveryPointDelete { id, yes } => {
            anyhow::ensure!(*yes, "this destroys the snapshots; repeat with --yes");
            (
                "DELETE",
                format!("/api/atlas/v1/app-recovery-points/{id}"),
                None,
            )
        }
        Command::VolumeGroups => ("GET", "/api/atlas/v1/volume-groups".to_string(), None),
        Command::VolumeGroupCreate { name, volume_ids } => (
            "POST",
            "/api/atlas/v1/volume-groups".to_string(),
            Some(serde_json::json!({ "name": name, "volume_ids": volume_ids })),
        ),
        Command::VolumeGroup { id } => ("GET", format!("/api/atlas/v1/volume-groups/{id}"), None),
        Command::VolumeGroupDelete { id } => {
            ("DELETE", format!("/api/atlas/v1/volume-groups/{id}"), None)
        }
        Command::VolumeGroupAddMember { id, volume_id } => (
            "POST",
            format!("/api/atlas/v1/volume-groups/{id}/members"),
            Some(serde_json::json!({ "volume_id": volume_id })),
        ),
        Command::VolumeGroupRemoveMember { id, volume_id } => (
            "DELETE",
            format!("/api/atlas/v1/volume-groups/{id}/members/{volume_id}"),
            None,
        ),
        Command::VolumeGroupSnapshot { id, name } => (
            "POST",
            format!("/api/atlas/v1/volume-groups/{id}/snapshots"),
            Some(serde_json::json!({ "name": name })),
        ),
        Command::VolumeGroupSnapshotDelete { id, name } => (
            "DELETE",
            format!("/api/atlas/v1/volume-groups/{id}/snapshots/{name}"),
            None,
        ),
        Command::VolumeGroupRollback { id, name, yes } => (
            "POST",
            format!("/api/atlas/v1/volume-groups/{id}/snapshots/{name}/rollback"),
            Some(serde_json::json!({ "confirm": yes })),
        ),
        Command::DrPromote {
            id,
            force,
            peer_replayed,
        } => (
            "POST",
            format!(
                "/api/atlas/v1/dr/mirrors/{id}/promote?force={force}&peer_replayed={peer_replayed}"
            ),
            None,
        ),
        Command::DrDemote { id } => (
            "POST",
            format!("/api/atlas/v1/dr/mirrors/{id}/demote"),
            None,
        ),
        Command::DrFailover {
            mirror_id,
            yes,
            force,
            peer_replayed,
        } => (
            "POST",
            "/api/atlas/v1/dr/failover".to_string(),
            Some(serde_json::json!({
                "mirror_id": mirror_id, "confirm": yes, "force": force,
                "peer_replayed": peer_replayed
            })),
        ),
        Command::DrSetRpo { id, rpo_seconds } => (
            "POST",
            format!("/api/atlas/v1/dr/mirrors/{id}/rpo"),
            Some(serde_json::json!({ "rpo_seconds": rpo_seconds })),
        ),
        Command::VolumeMirrorEnable { id, peer, mode } => (
            "POST",
            format!("/api/atlas/v1/volumes/{id}/mirror?mode={mode}&peer={peer}"),
            None,
        ),
        Command::VolumeMirrorDisable { id } => {
            ("DELETE", format!("/api/atlas/v1/volumes/{id}/mirror"), None)
        }
        Command::DatabridgeSources => ("GET", "/api/atlas/v1/databridge/sources".to_string(), None),
        Command::DatabridgePlans => ("GET", "/api/atlas/v1/databridge/plans".to_string(), None),
        Command::Io { .. } => unreachable!("io handled above"),
        Command::Checkpoint { .. } => unreachable!("checkpoint handled above"),
        Command::DatabridgeStage { plan_id, stage } => {
            if stage == "rollback-drill" {
                (
                    "GET",
                    format!("/api/atlas/v1/databridge/plans/{plan_id}/rollback-drill"),
                    None,
                )
            } else {
                let path = match stage.as_str() {
                    "assess" => format!("/api/atlas/v1/databridge/plans/{plan_id}/assess"),
                    "provision" => format!("/api/atlas/v1/databridge/plans/{plan_id}/provision"),
                    "full-load" | "fullload" => {
                        format!("/api/atlas/v1/databridge/plans/{plan_id}/full-load")
                    }
                    "cdc-start" | "cdc/start" => {
                        format!("/api/atlas/v1/databridge/plans/{plan_id}/cdc/start")
                    }
                    "cdc-stop" | "cdc/stop" => {
                        format!("/api/atlas/v1/databridge/plans/{plan_id}/cdc/stop")
                    }
                    "cdc-restart" | "cdc/restart" => {
                        format!("/api/atlas/v1/databridge/plans/{plan_id}/cdc/restart")
                    }
                    "validate" => format!("/api/atlas/v1/databridge/plans/{plan_id}/validate"),
                    "cutover" => format!("/api/atlas/v1/databridge/plans/{plan_id}/cutover"),
                    "rollback" => format!("/api/atlas/v1/databridge/plans/{plan_id}/rollback"),
                    other => {
                        anyhow::bail!(
                        "unknown databridge stage '{other}' (assess|provision|full-load|cdc-start|cdc-stop|cdc-restart|validate|cutover|rollback|rollback-drill)"
                    );
                    }
                };
                ("POST", path, None)
            }
        }
    };

    let url = format!("{base}{path}");
    let mut req = match method {
        "POST" => client.post(&url),
        "PUT" => client.put(&url),
        "DELETE" => client.delete(&url),
        _ => client.get(&url),
    };
    if let Some(b) = &body {
        req = req.json(b);
    }
    if let Some(token) = &cli.token {
        req = req.bearer_auth(token);
    }

    let resp = req
        .send()
        .await
        .with_context(|| format!("request to {url}"))?;
    let status = resp.status();
    let total = resp.headers().get("x-total-count").cloned();
    let body = resp.text().await.unwrap_or_default();

    // Pretty-print JSON when possible.
    let parsed = serde_json::from_str::<serde_json::Value>(&body);
    match &parsed {
        Ok(v) => println!("{}", serde_json::to_string_pretty(v)?),
        Err(_) => println!("{body}"),
    }
    // A paged list: say how much of it this is. On stderr, so stdout stays valid JSON for pipes.
    if let (Ok(serde_json::Value::Array(items)), Some(total)) = (&parsed, total) {
        if let Ok(total) = total.to_str() {
            eprintln!("{}", showing_footer(items.len(), total));
        }
    }

    if !status.is_success() {
        anyhow::bail!("request failed: HTTP {status}");
    }
    // 202 with a job id: accepted, not done. `--background` asked for the job itself.
    let background = matches!(
        cli.command,
        Command::DedupEstimate {
            background: true,
            ..
        }
    );
    if status == reqwest::StatusCode::ACCEPTED && !background && cli.wait_secs > 0 {
        if let Some(job_id) = parsed.as_ref().ok().and_then(|v| v["job_id"].as_str()) {
            let limit = std::time::Duration::from_secs(cli.wait_secs);
            jobwait::follow(&client, base, cli.token.as_deref(), job_id, limit).await?;
        }
    }
    Ok(())
}

/// `path` with the optional `state`, `limit` and `offset` list parameters.
fn paged_path(path: &str, state: Option<&str>, limit: Option<u32>, offset: Option<u32>) -> String {
    with_query(
        path,
        &[
            ("state", state.map(str::to_string)),
            ("limit", limit.map(|v| v.to_string())),
            ("offset", offset.map(|v| v.to_string())),
        ],
    )
}

/// The `showing N of TOTAL` line printed after a list that carried `X-Total-Count`.
fn showing_footer(shown: usize, total: &str) -> String {
    format!("showing {shown} of {total}")
}

/// Append the given query parameters that have a value (`?a=1&b=2`), none when all are absent.
fn with_query(path: &str, pairs: &[(&str, Option<String>)]) -> String {
    let q: Vec<String> = pairs
        .iter()
        .filter_map(|(k, v)| v.as_ref().map(|v| format!("{k}={v}")))
        .collect();
    if q.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{}", q.join("&"))
    }
}

/// Read a JSON request body from a file (planning commands). Capped so a wrong path cannot load a huge file.
fn read_json_file(path: &str) -> Result<serde_json::Value> {
    let meta = std::fs::metadata(path).with_context(|| format!("stat {path}"))?;
    if meta.len() > 4 * 1024 * 1024 {
        anyhow::bail!("{path} is larger than 4 MiB");
    }
    let text = std::fs::read_to_string(path).with_context(|| format!("read {path}"))?;
    serde_json::from_str(&text).with_context(|| format!("{path} is not valid JSON"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paged_path_and_footer() {
        assert_eq!(paged_path("/p", None, None, None), "/p");
        assert_eq!(
            paged_path("/p", Some("failed"), Some(20), Some(40)),
            "/p?state=failed&limit=20&offset=40"
        );
        assert_eq!(showing_footer(20, "137"), "showing 20 of 137");
    }

    #[test]
    fn with_query_keeps_only_given_params() {
        assert_eq!(with_query("/p", &[("a", None), ("b", None)]), "/p");
        assert_eq!(
            with_query(
                "/p",
                &[
                    ("a", Some("1".into())),
                    ("b", None),
                    ("c", Some("x".into()))
                ]
            ),
            "/p?a=1&c=x"
        );
    }

    #[test]
    fn a_token_is_scoped_only_when_tools_are_given() {
        let plain = issue_token_body("svc", "viewer", 60, &[], &[], None);
        assert!(plain.get("tools").is_none());
        let scoped = issue_token_body(
            "agent",
            "viewer",
            60,
            &["ceph_nvme".into(), "io_ai".into()],
            &[],
            None,
        );
        assert_eq!(scoped["tools"], serde_json::json!(["ceph_nvme", "io_ai"]));
        assert_eq!(scoped["role"], "viewer");
    }

    #[test]
    fn resource_scope_and_budget_are_sent_only_when_given() {
        let vols = vec!["vol_a".to_string(), "agent-*".to_string()];
        let none: Vec<String> = Vec::new();
        let body = issue_token_body(
            "agent",
            "operator",
            60,
            &[],
            &[
                ("volumes", vols.as_slice()),
                ("workspaces", none.as_slice()),
            ],
            Some(1 << 30),
        );
        assert_eq!(
            body["scope"],
            serde_json::json!({ "volumes": ["vol_a", "agent-*"] })
        );
        assert_eq!(body["workspace_bytes"], serde_json::json!(1u64 << 30));
        let plain = issue_token_body(
            "svc",
            "viewer",
            60,
            &[],
            &[("volumes", none.as_slice())],
            None,
        );
        assert!(plain.get("scope").is_none() && plain.get("workspace_bytes").is_none());
    }
}
