// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! The pluggable storage-driver contract (PDF §17.2) plus the driver error type and a registry.
//!
//! A `StorageDriver` abstracts one storage backend (Ceph today; NFS/ZFS/SAN/cloud later). The
//! gateway and discovery worker depend only on this trait, never on backend internals.

use async_trait::async_trait;
use atlas_api_types::{
    BlockChangeOptions, BlockChangeSample, BlockExtentOptions, BlockExtentPage,
    CloneSnapshotRequest, CreateSnapshotRequest, CreateSnapshotResult, CreateVolumeRequest,
    CreateVolumeResult, DedupEstimate, DedupEstimateOptions, DeleteSnapshotRequest,
    DeleteVolumeRequest, DiscoveryResult, ExpandVolumeRequest, FsChangesPage, MetricSample,
    StorageHealth, StoragePool, StorageVolume,
};

pub mod block_sample;
pub mod dedup;
pub mod registry;
mod tls;
pub use registry::DriverRegistry;
pub use tls::{pinned_http_client, trust_ca_from_env, trusted_http_client};

#[derive(Debug, thiserror::Error)]
pub enum DriverError {
    /// The backend was reachable but returned an error (non-zero exit, API error).
    #[error("backend error: {0}")]
    Backend(String),
    /// The backend could not be reached (network, auth, missing binary).
    #[error("backend unreachable: {0}")]
    Unreachable(String),
    /// Failed to parse the backend's response.
    #[error("parse error: {0}")]
    Parse(String),
    /// This operation is not implemented in the current MVP slice.
    #[error("not implemented: {0}")]
    NotImplemented(&'static str),
}

/// A backend storage driver. Read-only methods are live in MVP slice 1; write-path methods
/// return `NotImplemented` until slice 2.
#[async_trait]
pub trait StorageDriver: Send + Sync {
    /// Stable identifier for the backend this driver instance manages.
    fn backend_id(&self) -> &str;

    /// True for a driver backed by static fixtures rather than a real rescan of the backend.
    /// Discovery uses this to skip pruning inventory rows the driver's `discover()` didn't
    /// report: a fixture's volume list is a fixed snapshot, not the authoritative current
    /// state, so an image this pass didn't mention (e.g. one created directly via a job,
    /// bypassing the fixture) must not be treated as deleted.
    fn is_fixture(&self) -> bool {
        false
    }

    /// Full discovery pass: cluster + pools + osds + volumes + health.
    async fn discover(&self) -> Result<DiscoveryResult, DriverError>;

    async fn health(&self) -> Result<StorageHealth, DriverError>;
    async fn list_pools(&self) -> Result<Vec<StoragePool>, DriverError>;
    async fn list_volumes(&self, pool: &str) -> Result<Vec<StorageVolume>, DriverError>;
    async fn metrics(&self) -> Result<Vec<MetricSample>, DriverError>;

