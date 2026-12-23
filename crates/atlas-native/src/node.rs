// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! A runnable native storage node (`atlas-native-node`): any combination of a data node and a
//! metadata replica (Raft + engine), plus an HTTP endpoint for health, metrics, status and a small
//! volume API, and periodic repair/GC on the metadata leader.

use std::{
    collections::BTreeMap,
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use serde::Deserialize;
use serde_json::json;

use crate::{
    data_node::{DataAuth, DataNodeServer, DataServe, RemoteDevice},
    device::{BlockStore, FailedDevice},
    ec::EcScheme,
    engine::{
        check_export_name, nap, run_folders, DeltaConfig, EngineConfig, MetaBackend, NativeEngine,
        NativeError, ObjectKind, RepairStats, TierPolicy, TierStats,
    },
    gc::GcStats,
    grant::GrantKey,
    http::{Handler, HttpServer, Request, Response},
    metadata::MetaError,
    metrics::{self, PromText},
    object::{DirObjectStore, ObjectStore},
    placement::{FailureDomain, Node, PlacementPolicy},
    prealloc::{open_device, PreallocConfig},
    raft::{RaftConfig, RaftError, Role},
    raft_server::{RaftMux, RaftServer},
    raw::DeviceBackend,
    rebuild::{Pacer, RebuildConfig, RebuildStatus, Rebuilder},
    restart::{RestartPolicy, Restarts},
    tls::{TlsIdentity, TlsPaths},
};

mod authz;
mod cache_leases;
mod fs_api;
mod health;
mod shards;
mod transfers;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeConfig {
    pub node_id: String,
    pub data_dir: PathBuf,
    pub http_listen: SocketAddr,
    /// File holding a bearer token required on every `/v1/*` request. Its holder is the
    /// administrator: it may call everything.
    #[serde(default)]
    pub api_token_file: Option<PathBuf>,
    /// JSON list of named tokens limited to roles and, optionally, to filesystems and volumes
    /// (`docs/NATIVE_NODE.md`, "API tokens"). With it, every `/v1/*` request needs one of
    /// these or the `api_token_file` token.
    #[serde(default)]
    pub api_tokens_file: Option<PathBuf>,
    /// Mutual TLS for the Raft and data-node transports (not the HTTP endpoint).
    #[serde(default)]
    pub tls: Option<TlsFiles>,
    /// Serve the HTTP API over TLS.
    #[serde(default)]
    pub http_tls: Option<HttpTlsFiles>,
    #[serde(default)]
    pub data_node: Option<DataNodeRole>,
    #[serde(default)]
    pub metadata: Option<MetadataRole>,
    #[serde(default = "default_max_request_bytes")]
    pub max_request_bytes: usize,
    /// File holding the secret (at least 16 bytes) behind write grants, identical on every data
    /// node and metadata node. A data node that has it refuses any write without a grant, and a
    /// metadata leader that has it can lease direct client writes (`direct-write`); without it
    /// the data nodes accept writes from anyone who can reach them (the pre-existing model) and
    /// direct writes are refused.
    #[serde(default)]
    pub grant_key_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TlsFiles {
    pub ca: PathBuf,
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpTlsFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
    /// When set, every `/v1/*` request must present a client certificate signed by this CA
    /// (on top of the bearer token, if one is configured). `/healthz`, `/readyz` and `/metrics`
    /// stay reachable without one so probes and scrapers keep working.
    #[serde(default)]
    pub client_ca: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataNodeRole {
    pub listen: SocketAddr,
    /// Devices to serve, in index order. Empty: one `file` device at `<data_dir>/data/nvme0.data`.
    #[serde(default)]
    pub devices: Vec<DeviceConfig>,
    /// Zero each `file` device ahead of its appends (`docs/NATIVE_NODE.md`,
    /// "Preallocation"); off by default.
    #[serde(default)]
    pub preallocate: PreallocConfig,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceConfig {
    /// A regular file, or a block device for the `aligned` and `io_uring` backends.
    pub path: PathBuf,
    #[serde(default)]
    pub backend: DeviceBackend,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetadataRole {
    pub listen: SocketAddr,
    /// Every metadata voter: Raft node id to `host:port` (resolved on each connect). This node's
    /// own entry, if listed, is ignored, so one file can describe the whole group.
    pub peers: BTreeMap<String, String>,
    /// Initial voters, used until the first membership change (default: every `peers` entry).
    /// A node not listed starts as a non-voter and waits to be added through `POST /v1/members`.
    #[serde(default)]
    pub bootstrap: Option<Vec<String>>,
    pub data_nodes: Vec<DataNodeSpec>,
    #[serde(default = "default_replicas")]
    pub replicas: usize,
    /// Erasure-code extents of at least `erasure_min_bytes` (default 64 KiB) as `"<data>+<parity>"`
    /// shards (e.g. `"4+2"`, `"8+3"`), each on its own data node; smaller extents keep
    /// `replicas` copies. Applies to extents written from then on.
    #[serde(default)]
    pub erasure: Option<EcScheme>,
    #[serde(default = "default_erasure_min_bytes")]
    pub erasure_min_bytes: usize,
    /// LZ4-compress new extents that shrink by at least 12.5% (before replication or erasure
    /// coding). Existing extents stay as written and always remain readable.
    #[serde(default)]
    pub compression: bool,
    /// Share identical extents instead of storing copies (needs every metadata node on a build
    /// that understands shared installs before it is turned on).
    #[serde(default)]
    pub dedup: bool,
    /// Content-defined fingerprint switch. Off: dedup stays whole-extent and inside this group.
    /// On: the reduction report says so. Writes do not share across groups yet (`cdc`).
    #[serde(default)]
    pub cross_group_dedup: bool,
    /// Writes that create a cell's extent or replace all of it hold the group's write lock only
    /// to propose, not while they wait for the commit (`docs/NATIVE_METADATA.md`, "Concurrent
    /// commits"); off by default. It takes effect on the node that leads a group.
    #[serde(default)]
    pub concurrent_commits: Option<bool>,
    /// A truncate into an extent is one metadata command once every metadata node decodes it,
    /// so no failure leaves half of it (`docs/NATIVE_FS.md`, "Atomic truncate"); off by
    /// default, because a build without the command cannot read a log that holds one. It takes
    /// effect on the node that leads a group.
    #[serde(default)]
    pub atomic_truncate: Option<bool>,
    /// Spread new data over all data nodes ([`EngineConfig::spread_placement`]). Unset is on
    /// for a node, though off in the engine's own default.
    #[serde(default)]
    pub spread_placement: Option<bool>,
    /// Commit writes with at least this many copies and add the rest later
    /// ([`EngineConfig::min_replicas`]). Unset requires all `replicas`.
    #[serde(default)]
    pub min_replicas: Option<usize>,
    /// Ids of `data_nodes` to empty ([`EngineConfig::drain_nodes`]).
    #[serde(default)]
    pub drain_nodes: Vec<String>,
    /// Balance stored data between data nodes to within this percentage of each node's share
    /// ([`EngineConfig::rebalance_threshold_percent`]). Unset moves nothing.
    #[serde(default)]
    pub rebalance_threshold_percent: Option<u32>,
    #[serde(default = "default_extent_bytes")]
    pub extent_bytes: usize,
    #[serde(default = "default_tick_ms")]
    pub tick_ms: u64,
    #[serde(default = "default_proposal_timeout_ms")]
    pub proposal_timeout_ms: u64,
    /// Sync the Raft leader's log on a thread of its own, in parallel with replication
    /// (`docs/NATIVE_METADATA.md`); off by default. Per node: members may differ.
    #[serde(default)]
    pub parallel_log_sync: Option<bool>,
    /// Time between the starts of two scrub passes of the rebuild controller; 0 disables the
    /// controller (scrub and rebuild).
    #[serde(default = "default_repair_interval_secs")]
    pub repair_interval_secs: u64,
    /// How long a data node must fail every request before its replicas and shards are
    /// rebuilt on other nodes.
    #[serde(default = "default_rebuild_delay_secs")]
    pub rebuild_delay_secs: u64,
    /// Cap on rebuild traffic (bytes read plus written per second, per group); 0 is unlimited.
    #[serde(default = "default_rebuild_bytes_per_sec")]
    pub rebuild_bytes_per_sec: u64,
    /// Cap on scrub traffic (bytes per second, per group); 0 is unlimited.
    #[serde(default = "default_scrub_bytes_per_sec")]
    pub scrub_bytes_per_sec: u64,
    /// 0 disables the background GC loop.
    #[serde(default = "default_gc_interval_secs")]
    pub gc_interval_secs: u64,
    /// Raft groups the namespace is sharded across, all on `listen`. Every metadata node must
    /// run the same number. Raising it later is safe (existing objects stay in their group);
    /// lowering it would strand the objects of the groups dropped.
    #[serde(default = "default_groups")]
    pub groups: u32,
    /// Unchanged inodes each group keeps in memory (at least 64); the rest are read from its
    /// catalog store when needed.
    #[serde(default = "default_cache_inodes")]
    pub cache_inodes: usize,
    /// Page cache of each group's catalog store (at least 1 MiB).
    #[serde(default = "default_store_cache_bytes")]
    pub store_cache_bytes: usize,
    /// Store small overwrites as deltas beside their extent (`docs/NATIVE_DELTA_WRITES.md`);
    /// off by default.
    #[serde(default)]
    pub delta_writes: DeltaConfig,
    /// Move cold extents to object storage (`docs/NATIVE_NODE.md`, "Tiering").
    #[serde(default)]
    pub tiering: Option<TieringConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TieringConfig {
    pub store: ObjectStoreConfig,
    /// Key prefix; each metadata group adds `g<N>/`. Ends with `/`.
    #[serde(default = "default_tier_prefix")]
    pub prefix: String,
    /// How long an extent must go unwritten and unread before it is tiered.
    #[serde(default = "default_cold_after_secs")]
    pub cold_after_secs: u64,
    /// Time between tiering passes; 0 tiers only on `POST /v1/tier` (reads of tiered extents
    /// work either way).
    #[serde(default = "default_tier_interval_secs")]
    pub interval_secs: u64,
    /// Upload rate cap per group; 0 is unlimited.
    #[serde(default = "default_tier_bytes_per_sec")]
    pub bytes_per_sec: u64,
    /// Smaller extents stay on the data nodes.
    #[serde(default = "default_tier_min_bytes")]
    pub min_extent_bytes: usize,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum ObjectStoreConfig {
    /// Files under a directory every metadata node mounts (or a single-node cluster's disk).
    Dir { path: PathBuf },
    /// An S3-compatible bucket: Ceph RGW (e.g. a Rook `ObjectBucketClaim`), MinIO, AWS, ...
    /// Needs a build with the `s3` feature.
    S3 {
        endpoint: String,
        #[serde(default)]
        region: String,
        bucket: String,
        access_key_file: PathBuf,
        secret_key_file: PathBuf,
    },
}

impl ObjectStoreConfig {
    fn open(&self) -> Result<Arc<dyn ObjectStore>, NativeError> {
        match self {
            Self::Dir { path } => Ok(Arc::new(DirObjectStore::new(path)?)),
            #[cfg(feature = "s3")]
            Self::S3 {
                endpoint,
                region,
                bucket,
                access_key_file,
                secret_key_file,
            } => {
                let key = std::fs::read_to_string(access_key_file)?;
                let secret = std::fs::read_to_string(secret_key_file)?;
                Ok(Arc::new(crate::object::S3ObjectStore::new(
                    endpoint,
                    region,
                    bucket,
                    key.trim(),
                    secret.trim(),
                )?))
            }
            #[cfg(not(feature = "s3"))]
            Self::S3 { .. } => Err(NativeError::Invalid(
                "metadata.tiering.store.s3 needs a build with the atlas-native `s3` feature".into(),
            )),
        }
    }
}

fn default_tier_prefix() -> String {
    "atlas-native/".into()
}
fn default_cold_after_secs() -> u64 {
    30 * 24 * 3600
}
fn default_tier_interval_secs() -> u64 {
    3600
}
fn default_tier_bytes_per_sec() -> u64 {
    64 << 20
}
fn default_tier_min_bytes() -> usize {
    1 << 20
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataNodeSpec {
    /// Must equal that data node's `node_id` (it is also its TLS server name).
    pub id: String,
    /// `host:port`, resolved on each connect.
    pub addr: String,
    #[serde(default)]
    pub zone: Option<String>,
    #[serde(default)]
    pub rack: Option<String>,
    /// Defaults to `id`: one data node per host.
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default = "default_free_bytes")]
    pub free_bytes: u64,
    /// How many devices that data node serves (its `data_node.devices`). Raise this only once
    /// the data node runs a version that serves several devices.
    #[serde(default = "default_devices")]
    pub devices: usize,
}

fn default_devices() -> usize {
    1
}
fn default_groups() -> u32 {
    1
}
fn default_cache_inodes() -> usize {
    crate::store::DEFAULT_CACHE_INODES
}
fn default_store_cache_bytes() -> usize {
    crate::store::DEFAULT_STORE_CACHE_BYTES
}
/// Upper bound on `metadata.groups`: each group runs its own Raft log and engine.
pub const MAX_GROUPS: u32 = 64;

fn default_max_request_bytes() -> usize {
    64 << 20
}
fn default_replicas() -> usize {
    3
}
fn default_erasure_min_bytes() -> usize {
    crate::engine::DEFAULT_ERASURE_MIN_BYTES
}
fn default_extent_bytes() -> usize {
    4 << 20
}
fn default_tick_ms() -> u64 {
    50
}
fn default_proposal_timeout_ms() -> u64 {
    5000
}
fn default_repair_interval_secs() -> u64 {
    300
}
fn default_rebuild_delay_secs() -> u64 {
    60
}
fn default_rebuild_bytes_per_sec() -> u64 {
    256 << 20
}
fn default_scrub_bytes_per_sec() -> u64 {
    64 << 20
}
fn default_gc_interval_secs() -> u64 {
    60
}
fn default_free_bytes() -> u64 {
    1 << 40
}

impl NodeConfig {
    /// Reads a JSON config, first replacing every `${NAME}` with the environment variable
    /// `NAME` (e.g. `${POD_NAME}` in a StatefulSet); an unset variable is an error.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, NativeError> {
        let raw = std::fs::read_to_string(path)?;
        let expanded = expand_env(&raw, |k| std::env::var(k).ok())?;
        let cfg: Self = serde_json::from_str(&expanded)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// The other voters (this node's own entry removed).
    pub fn raft_peers(&self) -> BTreeMap<String, String> {
        self.metadata
            .as_ref()
            .map(|m| {
                m.peers
                    .iter()
                    .filter(|(id, _)| **id != self.node_id)
                    .map(|(id, a)| (id.clone(), a.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn validate(&self) -> Result<(), NativeError> {
        let invalid = |m: String| Err(NativeError::Invalid(m));
        if self.node_id.is_empty() {
            return invalid("node_id must not be empty".into());
        }
        if self.data_node.is_none() && self.metadata.is_none() {
            return invalid("enable at least one of data_node or metadata".into());
        }
        if let Some(d) = &self.data_node {
            d.preallocate.validate()?;
            if d.preallocate.enabled && d.devices.iter().any(|d| d.backend != DeviceBackend::File) {
                return invalid("data_node.preallocate applies to file devices only".into());
            }
        }
        if let Some(m) = &self.metadata {
            for (what, addr) in m.peers.values().map(|a| ("metadata.peers", a)).chain(
                m.data_nodes
                    .iter()
                    .map(|d| ("metadata.data_nodes", &d.addr)),
            ) {
                if !valid_host_port(addr) {
                    return invalid(format!("{what}: {addr:?} is not host:port"));
                }
            }
            if let Some(b) = &m.bootstrap {
                if b.is_empty() {
                    return invalid("metadata.bootstrap must not be empty".into());
                }
                if let Some(id) = b
                    .iter()
                    .find(|id| **id != self.node_id && !m.peers.contains_key(*id))
                {
                    return invalid(format!(
                        "metadata.bootstrap: {id} has no metadata.peers entry"
                    ));
                }
            }
            if m.replicas == 0 || m.replicas > m.data_nodes.len() {
                return invalid(format!(
                    "metadata.replicas ({}) must be between 1 and the number of data_nodes ({})",
                    m.replicas,
                    m.data_nodes.len()
                ));
            }
            if let Some(e) = m.erasure {
                if e.shards() > m.data_nodes.len() {
                    return invalid(format!(
                        "metadata.erasure {e} needs {} data_nodes, {} configured",
                        e.shards(),
                        m.data_nodes.len()
                    ));
                }
            }
            if m.extent_bytes == 0 || m.extent_bytes as u64 > crate::data_node::MAX_PAYLOAD {
                return invalid("metadata.extent_bytes out of range".into());
            }
            if m.tick_ms == 0 {
                return invalid("metadata.tick_ms must be > 0".into());
            }
            if !(1..=MAX_GROUPS).contains(&m.groups) {
                return invalid(format!(
                    "metadata.groups must be between 1 and {MAX_GROUPS}"
                ));
            }
            m.delta_writes.validate()?;
            if let Some(t) = &m.tiering {
                let p = &t.prefix;
                if p.is_empty()
                    || !p.ends_with('/')
                    || p.starts_with('/')
                    || p.split('/').any(|s| s == "." || s == "..")
                    || p.contains("//")
                {
                    return invalid(format!(
                        "metadata.tiering.prefix {p:?} must be a relative path ending in /"
                    ));
                }
            }
            let mut ids: Vec<&str> = m.data_nodes.iter().map(|d| d.id.as_str()).collect();
            ids.sort_unstable();
            if ids.windows(2).any(|w| w[0] == w[1]) {
                return invalid("metadata.data_nodes ids must be unique".into());
            }
            if let Some(id) = m
                .drain_nodes
                .iter()
                .find(|id| !m.data_nodes.iter().any(|d| d.id == **id))
            {
                return invalid(format!("metadata.drain_nodes: {id:?} is not a data node"));
            }
            if m.rebalance_threshold_percent
                .is_some_and(|p| !(1..=100).contains(&p))
            {
                return invalid(
                    "metadata.rebalance_threshold_percent must be between 1 and 100".into(),
                );
            }
            // The rebuild controller does the moving, and it is off without scrubbing.
            if m.repair_interval_secs == 0
                && (!m.drain_nodes.is_empty() || m.rebalance_threshold_percent.is_some())
            {
                return invalid(
                    "metadata.drain_nodes and rebalance_threshold_percent need \
                     repair_interval_secs above 0"
                        .into(),
                );
            }
        }
        Ok(())
    }
}

/// The near-full and full limits of the data nodes ([`EngineConfig::nearfull_percent`],
/// [`EngineConfig::full_percent`]). They act on a group's leader.
const NEARFULL_ENV: &str = "ATLAS_NATIVE_NEARFULL_PERCENT";
const FULL_ENV: &str = "ATLAS_NATIVE_FULL_PERCENT";

/// A percentage from the environment; unset or empty is none.
fn percent_env(name: &str) -> Result<Option<u32>, NativeError> {
    let value = std::env::var_os(name).unwrap_or_default();
    let value = value.to_string_lossy();
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    value
        .parse()
        .map(Some)
        .map_err(|_| NativeError::Invalid(format!("{name} must be a whole number from 1 to 100")))
}

fn valid_host_port(addr: &str) -> bool {
    addr.rsplit_once(':')
        .is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok())
}

/// Pre-bound sockets, for callers (tests, socket activation) that must know addresses up front.
/// A missing listener is bound from the config.
#[derive(Debug, Default)]
pub struct Listeners {
    pub http: Option<TcpListener>,
    pub data_node: Option<TcpListener>,
    pub metadata: Option<TcpListener>,
}

#[derive(Debug, Default)]
struct TaskStats {
    runs: AtomicU64,
    errors: AtomicU64,
}

struct NodeShared {
    id: String,
    auth: authz::ApiAuth,
    /// Caps request bodies and read lengths alike.
    max_io_bytes: usize,
    require_client_cert: bool,
    /// Bounds `POST /v1/members` (joint and final entries, including a new voter catching up).
    membership_timeout: Duration,
    /// `(extent_bytes, replicas)` of the metadata role, reported by `/v1/status`.
    layout: Option<(usize, usize)>,
    /// The metadata groups this node replicates (empty without the metadata role).
    groups: Vec<MetaGroup>,
    data: Mutex<Option<DataNodeServer>>,
    stop: AtomicBool,
    repair: TaskStats,
    gc: TaskStats,
    /// Delta folds attempted by the background folders.
    fold: TaskStats,
    last_repair: Mutex<Option<RepairStats>>,
    /// The rebuild controller's status for each group, once this node has led it.
    rebuild: Mutex<Vec<Option<RebuildStatus>>>,
    /// Tiering policy and upload rate cap, when an object store is configured.
    tiering: Option<(TierPolicy, u64)>,
    tier: TaskStats,
    last_tier: Mutex<Option<TierStats>>,
    /// Snapshot exports and imports (with an object store configured).
    transfers: transfers::Transfers,
    /// Client sessions this node expired as a group leader.
    sessions_expired: AtomicU64,
    /// Files-only GPU/GDS capability probe taken at startup. Unverified on real GPU hardware.
    gpu_io: crate::gpu::GpuReport,
    /// Which storage failures ask for a restart, counted in `data_dir/restarts.json`.
    restarts: Restarts,
}

/// One metadata Raft group on this node and the engine committing through it.
struct MetaGroup {
    raft: Arc<RaftServer>,
    engine: NativeEngine,
    /// Cache leases this replica granted while leading the group.
    leases: cache_leases::CacheLeases,
}

/// Group 0 keeps the directories of a node that predates groups.
fn group_dir(root: &Path, name: &str, group: u32) -> PathBuf {
    if group == 0 {
        root.join(name)
    } else {
        root.join(format!("{name}-g{group}"))
    }
}

/// Objects in a group above `groups` would become unreachable, so a lowered count is refused.
fn refuse_fewer_groups(root: &Path, groups: u32) -> Result<(), NativeError> {
    for entry in std::fs::read_dir(root)? {
        let name = entry?.file_name();
        let Some(g) = name
            .to_str()
            .and_then(|n| n.strip_prefix("raft-g"))
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        if g >= groups {
            return Err(NativeError::Invalid(format!(
                "metadata.groups is {groups} but {} holds group {g}; the group count can be \
                 raised but never lowered",
                root.display()
            )));
        }
    }
    Ok(())
}

pub struct NativeNode {
    shared: Arc<NodeShared>,
    http: Option<HttpServer>,
    http_addr: SocketAddr,
    data_addr: Option<SocketAddr>,
    raft_addr: Option<SocketAddr>,
    loops: Vec<JoinHandle<()>>,
}

impl NativeNode {
    pub fn start(cfg: NodeConfig) -> Result<Self, NativeError> {
        Self::start_with(cfg, Listeners::default())
    }

    /// Offers `transport` for `RdmaUpgrade` on this node's data port (when it has one), as
    /// `ATLAS_NATIVE_RDMA=1` offers the verbs transport. For tests with a fake transport.
    pub fn offer_rdma_transport(&self, transport: Arc<dyn crate::rdma_link::RdmaTransport>) {
        if let Ok(d) = self.shared.data.lock() {
            if let Some(d) = d.as_ref() {
                d.set_rdma_transport(transport);
            }
        }
    }

    pub fn start_with(cfg: NodeConfig, listeners: Listeners) -> Result<Self, NativeError> {
        Self::start_inner(cfg, listeners, None)
    }

    /// [`Self::start_with`] serving `devices` on the data node in place of the configured ones.
    #[cfg(test)]
    pub(crate) fn start_with_devices(
        cfg: NodeConfig,
        listeners: Listeners,
        devices: Vec<Arc<dyn BlockStore>>,
    ) -> Result<Self, NativeError> {
        Self::start_inner(cfg, listeners, Some(devices))
    }

    fn start_inner(
        cfg: NodeConfig,
        listeners: Listeners,
        injected: Option<Vec<Arc<dyn BlockStore>>>,
    ) -> Result<Self, NativeError> {
        cfg.validate()?;
        std::fs::create_dir_all(&cfg.data_dir)?;
        let restart_policy = RestartPolicy::from_env().map_err(NativeError::Invalid)?;
        let tls = cfg
            .tls
            .as_ref()
            .map(|t| TlsIdentity::from_pem_files(&t.ca, &t.cert, &t.key))
            .transpose()?;
        let auth = authz::ApiAuth::load(
            cfg.api_token_file.as_deref(),
            cfg.api_tokens_file.as_deref(),
        )?;
        let grant_key = cfg
            .grant_key_file
            .as_ref()
            .map(|p| -> Result<GrantKey, NativeError> {
                let raw = std::fs::read_to_string(p)?;
                GrantKey::new(raw.trim().as_bytes())
            })
            .transpose()?;
        let http_tls = cfg
            .http_tls
            .as_ref()
            .map(|t| -> Result<_, NativeError> {
                let ca = t.client_ca.as_ref().map(std::fs::read).transpose()?;
                Ok(crate::tls::http_server_config(
                    &std::fs::read(&t.cert)?,
                    &std::fs::read(&t.key)?,
                    ca.as_deref(),
                )?)
            })
            .transpose()?;

        let data_auth = data_client_auth();
        let tls_paths = cfg.tls.as_ref().map(|t| TlsPaths {
            ca: t.ca.clone(),
            cert: t.cert.clone(),
            key: t.key.clone(),
        });
        let mut data_addr = None;
        let data = match &cfg.data_node {
            Some(role) => {
                let l = match listeners.data_node {
                    Some(l) => l,
                    None => TcpListener::bind(role.listen)?,
                };
                let root = cfg.data_dir.join("data");
                let devices = if let Some(devices) = injected {
                    devices
                } else if role.devices.is_empty() {
                    let path = root.join("nvme0.data");
                    let (file, prepare) = (DeviceBackend::File, &role.preallocate);
                    vec![open_or_failed(
                        &path,
                        open_device(&path, file, &root, prepare),
                    )?]
                } else {
                    role.devices
                        .iter()
                        .enumerate()
                        .map(|(i, d)| {
                            let hwm_dir = root.join(format!("dev{i}"));
                            open_or_failed(
                                &d.path,
                                open_device(&d.path, d.backend, &hwm_dir, &role.preallocate),
                            )
                        })
                        .collect::<Result<Vec<_>, _>>()?
                };
                let srv = DataNodeServer::start_guarded(
                    cfg.node_id.clone(),
                    root,
                    devices,
                    l,
                    DataServe {
                        tls: tls.clone(),
                        grant_key: grant_key.clone(),
                        auth: data_auth.clone(),
                        tls_paths: tls_paths.clone(),
                    },
                )?;
                data_addr = Some(srv.local_addr());
                Some(srv)
            }
            None => None,
        };

        let mut raft_addr = None;
        let mut groups = Vec::new();
        let intervals = match &cfg.metadata {
            Some(m) => {
                let l = match listeners.metadata {
                    Some(l) => l,
                    None => TcpListener::bind(m.listen)?,
                };
                refuse_fewer_groups(&cfg.data_dir, m.groups)?;
                let mux = RaftMux::start(l, tls.as_ref())?;
                raft_addr = Some(mux.local_addr());
                let objects = m.tiering.as_ref().map(|t| t.store.open()).transpose()?;
                let peers = cfg.raft_peers();
                let io_timeout = Duration::from_millis(m.proposal_timeout_ms);
                for g in 0..m.groups {
                    let mut rcfg = RaftConfig::new(
                        cfg.node_id.clone(),
                        peers.keys().cloned().collect(),
                        group_dir(&cfg.data_dir, "raft", g),
                    );
                    rcfg.bootstrap = m.bootstrap.clone();
                    rcfg.catalog_cache_inodes = m.cache_inodes;
                    rcfg.catalog_cache_bytes = m.store_cache_bytes;
                    if let Some(on) = m.parallel_log_sync {
                        rcfg.parallel_log_sync = on;
                    }
                    let server = Arc::new(RaftServer::start_in(
                        &mux,
                        g,
                        rcfg,
                        peers.clone(),
                        Duration::from_millis(m.tick_ms),
                        tls.clone(),
                    )?);
                    let mut stores = Vec::new();
                    for d in &m.data_nodes {
                        let mut devs: Vec<Arc<dyn BlockStore>> = Vec::new();
                        for index in 0..d.devices.max(1) {
                            let mut dev = match &tls {
                                Some(id) => RemoteDevice::with_tls(&d.addr, &d.id, id, io_timeout)?,
                                None => RemoteDevice::new(&d.addr, io_timeout),
                            };
                            if let Some(k) = &grant_key {
                                dev = dev.with_grant_key(k.clone());
                            }
                            // A client certificate already satisfies data-node auth. The bearer
                            // is the proof when this metadata node is not using TLS.
                            if tls.is_none() {
                                if let Some(token) = &data_auth.token {
                                    dev = dev.with_bearer(token.clone());
                                }
                            }
                            devs.push(Arc::new(dev.on_device(index).in_group(g)));
                        }
                        let spec = Node {
                            id: d.id.clone(),
                            failure_domain: FailureDomain {
                                zone: d.zone.clone().unwrap_or_default(),
                                rack: d.rack.clone().unwrap_or_else(|| d.id.clone()),
                                host: d.host.clone().unwrap_or_else(|| d.id.clone()),
                            },
                            free_bytes: d.free_bytes,
                            healthy: true,
                        };
                        stores.push((spec, devs));
                    }
                    let mut ecfg = EngineConfig::new(group_dir(&cfg.data_dir, "engine", g));
                    ecfg.extent_bytes = m.extent_bytes;
                    ecfg.erasure = m.erasure;
                    ecfg.erasure_min_bytes = m.erasure_min_bytes;
                    ecfg.compression = m.compression;
                    ecfg.dedup = m.dedup;
                    ecfg.cross_group_dedup = m.cross_group_dedup;
                    if let Some(on) = m.concurrent_commits {
                        ecfg.concurrent_commits = on;
                    }
                    if let Some(on) = m.atomic_truncate {
                        ecfg.atomic_truncate = on;
                    }
                    ecfg.spread_placement = m.spread_placement.unwrap_or(true);
                    ecfg.nearfull_percent = percent_env(NEARFULL_ENV)?;
                    ecfg.full_percent = percent_env(FULL_ENV)?;
                    ecfg.min_replicas = m.min_replicas;
                    ecfg.drain_nodes = m.drain_nodes.iter().cloned().collect();
                    ecfg.rebalance_threshold_percent = m.rebalance_threshold_percent;
                    ecfg.delta_writes = m.delta_writes.clone();
                    ecfg.grant_key = grant_key.clone();
                    ecfg.meta_group = g;
                    ecfg.catalog_cache_inodes = m.cache_inodes;
                    ecfg.catalog_cache_bytes = m.store_cache_bytes;
                    if let (Some(store), Some(t)) = (&objects, &m.tiering) {
                        ecfg.objects = Some(store.clone());
                        ecfg.object_prefix = format!("{}g{g}/", t.prefix);
                        ecfg.export_prefix = t.prefix.clone();
                    }
                    ecfg.placement = PlacementPolicy {
                        replicas: m.replicas,
                        ..PlacementPolicy::default()
                    };
                    let engine = NativeEngine::open_with_devices(
                        ecfg,
                        stores,
                        MetaBackend::Raft {
                            server: server.clone(),
                            timeout: io_timeout,
                        },
                    )?;
                    groups.push(MetaGroup {
                        raft: server,
                        engine,
                        leases: Default::default(),
                    });
                }
                let rebuild = (m.repair_interval_secs > 0).then(|| RebuildConfig {
                    delay: Duration::from_secs(m.rebuild_delay_secs),
                    rebuild_bytes_per_sec: m.rebuild_bytes_per_sec,
                    scrub_interval: Duration::from_secs(m.repair_interval_secs),
                    scrub_bytes_per_sec: m.scrub_bytes_per_sec,
                });
                let tier = m.tiering.as_ref().map(|t| {
                    (
                        TierPolicy {
                            cold_after: Duration::from_secs(t.cold_after_secs),
                            min_bytes: t.min_extent_bytes,
                        },
                        t.bytes_per_sec,
                        t.interval_secs,
                    )
                });
                let fold = Duration::from_millis(m.delta_writes.fold_interval_ms);
                Some((rebuild, m.gc_interval_secs, tier, fold))
            }
            None => None,
        };

        let shared = Arc::new(NodeShared {
            id: cfg.node_id.clone(),
            auth,
            max_io_bytes: cfg.max_request_bytes,
            membership_timeout: cfg
                .metadata
                .as_ref()
                .map(|m| Duration::from_millis(m.proposal_timeout_ms.saturating_mul(6)))
                .unwrap_or_default(),
            require_client_cert: cfg.http_tls.as_ref().is_some_and(|t| t.client_ca.is_some()),
            layout: cfg.metadata.as_ref().map(|m| (m.extent_bytes, m.replicas)),
            groups,
            data: Mutex::new(data),
            stop: AtomicBool::new(false),
            repair: TaskStats::default(),
            gc: TaskStats::default(),
            fold: TaskStats::default(),
            last_repair: Mutex::new(None),
            rebuild: Mutex::new(Vec::new()),
            tiering: match &intervals {
                Some((_, _, Some((policy, rate, _)), _)) => Some((*policy, *rate)),
                _ => None,
            },
            tier: TaskStats::default(),
            last_tier: Mutex::new(None),
            transfers: Default::default(),
            sessions_expired: AtomicU64::new(0),
            gpu_io: {
                let backends: Vec<DeviceBackend> = cfg
                    .data_node
                    .as_ref()
                    .map(|d| {
                        if d.devices.is_empty() {
                            vec![DeviceBackend::File]
                        } else {
                            d.devices.iter().map(|x| x.backend).collect()
                        }
                    })
                    .unwrap_or_default();
                crate::gpu::probe(std::path::Path::new("/"), &backends)
            },
            restarts: Restarts::new(cfg.data_dir.join("restarts.json"), restart_policy),
        });

        let mut loops = Vec::new();
        if let Some((rebuild, gc_secs, tier, fold)) = intervals {
            {
                // Both run with delta writes off too: they fold deltas written while they were
                // on. Folding and early reclaim have their own threads, so neither waits for
                // the other.
                let sh = shared.clone();
                loops.push(thread::spawn(move || fold_groups(&sh)));
                let sh = shared.clone();
                loops.push(thread::spawn(move || reclaim_early(&sh, fold)));
            }
            if let Some((_, _, secs)) = tier.filter(|t| t.2 > 0) {
                let sh = shared.clone();
                loops.push(thread::spawn(move || {
                    maintenance(
                        &sh,
                        Duration::from_secs(secs),
                        |sh, e| tier_group(sh, e).map(|_| ()),
                        |sh| &sh.tier,
                    )
                }));
            }
            if shared.tiering.is_some() {
                let sh = shared.clone();
                loops.push(thread::spawn(move || transfers::run(&sh)));
            }
            if let Some(cfg) = rebuild {
                let sh = shared.clone();
                loops.push(thread::spawn(move || rebuild_loop(&sh, cfg)));
            }
            {
                let sh = shared.clone();
                loops.push(thread::spawn(move || expire_leases(&sh)));
            }
            if gc_secs > 0 {
                let sh = shared.clone();
                loops.push(thread::spawn(move || {
                    maintenance(
                        &sh,
                        Duration::from_secs(gc_secs),
                        |_, e| e.gc_once().map(|_| ()),
                        |sh| &sh.gc,
                    )
                }));
            }
        }

        let http_listener = match listeners.http {
            Some(l) => l,
            None => TcpListener::bind(cfg.http_listen)?,
        };
        let handler: Handler = {
            let sh = shared.clone();
            Arc::new(move |req| handle(&sh, req))
        };
        let http = HttpServer::start_with(http_listener, cfg.max_request_bytes, handler, http_tls)?;
        Ok(Self {
            shared,
            http_addr: http.local_addr(),
            http: Some(http),
            data_addr,
            raft_addr,
            loops,
        })
    }

    pub fn id(&self) -> &str {
        &self.shared.id
    }
    pub fn http_addr(&self) -> SocketAddr {
        self.http_addr
    }
    pub fn data_node_addr(&self) -> Option<SocketAddr> {
        self.data_addr
    }
    pub fn metadata_addr(&self) -> Option<SocketAddr> {
        self.raft_addr
    }

    /// A storage error that stopped the metadata replica (e.g. a failed fsync), if any.
    pub fn fatal_error(&self) -> Option<String> {
        self.shared.groups.iter().find_map(|g| g.raft.fatal_error())
    }

    /// Why the process should exit so that its supervisor restarts it from disk, if it should:
    /// a data device or a metadata replica failed for good and has restarts left
    /// ([`crate::restart`]). `/healthz` answers 503 while this is set.
    pub fn restart_reason(&self) -> Option<String> {
        health::assess(&self.shared).restart_reason()
    }

    #[cfg(test)]
    pub(crate) fn raft(&self) -> Arc<RaftServer> {
        self.shared.groups[0].raft.clone()
    }

    /// Replaces the restart policy read from the environment, for failures not yet decided.
    pub fn set_restart_policy(&self, policy: RestartPolicy) {
        self.shared.restarts.set_policy(policy);
    }

    /// Seals the data node's devices before the process exits without a full shutdown
    /// (`crate::prealloc`): later appends are refused.
    pub fn seal_devices(&self) {
        if let Ok(d) = self.shared.data.lock() {
            if let Some(d) = d.as_ref() {
                d.seal_devices();
            }
        }
    }

    pub fn shutdown(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        if let Some(mut h) = self.http.take() {
            h.shutdown();
        }
        for l in self.loops.drain(..) {
            let _ = l.join();
        }
        if let Ok(mut d) = self.shared.data.lock() {
            if let Some(mut srv) = d.take() {
                srv.shutdown();
            }
        }
    }
}

impl Drop for NativeNode {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Runs `task` every `every` on each metadata group this replica leads.
fn maintenance(
    sh: &NodeShared,
    every: Duration,
    task: impl Fn(&NodeShared, &NativeEngine) -> Result<(), NativeError>,
    stats: impl Fn(&NodeShared) -> &TaskStats,
) {
    let mut next = Instant::now() + every;
    while !sh.stop.load(Ordering::SeqCst) {
        if Instant::now() < next {
            thread::sleep(Duration::from_millis(50).min(every));
            continue;
        }
        next = Instant::now() + every;
        for g in &sh.groups {
            if !g.raft.status().is_ok_and(|s| s.role == Role::Leader) {
                continue;
            }
            let st = stats(sh);
            st.runs.fetch_add(1, Ordering::Relaxed);
            match task(sh, &g.engine) {
                Ok(()) | Err(NativeError::Raft(RaftError::NotLeader { .. })) => {}
                Err(_) => {
                    st.errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
    }
}

/// The pool of delta folders, over every group; each folds only in the groups this replica
/// leads. Returns once `stop` is set and the folds in progress have ended.
fn fold_groups(sh: &NodeShared) {
    let engines: Vec<&NativeEngine> = sh.groups.iter().map(|g| &g.engine).collect();
    run_folders(&engines, &sh.stop, |ok| {
        sh.fold.runs.fetch_add(1, Ordering::Relaxed);
        if !ok {
            sh.fold.errors.fetch_add(1, Ordering::Relaxed);
        }
    });
}

/// Reclaims early in each led group whose delta writes are running out of room, `every` so
/// often; counted with the GC runs.
fn reclaim_early(sh: &NodeShared, every: Duration) {
    while !sh.stop.load(Ordering::SeqCst) {
        for g in &sh.groups {
            match g.engine.reclaim_if_pressed() {
                Ok(None) | Err(NativeError::Raft(RaftError::NotLeader { .. })) => {}
                Ok(Some(_)) => {
                    sh.gc.runs.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {
                    sh.gc.runs.fetch_add(1, Ordering::Relaxed);
                    sh.gc.errors.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        nap(every, &sh.stop);
    }
}

/// How long the rebuild controller idles when no group it leads has work waiting.
const REBUILD_IDLE: Duration = Duration::from_secs(1);

/// Runs a [`Rebuilder`] for each group this node leads, one step per group in turn, idling
/// only when none has work waiting. A group's controller starts afresh each time this node
/// becomes its leader.
fn rebuild_loop(sh: &NodeShared, cfg: RebuildConfig) {
    let mut ctl: Vec<Option<(u64, Rebuilder)>> = sh.groups.iter().map(|_| None).collect();
    while !sh.stop.load(Ordering::SeqCst) {
        let mut busy = false;
        for (i, g) in sh.groups.iter().enumerate() {
            let term = match g.raft.status() {
                Ok(s) if s.role == Role::Leader => s.term,
                _ => {
                    if ctl[i].take().is_some() {
                        if let Ok(mut st) = sh.rebuild.lock() {
                            if let Some(s) = st.get_mut(i) {
                                *s = None;
                            }
                        }
                    }
                    continue;
                }
            };
            if ctl[i].as_ref().is_none_or(|(t, _)| *t != term) {
                ctl[i] = Some((term, Rebuilder::new(cfg)));
            }
            let Some((_, r)) = ctl[i].as_mut() else {
                continue;
            };
            let passes = r.status().scrub.passes;
            sh.repair.runs.fetch_add(1, Ordering::Relaxed);
            match r.step(&g.engine, &sh.stop) {
                Ok(more) => busy |= more,
                Err(NativeError::Raft(RaftError::NotLeader { .. })) => {}
                Err(_) => {
                    sh.repair.errors.fetch_add(1, Ordering::Relaxed);
                }
            }
            if r.status().scrub.passes != passes {
                if let (Ok(mut last), Some(pass)) = (sh.last_repair.lock(), r.last_pass()) {
                    *last = Some(pass);
                }
            }
            if let Ok(mut st) = sh.rebuild.lock() {
                st.resize(sh.groups.len(), None);
                st[i] = Some(r.status().clone());
            }
        }
        if !busy {
            let until = Instant::now() + REBUILD_IDLE;
            while Instant::now() < until && !sh.stop.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// How often a leader looks for client sessions to expire.
const LEASE_TICK: Duration = Duration::from_secs(1);

/// Expires client sessions in each group this replica leads. A new leader first waits out the
/// longest session TTL, so every live session (last renewed against the old leader, whose clock
/// may differ) has been renewed against this one before anything is expired.
fn expire_leases(sh: &NodeShared) {
    let mut since: Vec<Option<(u64, Instant)>> = vec![None; sh.groups.len()];
    let mut next = Instant::now();
    while !sh.stop.load(Ordering::SeqCst) {
        if Instant::now() < next {
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        next = Instant::now() + LEASE_TICK;
        for (g, tenure) in sh.groups.iter().zip(&mut since) {
            let term = match g.raft.status() {
                Ok(s) if s.role == Role::Leader => s.term,
                _ => {
                    *tenure = None;
                    continue;
                }
            };
            let start = match *tenure {
                Some((t, at)) if t == term => at,
                _ => tenure.insert((term, Instant::now())).1,
            };
            let Ok(ttl) = g.engine.max_session_ttl_ms() else {
                continue;
            };
            if ttl == 0 || start.elapsed() < Duration::from_millis(ttl) {
                continue;
            }
            if let Ok(n) = g.engine.expire_sessions() {
                sh.sessions_expired.fetch_add(n as u64, Ordering::Relaxed);
            }
        }
    }
}

/// A device that cannot be opened because of an I/O error takes its place in the node as a
/// failed one, so that the node's other devices and roles still run. Any other error (a bad
/// configuration) stops the node from starting.
fn open_or_failed(
    path: &Path,
    opened: Result<Arc<dyn BlockStore>, NativeError>,
) -> Result<Arc<dyn BlockStore>, NativeError> {
    match opened {
        Err(NativeError::Io(e)) => Ok(Arc::new(FailedDevice::new(path, &e))),
        other => other,
    }
}

/// Replaces `${NAME}` with `lookup(NAME)`. `$` not followed by `{` is left alone.
fn expand_env(raw: &str, lookup: impl Fn(&str) -> Option<String>) -> Result<String, NativeError> {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after
            .find('}')
            .ok_or_else(|| NativeError::Invalid("unterminated ${ in config".into()))?;
        let name = &after[..end];
        let value = lookup(name).ok_or_else(|| {
            NativeError::Invalid(format!(
                "config references unset environment variable {name}"
            ))
        })?;
        out.push_str(&value);
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

/// `ATLAS_NATIVE_DATA_AUTH`: off when unset, empty, `0`, `false`, `no` or `off` (any case).
/// Everything else turns authentication on, so that no spelling of "yes" leaves it silently off.
fn data_auth_required(value: Option<&str>) -> bool {
    let v = value.unwrap_or_default().trim().to_ascii_lowercase();
    !matches!(v.as_str(), "" | "0" | "false" | "no" | "off")
}

fn data_client_auth() -> DataAuth {
    DataAuth {
        required: data_auth_required(
            std::env::var_os("ATLAS_NATIVE_DATA_AUTH")
                .map(|v| v.to_string_lossy().into_owned())
                .as_deref(),
        ),
        token: std::env::var("ATLAS_NATIVE_DATA_TOKEN")
            .ok()
            .filter(|t| !t.is_empty()),
    }
}

fn error_response(e: NativeError) -> Response {
    let meta = match &e {
        NativeError::Metadata(m) | NativeError::Raft(RaftError::Rejected(m)) => Some(m),
        _ => None,
    };
    // `code` is stable for clients (the FUSE client maps it to an errno); `error` is for humans.
    let (status, code, leader) = match (&e, meta) {
        (NativeError::NotFound(_), _) | (_, Some(MetaError::NotFound(_))) => {
            (404, "not_found", None)
        }
        (_, Some(MetaError::NoAttr(_))) => (404, "no_attr", None),
        (_, Some(MetaError::NoSession)) => (410, "no_session", None),
        (_, Some(MetaError::Precondition(_))) => (412, "precondition", None),
        // Retryable: the client asks again once the pending delta writes are folded.
        (_, Some(MetaError::Busy(_))) => (503, "unavailable", None),
        // Nodes that hold the data did not answer: they may on the next request.
        (NativeError::Unknown(_) | NativeError::Unreachable(_), _) => (503, "unavailable", None),
        (_, Some(m)) => (
            409,
            match m {
                MetaError::Exists(_) => "exists",
                MetaError::NotEmpty(_) => "not_empty",
                MetaError::NotDir(_) => "not_dir",
                MetaError::IsDir(_) => "is_dir",
                MetaError::TooBig(_) => "too_big",
                MetaError::Unsupported(_) => "unsupported",
                MetaError::Locked(_) => "locked",
                MetaError::Quota(_) => "quota",
                MetaError::ReadOnly(_) => "read_only",
                _ => "invalid",
            },
            None,
        ),
        (NativeError::Invalid(_) | NativeError::Raft(RaftError::Config(_)), _) => {
            (400, "invalid", None)
        }
        (NativeError::ReadOnly(_), _) => (409, "read_only", None),
        // Retried like `unavailable`, since space may be freed; a client that gives up
        // reports it as no space.
        (NativeError::NoSpace { .. } | NativeError::Full(_), _) => (503, "no_space", None),
        // This replica's own disk: other nodes may still answer.
        (NativeError::Raft(r), _) if r.is_out_of_space() => (503, "no_space", None),
        // This replica's storage failed or it is stopping: retryable, the client moves on to
        // another node (it already treats a 503 as "outcome unknown", so a write is not
        // applied twice).
        (NativeError::Raft(r), _) if r.is_replica_unavailable() => (503, "unavailable", None),
        (NativeError::Raft(RaftError::NotLeader { leader }), _) => {
            (421, "not_leader", leader.clone())
        }
        (NativeError::Raft(RaftError::MembershipBusy), _) => (409, "busy", None),
        // Too few nodes to place the data on, found before anything is proposed: unlike the
        // `unavailable` below, the client knows this attempt changed nothing.
        (NativeError::InsufficientReplicas { .. }, _) => (503, "no_replicas", None),
        (
            NativeError::Fenced { .. }
            | NativeError::Raft(
                RaftError::LeadershipLost { .. }
                | RaftError::TermChanged { .. }
                | RaftError::Timeout { .. },
            ),
            _,
        ) => (503, "unavailable", None),
        _ => (500, "internal", None),
    };
    // The cluster as a whole has no room (placement found none): a client may stop waiting for
    // space after a short grace. A replica that only lacks room on its own disk says no such thing,
    // since another node may still answer.
    let cluster_full = matches!(&e, NativeError::NoSpace { .. } | NativeError::Full(_));
    Response::json(
        status,
        &json!({ "error": e.to_string(), "code": code, "leader": leader, "cluster_full": cluster_full }),
    )
}

/// [`error_response`] for a request of `method`. A read needs no room, so one refused by a
/// replica that ran out of it is only `unavailable`: a client that gives up on a read must not
/// report that the disk is full.
fn refusal(method: &str, e: NativeError) -> Response {
    match e {
        NativeError::Raft(r) if method == "GET" && r.is_out_of_space() => {
            error_response(NativeError::Unknown(r.to_string()))
        }
        e => error_response(e),
    }
}

fn query_u64(req: &Request, key: &str) -> Result<u64, Response> {
    req.query
        .get(key)
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| Response::text(400, format!("query parameter {key} (integer) is required")))
}

fn read_range(sh: &NodeShared, req: &Request) -> Result<(u64, usize), Response> {
    let offset = query_u64(req, "offset")?;
    let len = query_u64(req, "len")?;
    if len > sh.max_io_bytes as u64 {
        return Err(Response::text(
            413,
            format!("len exceeds {} bytes", sh.max_io_bytes),
        ));
    }
    Ok((offset, len as usize))
}

/// Runs the engine's read barrier before a block data read, on any replica, unless the request
/// opts out with `?stale=1`: waits until this replica has applied everything committed before
/// the request (503 if no leader answers).
fn catch_up(req: &Request, e: &NativeEngine) -> Result<(), NativeError> {
    if req.query.contains_key("stale") {
        return Ok(());
    }
    e.read_barrier()
}

/// `{"voters": {"<id>": "<raft host:port>", ...}}`: the complete new voter set. Each group's
/// leader applies it to its group: this node changes the groups it leads, skips those already
/// there, and answers 421 while another node's groups still need it, so a client repeating the
/// request across the metadata nodes (as it does for any 421) completes the change.
fn change_members(sh: &NodeShared, req: &Request) -> Response {
    let body = match body_json(req) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let Some(voters) = body["voters"].as_object().and_then(|o| {
        o.iter()
            .map(|(k, v)| v.as_str().map(|a| (k.clone(), a.to_string())))
            .collect::<Option<BTreeMap<String, String>>>()
    }) else {
        return Response::text(
            400,
            "body must be {\"voters\": {\"<id>\": \"<host:port>\"}}",
        );
    };
    if let Some((id, a)) = voters
        .iter()
        .find(|(id, a)| **id != sh.id && !valid_host_port(a))
    {
        return Response::text(400, format!("voter {id}: address {a:?} is not host:port"));
    }
    let target = crate::membership::Membership::stable(voters.keys().cloned());
    let mut first = None;
    let mut elsewhere = None;
    for g in &sh.groups {
        match g
            .raft
            .change_membership(voters.clone(), sh.membership_timeout)
        {
            Ok(m) => {
                first.get_or_insert(m);
            }
            Err(RaftError::NotLeader { leader }) => match g.raft.membership() {
                Ok((m, _)) if m == target => {
                    first.get_or_insert(m);
                }
                _ => {
                    elsewhere.get_or_insert(leader);
                }
            },
            Err(e) => return error_response(e.into()),
        }
    }
    if let Some(leader) = elsewhere {
        return error_response(RaftError::NotLeader { leader }.into());
    }
    Response::json(200, &json!({ "membership": first }))
}

/// The optional client-chosen `"id"` of a create (repeating a create with the same id is a
/// no-op), else a fresh UUID.
fn client_id(body: &serde_json::Value) -> Result<String, Response> {
    match &body["id"] {
        serde_json::Value::Null => Ok(uuid::Uuid::new_v4().to_string()),
        serde_json::Value::String(id)
            if (1..=64).contains(&id.len())
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') =>
        {
            Ok(id.clone())
        }
        _ => Err(Response::text(
            400,
            "\"id\" must be 1-64 characters of [A-Za-z0-9-]",
        )),
    }
}

fn body_json(req: &Request) -> Result<serde_json::Value, Response> {
    serde_json::from_slice(&req.body)
        .map_err(|e| Response::text(400, format!("invalid JSON body: {e}")))
}

fn handle(sh: &NodeShared, req: Request) -> Response {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/healthz") => return health::liveness(sh),
        ("GET", "/readyz") => return readiness(sh),
        ("GET", "/metrics") => return metrics(sh),
        _ => {}
    }
    if sh.require_client_cert && !req.client_verified {
        return Response::text(
            401,
            "a client certificate signed by http_tls.client_ca is required",
        );
    }
    match sh.auth.admit(&req) {
        Ok(permit) => permit.apply(api(sh, req)),
        Err(refused) => refused,
    }
}

/// The `/v1` router, for requests [`authz`] admitted. Every route here must be listed in
/// `authz::ROUTES` (a test checks).
fn api(sh: &NodeShared, req: Request) -> Response {
    let segs = authz::segments(&req.path);
    if let ("GET", ["v1", "status"]) = (req.method.as_str(), segs.as_slice()) {
        return status(sh);
    }
    let Some(g0) = sh.groups.first() else {
        return Response::text(404, "the metadata role is not enabled on this node");
    };
    if let ["v1", "members"] = segs.as_slice() {
        return match req.method.as_str() {
            "GET" => {
                let groups: Result<Vec<_>, _> = sh
                    .groups
                    .iter()
                    .map(|g| {
                        g.raft
                            .membership()
                            .map(|(m, _)| json!({ "group": g.raft.group(), "membership": m }))
                    })
                    .collect();
                match (g0.raft.membership(), groups) {
                    (Ok((m, addrs)), Ok(groups)) => Response::json(
                        200,
                        &json!({ "membership": m, "addrs": addrs, "groups": groups }),
                    ),
                    (Err(e), _) | (_, Err(e)) => error_response(e.into()),
                }
            }
            "POST" => change_members(sh, &req),
            _ => Response::text(405, "GET or POST"),
        };
    }
    if let ["v1", "fs" | "fs-snapshots", ..] = segs.as_slice() {
        return fs_api::route(sh, &req, &segs).unwrap_or_else(|e| refusal(&req.method, e));
    }
    volume_route(sh, &req, &segs)
}

/// The engine of the group holding volume `id`, else of the group a new one goes to.
fn volume_engine<'a>(sh: &'a NodeShared, id: &str) -> Result<&'a NativeEngine, NativeError> {
    Ok(&sh.route(ObjectKind::Volume, id)?.1.engine)
}

fn snapshot_engine<'a>(sh: &'a NodeShared, id: &str) -> Result<&'a NativeEngine, NativeError> {
    Ok(&sh.route(ObjectKind::Snapshot, id)?.1.engine)
}

fn volume_route(sh: &NodeShared, req: &Request, segs: &[&str]) -> Response {
    let result = match (req.method.as_str(), segs) {
        // Compression and sharing savings from this node's applied catalog (any replica answers).
        ("GET", ["v1", "reduction"]) => sh
            .groups
            .iter()
            .map(|g| g.engine.data_reduction())
            .collect::<Result<Vec<_>, _>>()
            .map(|groups| {
                let mut total = crate::engine::ReductionStats::default();
                for g in &groups {
                    total.extents += g.extents;
                    total.compressed_extents += g.compressed_extents;
                    total.shared_extents += g.shared_extents;
                    total.logical_bytes += g.logical_bytes;
                    total.referenced_bytes += g.referenced_bytes;
                    total.stored_bytes += g.stored_bytes;
                    total.cross_group_dedup |= g.cross_group_dedup;
                }
                Response::json(200, &json!({ "total": total, "groups": groups }))
            }),
        ("GET", ["v1", "volumes"]) => sh
            .groups
            .iter()
            .map(|g| g.engine.volumes())
            .collect::<Result<Vec<_>, _>>()
            .map(|v| {
                let mut all: Vec<_> = v.into_iter().flatten().collect();
                all.sort_by(|a, b| a.id.cmp(&b.id));
                Response::json(200, &json!({ "volumes": all }))
            }),
        ("POST", ["v1", "volumes"]) => {
            let body = match body_json(req) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let (Some(name), Some(size)) = (body["name"].as_str(), body["size_bytes"].as_u64())
            else {
                return Response::text(
                    400,
                    "body must be {\"name\": string, \"size_bytes\": integer}",
                );
            };
            let id = match client_id(&body) {
                Ok(id) => id,
                Err(r) => return r,
            };
            volume_engine(sh, &id)
                .and_then(|e| e.create_volume_as(id, name, size))
                .map(|id| Response::json(201, &json!({ "id": id })))
        }
        ("DELETE", ["v1", "volumes", id]) => volume_engine(sh, id)
            .and_then(|e| e.delete_volume(id))
            .map(|()| Response::text(204, "")),
        ("POST", ["v1", "volumes", id, "resize"]) => {
            let body = match body_json(req) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let Some(size) = body["size_bytes"].as_u64() else {
                return Response::text(400, "body must be {\"size_bytes\": integer}");
            };
            volume_engine(sh, id)
                .and_then(|e| e.resize_volume(id, size))
                .map(|()| Response::json(200, &json!({ "id": id, "size_bytes": size })))
        }
        ("PUT", ["v1", "volumes", id, "data"]) => {
            let offset = match query_u64(req, "offset") {
                Ok(o) => o,
                Err(r) => return r,
            };
            volume_engine(sh, id)
                .and_then(|e| e.write(id, offset, &req.body))
                .map(|()| Response::text(204, ""))
        }
        ("GET", ["v1", "volumes", id, "data"]) => {
            let (offset, len) = match read_range(sh, req) {
                Ok(r) => r,
                Err(r) => return r,
            };
            volume_engine(sh, id)
                .and_then(|e| {
                    catch_up(req, e)?;
                    e.read(id, offset, len)
                })
                .map(|b| Response::bytes(200, b))
        }
        ("POST", ["v1", "volumes", id, "snapshots"]) => {
            let body = match body_json(req) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let Some(name) = body["name"].as_str() else {
                return Response::text(400, "body must be {\"name\": string}");
            };
            let sid = match client_id(&body) {
                Ok(id) => id,
                Err(r) => return r,
            };
            // A snapshot shares its volume's extents, so it lives in the volume's group.
            sh.route(ObjectKind::Volume, id)
                .and_then(|(g, group)| {
                    sh.claim(ObjectKind::Snapshot, &sid, g)?;
                    group.engine.create_snapshot_as(sid, id, name)
                })
                .map(|sid| Response::json(201, &json!({ "id": sid })))
        }
        ("DELETE", ["v1", "snapshots", id]) => snapshot_engine(sh, id)
            .and_then(|e| e.delete_snapshot(id))
            .map(|()| Response::text(204, "")),
        ("POST", ["v1", "snapshots", id, "lock"]) => {
            let body = match body_json(req) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let Some(secs) = body["retain_secs"].as_u64().filter(|s| *s > 0) else {
                return Response::text(400, "body must be {\"retain_secs\": positive integer}");
            };
            snapshot_engine(sh, id)
                .and_then(|e| e.lock_snapshot(id, secs))
                .map(|until| Response::json(200, &json!({ "retain_until_unix": until })))
        }
        ("POST", ["v1", "snapshots", id, "unlock"]) => snapshot_engine(sh, id)
            .and_then(|e| e.unlock_snapshot(id))
            .map(|()| Response::json(200, &json!({ "unlocked": true }))),
        ("POST", ["v1", "snapshots", id, "clone"]) => {
            let body = match body_json(req) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let size = &body["size_bytes"];
            let (Some(name), true) = (body["name"].as_str(), size.is_null() || size.is_u64())
            else {
                return Response::text(
                    400,
                    "body must be {\"name\": string, \"size_bytes\"?: integer}",
                );
            };
            let vid = match client_id(&body) {
                Ok(id) => id,
                Err(r) => return r,
            };
            // A clone shares the snapshot's extents, so it lives in the snapshot's group.
            sh.route(ObjectKind::Snapshot, id)
                .and_then(|(g, group)| {
                    sh.claim(ObjectKind::Volume, &vid, g)?;
                    group.engine.clone_snapshot_as(vid, id, name, size.as_u64())
                })
                .map(|vid| Response::json(201, &json!({ "id": vid })))
        }
        ("GET", ["v1", "snapshots", id, "data"]) => {
            let (offset, len) = match read_range(sh, req) {
                Ok(r) => r,
                Err(r) => return r,
            };
            snapshot_engine(sh, id)
                .and_then(|e| {
                    catch_up(req, e)?;
                    e.read_snapshot(id, offset, len)
                })
                .map(|b| Response::bytes(200, b))
        }
        ("POST", ["v1", "repair"]) => repair_all(sh).map(|st| Response::json(200, &json!(st))),
        ("POST", ["v1", "gc"]) => gc_all(sh).map(|st| Response::json(200, &json!(st))),
        ("POST", ["v1", "tier"]) => tier_all(sh).map(|st| Response::json(200, &json!(st))),
        ("POST", ["v1", "data-nodes", node, "devices", index, "rejoin"]) => {
            rejoin_device(sh, node, index)
        }
        ("POST", ["v1", "snapshots", id, "export"]) => {
            let body = match body_json(req) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let Some(name) = body["name"].as_str() else {
                return Response::text(400, "body must be {\"name\": string}");
            };
            transfers_enabled(sh)
                .and_then(|()| check_export_name(name))
                .and_then(|()| sh.route(ObjectKind::Snapshot, id))
                .and_then(|(g, group)| {
                    lead(group)?;
                    if !group.engine.holds(ObjectKind::Snapshot, id)? {
                        return Err(NativeError::NotFound(format!("snapshot {id}")));
                    }
                    Ok(sh.transfers.export(g, id, name))
                })
                .map(|t| Response::json(202, &json!({ "transfer": t })))
        }
        ("POST", ["v1", "volumes", "import"]) => {
            let body = match body_json(req) {
                Ok(b) => b,
                Err(r) => return r,
            };
            let (Some(export), Some(name)) = (body["export"].as_str(), body["name"].as_str())
            else {
                return Response::text(
                    400,
                    "body must be {\"export\": string, \"name\": string, \"id\"?: string}",
                );
            };
            let vid = match client_id(&body) {
                Ok(id) => id,
                Err(r) => return r,
            };
            transfers_enabled(sh)
                .and_then(|()| sh.route(ObjectKind::Volume, &vid))
                .and_then(|(g, group)| {
                    lead(group)?;
                    let m = group.engine.read_export(export)?;
                    group
                        .engine
                        .create_volume_as(vid.clone(), name, m.size_bytes)?;
                    Ok(sh.transfers.import(g, export, &vid))
                })
                .map(|t| Response::json(202, &json!({ "transfer": t, "id": vid })))
        }
        ("GET", ["v1", "exports"]) => transfers_enabled(sh)
            .and_then(|()| sh.groups[0].engine.list_exports())
            .map(|e| Response::json(200, &json!({ "exports": e }))),
        ("GET", ["v1", "exports", name]) => transfers_enabled(sh)
            .and_then(|()| sh.groups[0].engine.read_export(name))
            .map(|m| Response::json(200, &json!(m))),
        ("DELETE", ["v1", "exports", name]) => transfers_enabled(sh)
            .and_then(|()| sh.groups[0].engine.delete_export(name))
            .map(|n| Response::json(200, &json!({ "blobs_deleted": n }))),
        ("GET", ["v1", "transfers"]) => Ok(Response::json(
            200,
            &json!({ "transfers": sh.transfers.list() }),
        )),
        ("GET", ["v1", "transfers", id]) => match sh.transfers.get(id) {
            Some(t) => Ok(Response::json(200, &json!(t))),
            None => Err(NativeError::NotFound(format!("transfer {id}"))),
        },
        _ => return Response::text(404, "no such route"),
    };
    result.unwrap_or_else(|e| refusal(&req.method, e))
}

fn transfers_enabled(sh: &NodeShared) -> Result<(), NativeError> {
    if sh.tiering.is_none() {
        return Err(NativeError::Invalid(
            "exports need metadata.tiering (an object store)".into(),
        ));
    }
    Ok(())
}

/// `NotLeader` (naming the leader) unless this node leads `group`.
fn lead(group: &MetaGroup) -> Result<(), NativeError> {
    let s = group.raft.status()?;
    if s.role == Role::Leader {
        Ok(())
    } else {
        Err(RaftError::NotLeader { leader: s.leader }.into())
    }
}

/// The groups this node leads, or `NotLeader` (pointing at group 0's leader) if none.
fn led_groups(sh: &NodeShared) -> Result<Vec<&MetaGroup>, NativeError> {
    let led: Vec<&MetaGroup> = sh
        .groups
        .iter()
        .filter(|g| g.raft.status().is_ok_and(|s| s.role == Role::Leader))
        .collect();
    if led.is_empty() {
        let leader = sh
            .groups
            .first()
            .and_then(|g| g.raft.status().ok())
            .and_then(|s| s.leader);
        return Err(RaftError::NotLeader { leader }.into());
    }
    Ok(led)
}

/// One repair pass over each group this node leads.
fn repair_all(sh: &NodeShared) -> Result<RepairStats, NativeError> {
    let mut st = RepairStats::default();
    for g in led_groups(sh)? {
        st.add(&g.engine.repair_once()?);
    }
    if let Ok(mut last) = sh.last_repair.lock() {
        *last = Some(st);
    }
    Ok(st)
}

/// Accepts back a device that lost space ([`NativeEngine::rejoin_device`]), in each group this
/// node leads. It is lengthened past what any group's copy here refers to. Groups led elsewhere
/// are listed, to be asked of their leaders.
fn rejoin_device(sh: &NodeShared, node: &str, index: &str) -> Result<Response, NativeError> {
    let index: usize = index
        .parse()
        .map_err(|_| NativeError::Invalid(format!("{index:?} is not a device index")))?;
    let led = led_groups(sh)?;
    let mut at_least = 0;
    for g in &sh.groups {
        at_least = at_least.max(g.engine.device_end(node, index)?);
    }
    let mut done = Vec::new();
    for g in &led {
        let r = g.engine.rejoin_device(node, index, at_least)?;
        let mut v = json!(r);
        v["group"] = json!(g.raft.group());
        done.push(v);
    }
    let elsewhere: Vec<serde_json::Value> = sh
        .groups
        .iter()
        .filter(|g| !led.iter().any(|l| l.raft.group() == g.raft.group()))
        .map(|g| {
            let leader = g.raft.status().ok().and_then(|s| s.leader);
            json!({ "group": g.raft.group(), "leader": leader })
        })
        .collect();
    Ok(Response::json(
        200,
        &json!({ "groups": done, "led_elsewhere": elsewhere }),
    ))
}

/// One paced tiering pass over `e`, recorded as the last pass.
fn tier_group(sh: &NodeShared, e: &NativeEngine) -> Result<TierStats, NativeError> {
    let (policy, rate) = sh
        .tiering
        .ok_or_else(|| NativeError::Invalid("metadata.tiering is not configured".into()))?;
    let mut pacer = Pacer::new(rate);
    let st = e.tier_once(
        &policy,
        |n| pacer.pace(n, &sh.stop),
        || sh.stop.load(Ordering::SeqCst),
    )?;
    if let Ok(mut last) = sh.last_tier.lock() {
        *last = Some(st);
    }
    Ok(st)
}

/// One tiering pass over each group this node leads.
fn tier_all(sh: &NodeShared) -> Result<TierStats, NativeError> {
    let mut st = TierStats::default();
    for g in led_groups(sh)? {
        let r = tier_group(sh, &g.engine)?;
        st.candidates += r.candidates;
        st.tiered += r.tiered;
        st.bytes += r.bytes;
        st.deferred += r.deferred;
        st.orphans_deleted += r.orphans_deleted;
    }
    if let Ok(mut last) = sh.last_tier.lock() {
        *last = Some(st);
    }
    Ok(st)
}

/// One GC pass over each group this node leads.
fn gc_all(sh: &NodeShared) -> Result<GcStats, NativeError> {
    let mut st = GcStats::default();
    for g in led_groups(sh)? {
        let r = g.engine.gc_once()?;
        st.candidates += r.candidates;
        st.reclaimed += r.reclaimed;
        st.freed_bytes += r.freed_bytes;
    }
    Ok(st)
}

fn readiness(sh: &NodeShared) -> Response {
    for g in &sh.groups {
        let n = g.raft.group();
        if let Some(err) = g.raft.fatal_error() {
            let reason = health::replica_reason(g);
            let restart = if health::assess(sh).restart_reason().is_some() {
                "a restart is wanted (/healthz fails)"
            } else {
                "no restart is wanted: /healthz stays ok and it stays stopped until the process is restarted"
            };
            return Response::text(
                503,
                format!("metadata replica (group {n}) stopped [{reason}]: {err}; {restart}"),
            );
        }
        match g.raft.status() {
            // A non-voter hears from no leader until it is added; it is ready to be added.
            Ok(s) if s.leader.is_some() || !s.voter => {}
            _ => return Response::text(503, format!("no metadata leader known for group {n}")),
        }
    }
    if sh.data.lock().map(|d| d.is_none()).unwrap_or(true) && sh.groups.is_empty() {
        return Response::text(503, "no role running");
    }
    let health = health::assess(sh);
    if let Some(reason) = health.restart_reason() {
        return Response::text(503, format!("restart required: {reason}"));
    }
    if health.no_writable_device {
        return Response::text(503, "no data device accepts writes");
    }
    Response::text(200, "ready")
}

fn status(sh: &NodeShared) -> Response {
    let groups: Vec<serde_json::Value> = sh
        .groups
        .iter()
        .filter_map(|g| {
            g.raft.status().ok().map(|s| {
                json!({
                    "group": g.raft.group(),
                    "role": format!("{:?}", s.role).to_lowercase(),
                    "term": s.term,
                    "leader": s.leader,
                    "commit_index": s.commit_index,
                    "applied_index": s.applied_index,
                    "voter": s.voter,
                })
            })
        })
        .collect();
    let nodes = sh.groups.first().map(|g| g.engine.node_status());
    let last_repair = sh.last_repair.lock().ok().and_then(|l| *l);
    let rebuild: Vec<serde_json::Value> = sh
        .rebuild
        .lock()
        .map(|st| {
            st.iter()
                .enumerate()
                .filter(|(i, _)| {
                    sh.groups[*i]
                        .raft
                        .status()
                        .is_ok_and(|s| s.role == Role::Leader)
                })
                .filter_map(|(i, s)| {
                    let mut v = serde_json::to_value(s.as_ref()?).ok()?;
                    v["group"] = json!(sh.groups[i].raft.group());
                    Some(v)
                })
                .collect()
        })
        .unwrap_or_default();
    let data_node = sh.data.lock().ok().and_then(|d| {
        d.as_ref().map(|d| {
            let failed: Vec<serde_json::Value> = d
                .failed_devices()
                .into_iter()
                .map(|(device, error)| json!({ "device": device, "error": error }))
                .collect();
            json!({ "fence": d.fence(), "failed_devices": failed })
        })
    });
    Response::json(
        200,
        &json!({
            "node_id": sh.id,
            // Group 0, as before groups existed; `metadata_groups` lists every group.
            "metadata": groups.first(),
            "metadata_groups": (!groups.is_empty()).then_some(&groups),
            "layout": sh.layout.map(|(e, r)| json!({ "extent_bytes": e, "replicas": r })),
            "data_nodes": nodes,
            "last_repair": last_repair,
            "last_tier": sh.last_tier.lock().ok().and_then(|l| *l),
            // The rebuild controller of each group this node leads.
            "rebuild": (!rebuild.is_empty()).then_some(&rebuild),
            "data_node": data_node,
            // Components that stay failed until a restart, and the restarts asked for.
            "failures": health::assess(sh).failures,
            "restarts_counted": sh.restarts.counted(),
            // Read-only probe from files at startup; no GPU I/O path exists. Unverified on GPUs.
            "gpu_io": sh.gpu_io,
        }),
    )
}

fn metrics(sh: &NodeShared) -> Response {
    let mut parts = Vec::new();
    for g in &sh.groups {
        if let Ok(m) = g.raft.render_metrics() {
            parts.push(m);
        }
    }
    for g in &sh.groups {
        if let Ok(m) = g.engine.render_metrics() {
            // Several groups' engines are told apart by a group label.
            parts.push(if sh.groups.len() > 1 {
                metrics::with_label(&m, "group", &g.raft.group().to_string())
            } else {
                m
            });
        }
    }
    if !sh.groups.is_empty() {
        let node = [("node", sh.id.as_str())];
        let mut p = PromText::new();
        let tasks = [
            ("repair", &sh.repair),
            ("gc", &sh.gc),
            ("tier", &sh.tier),
            ("fold", &sh.fold),
        ];
        for (task, st) in tasks {
            for (suffix, help, v) in [
                (
                    "runs",
                    "Background maintenance runs on the leader.",
                    &st.runs,
                ),
                (
                    "errors",
                    "Background maintenance runs that failed.",
                    &st.errors,
                ),
            ] {
                let name = format!("atlas_native_{task}_{suffix}_total");
                p.family(&name, "counter", help)
                    .sample(&name, &node, v.load(Ordering::Relaxed));
            }
        }
        let name = "atlas_native_cache_leases";
        let fam = p.family(
            name,
            "gauge",
            "Cache leases this node holds out as a group leader.",
        );
        for g in &sh.groups {
            let group = g.raft.group().to_string();
            fam.sample(
                name,
                &[("node", sh.id.as_str()), ("group", group.as_str())],
                g.leases.held(),
            );
        }
        let name = "atlas_native_client_sessions_expired_total";
        p.family(
            name,
            "counter",
            "Client sessions expired for not renewing their lease.",
        )
        .sample(name, &node, sh.sessions_expired.load(Ordering::Relaxed));
        let rebuild: Vec<(String, RebuildStatus)> = sh
            .rebuild
            .lock()
            .map(|st| {
                st.iter()
                    .enumerate()
                    .filter_map(|(i, s)| Some((sh.groups[i].raft.group().to_string(), s.clone()?)))
                    .collect()
            })
            .unwrap_or_default();
        type Pick = fn(&RebuildStatus) -> u64;
        let families: [(&str, &str, &str, Pick); 9] = [
            (
                "atlas_native_lost_nodes",
                "gauge",
                "Data nodes the rebuild controller treats as lost.",
                |s| s.lost_nodes.len() as u64,
            ),
            (
                "atlas_native_failed_data_devices",
                "gauge",
                "Data devices whose parts the rebuild controller is moving elsewhere.",
                |s| s.failed_devices.len() as u64,
            ),
            (
                "atlas_native_degraded_extents",
                "gauge",
                "Extents with replicas or shards on lost nodes or failed devices, or lacking copies.",
                |s| s.degraded_extents,
            ),
            (
                "atlas_native_at_risk_extents",
                "gauge",
                "Degraded extents one more lost part would make unreadable.",
                |s| s.at_risk_extents,
            ),
            (
                "atlas_native_unrebuildable_extents",
                "gauge",
                "Degraded extents with too few parts left to rebuild.",
                |s| s.unrecoverable_extents,
            ),
            (
                "atlas_native_rebuild_bytes_total",
                "counter",
                "Bytes read and written by rebuilds since this node became leader.",
                |s| s.rebuilt.bytes_read + s.rebuilt.bytes_written,
            ),
            (
                "atlas_native_moved_bytes_total",
                "counter",
                "Bytes written to drain or balance data nodes since this node became leader.",
                |s| s.moved_bytes,
            ),
            (
                "atlas_native_scrub_passes_total",
                "counter",
                "Completed scrub passes since this node became leader.",
                |s| s.scrub.passes,
            ),
            (
                "atlas_native_scrub_bytes_total",
                "counter",
                "Bytes read and written by scrubbing since this node became leader.",
                |s| s.scrub.total.bytes_read + s.scrub.total.bytes_written,
            ),
        ];
        if !rebuild.is_empty() {
            for (name, kind, help, pick) in families {
                let fam = p.family(name, kind, help);
                for (group, s) in &rebuild {
                    fam.sample(
                        name,
                        &[("node", sh.id.as_str()), ("group", group.as_str())],
                        pick(s),
                    );
                }
            }
        }
        // Only nodes a plan has reported: a missing sample is not an empty node.
        let draining = rebuild
            .iter()
            .flat_map(|(group, s)| s.draining.iter().map(move |d| (group.as_str(), d)));
        let mut draining = draining.peekable();
        if draining.peek().is_some() {
            let name = "atlas_native_draining_extents";
            let fam = p.family(
                name,
                "gauge",
                "Extents with a part still on a draining data node.",
            );
            for (group, d) in draining {
                fam.sample(
                    name,
                    &[
                        ("node", sh.id.as_str()),
                        ("group", group),
                        ("data_node", d.node_id.as_str()),
                    ],
                    d.extents,
                );
            }
        }
        parts.push(p.finish());
    }
    parts.extend(sh.auth.render_metrics(&sh.id));
    if let Ok(d) = sh.data.lock() {
        if let Some(m) = d.as_ref().and_then(|d| d.render_metrics().ok()) {
            parts.push(m);
        }
    }
    parts.push(health::metrics(sh));
    Response {
        status: 200,
        content_type: "text/plain; version=0.0.4",
        body: metrics::merge(&parts).into_bytes(),
    }
}

#[cfg(test)]
mod tests {
    use super::expand_env;

    #[test]
    fn data_auth_is_never_switched_off_by_spelling() {
        for on in ["1", "true", "TRUE", "yes", "on", " 1 ", "enabled"] {
            assert!(super::data_auth_required(Some(on)), "{on:?}");
        }
        for off in [
            None,
            Some(""),
            Some("0"),
            Some("false"),
            Some("FALSE"),
            Some("no"),
        ] {
            assert!(!super::data_auth_required(off), "{off:?}");
        }
    }

    #[test]
    fn expands_environment_references() {
        let env = |k: &str| (k == "POD_NAME").then(|| "atlas-native-1".to_string());
        assert_eq!(
            expand_env(r#"{"id":"${POD_NAME}","cost":"$5"}"#, env).unwrap(),
            r#"{"id":"atlas-native-1","cost":"$5"}"#
        );
        assert!(expand_env("${MISSING}", env).is_err());
        assert!(expand_env("${POD_NAME", env).is_err());
    }

    #[test]
    fn an_erasure_scheme_needs_a_data_node_per_shard() {
        let cfg = |erasure: &str| {
            let nodes: Vec<_> = (1..=5)
                .map(|i| serde_json::json!({ "id": format!("d{i}"), "addr": format!("d{i}:7000") }))
                .collect();
            serde_json::from_value::<super::NodeConfig>(serde_json::json!({
                "node_id": "m1",
                "data_dir": "/tmp/x",
                "http_listen": "127.0.0.1:0",
                "metadata": {
                    "listen": "127.0.0.1:0",
                    "peers": {},
                    "data_nodes": nodes,
                    "erasure": erasure,
                },
            }))
        };
        cfg("4+1").unwrap().validate().unwrap();
        let e = cfg("4+2").unwrap().validate().unwrap_err().to_string();
        assert!(e.contains("needs 6 data_nodes, 5 configured"), "{e}");
        assert!(cfg("4-2").is_err());
    }

    #[test]
    fn the_parallel_log_sync_is_configured_per_node_and_off_unless_asked_for() {
        let cfg = |value: Option<bool>| {
            let mut metadata = serde_json::json!({
                "listen": "127.0.0.1:0",
                "peers": {},
                "data_nodes": [{ "id": "d1", "addr": "d1:7000" }],
                "replicas": 1,
            });
            if let Some(v) = value {
                metadata["parallel_log_sync"] = v.into();
            }
            let node: super::NodeConfig = serde_json::from_value(serde_json::json!({
                "node_id": "m1",
                "data_dir": "/tmp/x",
                "http_listen": "127.0.0.1:0",
                "metadata": metadata,
            }))
            .unwrap();
            node.metadata.unwrap().parallel_log_sync
        };
        // Unset takes the Raft default, which is off.
        assert_eq!(cfg(None), None);
        let raft = crate::raft::RaftConfig::new("m1", vec![], "/tmp/x");
        assert_eq!(
            raft.parallel_log_sync,
            cfg!(feature = "parallel-log-sync-test")
        );
        assert_eq!(cfg(Some(true)), Some(true));
        assert_eq!(cfg(Some(false)), Some(false));
    }

    #[test]
    fn delta_writes_are_configured_per_node_and_off_unless_asked_for() {
        let cfg = |delta: Option<serde_json::Value>| {
            let mut metadata = serde_json::json!({
                "listen": "127.0.0.1:0",
                "peers": {},
                "data_nodes": [{ "id": "d1", "addr": "d1:7000" }],
                "replicas": 1,
            });
            if let Some(d) = delta {
                metadata["delta_writes"] = d;
            }
            serde_json::from_value::<super::NodeConfig>(serde_json::json!({
                "node_id": "m1",
                "data_dir": "/tmp/x",
                "http_listen": "127.0.0.1:0",
                "metadata": metadata,
            }))
        };
        let delta = |c: super::NodeConfig| c.metadata.unwrap().delta_writes;
        let unset = delta(cfg(None).unwrap());
        assert_eq!(unset.enabled, cfg!(feature = "delta-writes-test"));
        assert_eq!(unset.max_bytes, 131_072);
        let on = cfg(Some(
            serde_json::json!({ "enabled": true, "max_bytes": 4096 }),
        ))
        .unwrap();
        on.validate().unwrap();
        let on = delta(on);
        assert!(on.enabled);
        assert_eq!((on.max_bytes, on.max_deltas_per_cell), (4096, 32));
        assert_eq!(on.fold_concurrency, 4);
        for (folders, ok) in [(0, false), (1, true), (32, true), (33, false)] {
            let got = cfg(Some(serde_json::json!({ "fold_concurrency": folders }))).unwrap();
            assert_eq!(got.validate().is_ok(), ok, "fold_concurrency {folders}");
        }
        assert_eq!(on.fold_batch_cells, 32);
        for (cells, ok) in [(0, false), (1, true), (256, true), (257, false)] {
            let got = cfg(Some(serde_json::json!({ "fold_batch_cells": cells }))).unwrap();
            assert_eq!(got.validate().is_ok(), ok, "fold_batch_cells {cells}");
        }
        assert!(cfg(Some(serde_json::json!({ "enable": true }))).is_err());
        let bad = serde_json::json!({ "max_pending_bytes": 10, "fold_headroom_bytes": 10 });
        assert!(cfg(Some(bad)).unwrap().validate().is_err());
    }

    #[test]
    fn concurrent_commits_are_configured_per_node_and_off_unless_asked_for() {
        let cfg = |value: Option<bool>| {
            let mut metadata = serde_json::json!({
                "listen": "127.0.0.1:0",
                "peers": {},
                "data_nodes": [{ "id": "d1", "addr": "d1:7000" }],
                "replicas": 1,
            });
            if let Some(v) = value {
                metadata["concurrent_commits"] = v.into();
            }
            let node: super::NodeConfig = serde_json::from_value(serde_json::json!({
                "node_id": "m1",
                "data_dir": "/tmp/x",
                "http_listen": "127.0.0.1:0",
                "metadata": metadata,
            }))
            .unwrap();
            node.metadata.unwrap().concurrent_commits
        };
        // Unset takes the engine default, which is off.
        assert_eq!(cfg(None), None);
        let engine = crate::engine::EngineConfig::new("/tmp/x");
        assert_eq!(
            engine.concurrent_commits,
            cfg!(feature = "concurrent-commits-test")
        );
        assert_eq!(cfg(Some(true)), Some(true));
        assert_eq!(cfg(Some(false)), Some(false));
    }

    #[test]
    fn the_write_minimum_is_configured_per_node_and_unset_unless_asked_for() {
        let cfg = |value: Option<usize>| {
            let mut metadata = serde_json::json!({
                "listen": "127.0.0.1:0",
                "peers": {},
                "data_nodes": [{ "id": "d1", "addr": "d1:7000" }],
                "replicas": 1,
            });
            if let Some(v) = value {
                metadata["min_replicas"] = v.into();
            }
            let node: super::NodeConfig = serde_json::from_value(serde_json::json!({
                "node_id": "m1",
                "data_dir": "/tmp/x",
                "http_listen": "127.0.0.1:0",
                "metadata": metadata,
            }))
            .unwrap();
            node.metadata.unwrap().min_replicas
        };
        assert_eq!(cfg(None), None);
        assert_eq!(
            crate::engine::EngineConfig::new("/tmp/x").min_replicas,
            None
        );
        assert_eq!(cfg(Some(2)), Some(2));
    }

    #[test]
    fn spread_placement_is_configured_per_node() {
        let cfg = |value: Option<bool>| {
            let mut metadata = serde_json::json!({
                "listen": "127.0.0.1:0",
                "peers": {},
                "data_nodes": [{ "id": "d1", "addr": "d1:7000" }],
                "replicas": 1,
            });
            if let Some(v) = value {
                metadata["spread_placement"] = v.into();
            }
            let node: super::NodeConfig = serde_json::from_value(serde_json::json!({
                "node_id": "m1",
                "data_dir": "/tmp/x",
                "http_listen": "127.0.0.1:0",
                "metadata": metadata,
            }))
            .unwrap();
            node.metadata.unwrap().spread_placement
        };
        assert_eq!(cfg(None), None);
        assert!(!crate::engine::EngineConfig::new("/tmp/x").spread_placement);
        assert_eq!(cfg(Some(true)), Some(true));
        assert_eq!(cfg(Some(false)), Some(false));
    }

    #[test]
    fn drain_and_rebalance_are_configured_per_node_and_checked() {
        let cfg = |extra: serde_json::Value| {
            let mut metadata = serde_json::json!({
                "listen": "127.0.0.1:0",
                "peers": {},
                "data_nodes": [{ "id": "d1", "addr": "d1:7000" }],
                "replicas": 1,
            });
            for (k, v) in extra.as_object().unwrap() {
                metadata[k] = v.clone();
            }
            let node: super::NodeConfig = serde_json::from_value(serde_json::json!({
                "node_id": "m1",
                "data_dir": "/tmp/x",
                "http_listen": "127.0.0.1:0",
                "metadata": metadata,
            }))
            .unwrap();
            node.validate().map(|()| node.metadata.unwrap())
        };
        let unset = cfg(serde_json::json!({})).unwrap();
        assert!(unset.drain_nodes.is_empty());
        assert_eq!(unset.rebalance_threshold_percent, None);
        let engine = crate::engine::EngineConfig::new("/tmp/x");
        assert!(engine.drain_nodes.is_empty());
        assert_eq!(engine.rebalance_threshold_percent, None);

        let set = cfg(serde_json::json!({
            "drain_nodes": ["d1"],
            "rebalance_threshold_percent": 10,
        }))
        .unwrap();
        assert_eq!(set.drain_nodes, ["d1"]);
        assert_eq!(set.rebalance_threshold_percent, Some(10));

        for bad in [
            serde_json::json!({ "drain_nodes": ["d2"] }),
            serde_json::json!({ "rebalance_threshold_percent": 0 }),
            serde_json::json!({ "rebalance_threshold_percent": 101 }),
            serde_json::json!({ "drain_nodes": ["d1"], "repair_interval_secs": 0 }),
            serde_json::json!({ "rebalance_threshold_percent": 5, "repair_interval_secs": 0 }),
        ] {
            assert!(cfg(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_atomic_truncate_is_configured_per_node_and_off_unless_asked_for() {
        let cfg = |value: Option<bool>| {
            let mut metadata = serde_json::json!({
                "listen": "127.0.0.1:0",
                "peers": {},
                "data_nodes": [{ "id": "d1", "addr": "d1:7000" }],
                "replicas": 1,
            });
            if let Some(v) = value {
                metadata["atomic_truncate"] = v.into();
            }
            let node: super::NodeConfig = serde_json::from_value(serde_json::json!({
                "node_id": "m1",
                "data_dir": "/tmp/x",
                "http_listen": "127.0.0.1:0",
                "metadata": metadata,
            }))
            .unwrap();
            node.metadata.unwrap().atomic_truncate
        };
        // Unset takes the engine default, which is off.
        assert_eq!(cfg(None), None);
        let engine = crate::engine::EngineConfig::new("/tmp/x");
        assert_eq!(
            engine.atomic_truncate,
            cfg!(feature = "atomic-truncate-test")
        );
        assert_eq!(cfg(Some(true)), Some(true));
        assert_eq!(cfg(Some(false)), Some(false));
    }

    /// Both say "ask again": the FUSE client retries 503 and gives up on 409.
    #[test]
    fn unknown_outcomes_and_pending_folds_are_retryable() {
        use super::{error_response, MetaError, NativeError, RaftError};
        for e in [
            NativeError::Unknown("timed out".into()),
            NativeError::Unreachable("x".into()),
            MetaError::Busy("x".into()).into(),
            RaftError::Rejected(MetaError::Busy("x".into())).into(),
        ] {
            assert_eq!(error_response(e).status, 503);
        }
    }

    #[test]
    fn a_replica_out_of_space_says_so_to_writes_only() {
        use super::{refusal, NativeError, RaftError};
        let full = || {
            [
                RaftError::OutOfSpace("full".into()),
                RaftError::Io(std::io::Error::from_raw_os_error(libc::ENOSPC)),
                RaftError::Wal(std::io::Error::from_raw_os_error(libc::EDQUOT).into()),
            ]
            .map(NativeError::Raft)
        };
        for (method, code) in [
            ("POST", "no_space"),
            ("PUT", "no_space"),
            ("GET", "unavailable"),
        ] {
            for e in full() {
                let answer = refusal(method, e);
                assert_eq!(answer.status, 503);
                let body: serde_json::Value = serde_json::from_slice(&answer.body).unwrap();
                assert_eq!(body["code"], code, "{method}");
            }
        }
    }

    /// A replica stopped by a non-space storage error is retryable (503), not a final 500, so
    /// the client fails over; an internal inconsistency stays a 500.
    #[test]
    fn a_replica_stopped_by_a_storage_error_is_retryable() {
        use super::{refusal, NativeError, RaftError};
        let broken = || {
            [
                RaftError::Io(std::io::Error::other("broken")),
                RaftError::StorageFailed("fsync failed".into()),
                RaftError::Shutdown,
            ]
        };
        for method in ["GET", "POST"] {
            for e in broken() {
                let answer = refusal(method, NativeError::Raft(e));
                assert_eq!(answer.status, 503);
                let body: serde_json::Value = serde_json::from_slice(&answer.body).unwrap();
                assert_eq!(body["code"], "unavailable");
                assert_eq!(body["cluster_full"], false);
            }
        }
        let bad = NativeError::Raft(RaftError::Inconsistent("x".into()));
        assert_eq!(refusal("POST", bad).status, 500);
    }

    /// Placement fails before anything is proposed, and says so: a client must not mistake it
    /// for a proposal of unknown outcome.
    #[test]
    fn too_few_replicas_is_a_refusal_with_its_own_code() {
        use super::{refusal, NativeError};
        let answer = refusal(
            "PUT",
            NativeError::InsufficientReplicas {
                needed: 3,
                found: 2,
            },
        );
        assert_eq!(answer.status, 503);
        let body: serde_json::Value = serde_json::from_slice(&answer.body).unwrap();
        assert_eq!(body["code"], "no_replicas");
        assert_eq!(body["cluster_full"], false);
    }

    #[test]
    fn only_a_cluster_without_room_says_so() {
        use super::{error_response, NativeError, RaftError};
        let flag = |e| {
            let answer = error_response(e);
            assert_eq!(answer.status, 503);
            let body: serde_json::Value = serde_json::from_slice(&answer.body).unwrap();
            assert_eq!(body["code"], "no_space");
            body["cluster_full"].as_bool().unwrap()
        };
        assert!(flag(NativeError::NoSpace {
            needed: 2,
            found: 1
        }));
        // One replica's own disk: another node may still have room.
        assert!(!flag(NativeError::Raft(RaftError::OutOfSpace(
            "full".into()
        ))));
    }
}