    // ---- write path (MVP slice 2) ----
    async fn create_volume(
        &self,
        _req: CreateVolumeRequest,
    ) -> Result<CreateVolumeResult, DriverError> {
        Err(DriverError::NotImplemented("create_volume"))
    }
    async fn expand_volume(&self, _req: ExpandVolumeRequest) -> Result<(), DriverError> {
        Err(DriverError::NotImplemented("expand_volume"))
    }
    async fn delete_volume(&self, _req: DeleteVolumeRequest) -> Result<(), DriverError> {
        Err(DriverError::NotImplemented("delete_volume"))
    }
    async fn create_snapshot(
        &self,
        _req: CreateSnapshotRequest,
    ) -> Result<CreateSnapshotResult, DriverError> {
        Err(DriverError::NotImplemented("create_snapshot"))
    }
    async fn clone_snapshot(
        &self,
        _req: CloneSnapshotRequest,
    ) -> Result<CreateVolumeResult, DriverError> {
        Err(DriverError::NotImplemented("clone_snapshot"))
    }
    async fn delete_snapshot(&self, _req: DeleteSnapshotRequest) -> Result<(), DriverError> {
        Err(DriverError::NotImplemented("delete_snapshot"))
    }
    /// Recent activity windows (oldest first) of a filesystem volume, for ransomware assessment.
    /// Each is a JSON object with `bytes_written`, `files_modified`, `files_renamed`,
    /// `files_deleted` and `high_entropy_ratio`.
    async fn filesystem_activity(
        &self,
        _native_volume_id: &str,
    ) -> Result<Vec<serde_json::Value>, DriverError> {
        Err(DriverError::NotImplemented("filesystem_activity"))
    }
    /// One page of at most `limit` paths a filesystem volume created, modified, deleted or renamed
    /// since the snapshot it was cloned from. Read-only, metadata only. `cursor` continues an
    /// earlier listing.
    async fn filesystem_changes(
        &self,
        _native_volume_id: &str,
        _cursor: Option<&str>,
        _limit: u32,
    ) -> Result<FsChangesPage, DriverError> {
        Err(DriverError::NotImplemented("filesystem_changes"))
    }
    /// [`Self::filesystem_changes`] with a later snapshot of the same volume as the newer side:
    /// what changed from the snapshot the volume was cloned from to `target_snapshot_id` (an id
    /// [`Self::create_snapshot`] returned for this volume). Later writes do not appear. A snapshot
    /// of another filesystem is refused. Cursors are not interchangeable with the live listing's.
    async fn filesystem_changes_between(
        &self,
        _native_volume_id: &str,
        _target_snapshot_id: &str,
        _cursor: Option<&str>,
        _limit: u32,
    ) -> Result<FsChangesPage, DriverError> {
        Err(DriverError::NotImplemented("filesystem_changes_between"))
    }
    /// Compression and sharing savings of the whole backend, as the JSON the node reports
    /// (`extents`, `compressed_extents`, `shared_extents`, `logical_bytes`, `referenced_bytes`,
    /// `stored_bytes`). Cluster-wide, not per volume.
    async fn data_reduction(&self) -> Result<serde_json::Value, DriverError> {
        Err(DriverError::NotImplemented("data_reduction"))
    }
    /// Health and limits of the native cluster, as the raw per-node probe the driver collected:
    /// `{"nodes": [{endpoint, reachable, error, ready, ready_detail, status, metrics}],
    /// "filesystems": [...]}`. Read-only; the gateway derives the report from it.
    async fn native_health(&self) -> Result<serde_json::Value, DriverError> {
        Err(DriverError::NotImplemented("native_health"))
    }
    /// What dedup (and compression) would save on `pool`, without enabling either. Read-only but
    /// not free: it reads data, so `opts` bounds bytes and time.
    async fn estimate_dedup(
        &self,
        _pool: &str,
        _opts: DedupEstimateOptions,
    ) -> Result<DedupEstimate, DriverError> {
        Err(DriverError::NotImplemented("estimate_dedup"))
    }
    /// Samples the extents that changed between two snapshots of a block volume and measures how
    /// random they look. Read-only, but it reads data, so `opts` bounds bytes and time.
    async fn sample_block_changes(
        &self,
        _native_volume_id: &str,
        _from_snap: &str,
        _to_snap: &str,
        _opts: BlockChangeOptions,
    ) -> Result<BlockChangeSample, DriverError> {
        Err(DriverError::NotImplemented("sample_block_changes"))
    }
    /// The extents of a block volume that differ between snapshot `from` and the later snapshot
    /// `to`; without `from`, the extents allocated at `to`. Read-only; no volume data is read.
    async fn changed_extents(
        &self,
        _native_volume_id: &str,
        _from_snap: Option<&str>,
        _to_snap: &str,
        _opts: BlockExtentOptions,
    ) -> Result<BlockExtentPage, DriverError> {
        Err(DriverError::NotImplemented("changed_extents"))
    }
    /// Retention-locks (WORM) a snapshot for `retain_secs` from now and returns the Unix second it
    /// unlocks at. A lock can be extended but never shortened; delete is refused until it expires.
    async fn lock_snapshot(
        &self,
        _native_snapshot_id: &str,
        _retain_secs: u64,
    ) -> Result<u64, DriverError> {
        Err(DriverError::NotImplemented("lock_snapshot"))
    }
    /// Clears a retention lock. The gateway calls this only after two distinct admins confirm.
    async fn unlock_snapshot(&self, _native_snapshot_id: &str) -> Result<(), DriverError> {
        Err(DriverError::NotImplemented("unlock_snapshot"))
    }

    // ---- block data path (backends whose volumes the gateway can read/write directly) ----
    /// `len` bytes at `offset` of a block volume; never-written bytes read as zeros.
    async fn read_volume(
        &self,
        _volume_id: &str,
        _offset: u64,
        _len: u64,
    ) -> Result<Vec<u8>, DriverError> {
        Err(DriverError::NotImplemented("read_volume"))
    }
    async fn write_volume(
        &self,
        _volume_id: &str,
        _offset: u64,
        _data: Vec<u8>,
    ) -> Result<(), DriverError> {
        Err(DriverError::NotImplemented("write_volume"))
    }

    // ---- Ceph-native introspection (read-only; other backends return NotImplemented) ----
    /// `rbd mirror pool info <pool>` — the pool's mirroring `mode` and `peers`.
    async fn ceph_pool_mirror_info(&self, _pool: &str) -> Result<serde_json::Value, DriverError> {
        Err(DriverError::NotImplemented("ceph_pool_mirror_info"))
    }
    /// `ceph status -f json` — cluster health, mon quorum, mgr, osdmap, pgmap, client I/O.
    async fn ceph_status(&self) -> Result<serde_json::Value, DriverError> {
        Err(DriverError::NotImplemented("ceph_status"))
    }
    /// `ceph osd tree -f json` — the CRUSH hierarchy (roots → hosts → OSDs).
    async fn ceph_osd_tree(&self) -> Result<serde_json::Value, DriverError> {
        Err(DriverError::NotImplemented("ceph_osd_tree"))
    }
    /// `ceph df detail -f json` — cluster + per-pool capacity/usage/objects.
    async fn ceph_df(&self) -> Result<serde_json::Value, DriverError> {
        Err(DriverError::NotImplemented("ceph_df"))
    }
    /// `ceph osd df -f json` — per-OSD utilization (size/used/avail/%, PG count).
    async fn ceph_osd_df(&self) -> Result<serde_json::Value, DriverError> {
        Err(DriverError::NotImplemented("ceph_osd_df"))
    }
    /// `ceph osd ok-to-stop` — whether stopping these OSDs together leaves every PG available.
    /// The result carries `ok_to_stop` (bool) and, from Ceph, the PG counts behind the answer.
    async fn ceph_osd_ok_to_stop(
        &self,
        _osd_ids: &[i64],
    ) -> Result<serde_json::Value, DriverError> {
        Err(DriverError::NotImplemented("ceph_osd_ok_to_stop"))
    }
    /// `ceph osd out <id>`: stop placing data on one OSD so Ceph drains it.
    async fn ceph_osd_out(&self, _osd_id: i64) -> Result<(), DriverError> {
        Err(DriverError::NotImplemented("ceph_osd_out"))
    }
    /// `ceph osd safe-to-destroy <id>`: whether destroying this OSD leaves no data less durable.
    /// The result carries `safe_to_destroy` (bool) and, when not safe, Ceph's `reason`.
    async fn ceph_osd_safe_to_destroy(
        &self,
        _osd_id: i64,
    ) -> Result<serde_json::Value, DriverError> {
        Err(DriverError::NotImplemented("ceph_osd_safe_to_destroy"))
    }
    /// `ceph osd purge <id> --yes-i-really-mean-it`: remove an OSD from the cluster map, CRUSH map
    /// and auth. It does not touch the disk. Callers must check safe-to-destroy first.
    async fn ceph_osd_purge(&self, _osd_id: i64) -> Result<(), DriverError> {
        Err(DriverError::NotImplemented("ceph_osd_purge"))
    }
    /// `ceph device ls -f json` — every drive Ceph tracks, where it sits, which daemons use it and,
    /// when the device-health module has a prediction, its life expectancy.
    async fn ceph_device_ls(&self) -> Result<serde_json::Value, DriverError> {
        Err(DriverError::NotImplemented("ceph_device_ls"))
    }
    /// `ceph device get-health-metrics <devid>` — the SMART scrapes Ceph's device-health module
    /// holds for one drive, keyed by scrape timestamp. For NVMe each scrape carries
    /// `nvme_smart_health_information_log` (wear, media errors, spare, temperature).
    /// `ceph osd metadata` — a list with one object per OSD (`id`, `hostname`, `osd_objectstore`,
    /// `ceph_version`, ...). Which keys are present varies by Ceph release.
    async fn ceph_osd_metadata(&self) -> Result<serde_json::Value, DriverError> {
        Err(DriverError::NotImplemented("ceph_osd_metadata"))
    }
    async fn ceph_device_health(&self, _devid: &str) -> Result<serde_json::Value, DriverError> {
        Err(DriverError::NotImplemented("ceph_device_health"))
    }
}
