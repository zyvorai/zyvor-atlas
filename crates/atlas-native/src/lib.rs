// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Atlas Native distributed-storage core.
//!
//! Phase 2 added a durable metadata command log, replayable state machine, extent reference
//! counting and safe metadata reclamation. Phase 3 adds WAL checkpoint/compaction, device-space
//! free lists so reclaimed extents are physically reused, and a sans-IO Raft core ([`raft`]) that
//! replicates the same `MetaCommand` log across metadata replicas and applies it through the same
//! `Catalog` state machine. Phase 4 puts replicas on other hosts through [`data_node`] and lets
//! [`NativeEngine`] commit through Raft ([`MetaBackend::Raft`]); both transports support mutual TLS
//! ([`tls`]). [`node::NativeNode`] (binary `atlas-native-node`) runs either or both roles with an
//! HTTP ops/volume endpoint.

pub mod acl;
pub mod activity;
pub mod alloc;
pub mod cdc;
pub mod checksum;
pub mod compress;
#[cfg(feature = "cufile")]
pub mod cufile;
pub mod data_node;
pub mod device;
mod durable;
pub mod ec;
pub mod engine;
#[cfg(test)]
mod fault_tests;
mod fence_file;
pub mod gc;
pub mod gpu;
pub mod grant;
pub mod http;
pub mod inodes;
pub mod leases;
pub mod membership;
pub mod metadata;
pub mod metrics;
pub mod namespace;
pub mod node;
pub mod object;
pub mod placement;
pub mod prealloc;
pub mod raft;
pub mod raft_server;
pub mod raft_snapshot;
pub mod raw;
#[cfg(all(target_os = "linux", feature = "rdma"))]
pub mod rdma;
pub mod rdma_link;
pub mod rdma_pipeline;
pub mod read_lease;
pub mod rebuild;
pub mod restart;
pub mod store;
mod sync_guard;
pub mod telemetry;
pub mod tls;
pub mod tracked;
#[cfg(all(target_os = "linux", feature = "io-uring"))]
pub mod uring;
pub mod wal;

/// `eprintln!` that drops the line when stderr cannot be written (a log file on a full disk)
/// instead of panicking: the thread reporting a failure must live to act on it.
#[doc(hidden)]
#[macro_export]
macro_rules! log_line {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

pub use alloc::{FreeList, FreeRange};
pub use data_node::{DataNodeServer, RemoteDevice};
pub use device::{BlockStore, DeviceId, FileDevice, Space};
pub use engine::{
    run_folders, CommitPoint, DeltaConfig, DeltaPoint, DrainProgress, EngineConfig, ExportInfo,
    ExportManifest, ExportStats, FileLayout, HostLocality, LayoutExtent, LayoutReplica, Locality,
    MetaBackend, Move, MovePlan, MoveReason, NativeEngine, NativeError, NodeLocality, NodeStatus,
    ObjectKind, PinReport, Rejoin, RepairStats, TierPolicy, TierStats, VolumeInfo,
    MAX_FOLD_CONCURRENCY,
};
pub use gc::GcStats;
pub use grant::{Grant, GrantKey};
pub use membership::Membership;
pub use metadata::{Catalog, MetaCommand, SnapshotId, VolumeId};
pub use namespace::{
    AppendExtents, AppendMark, ConditionalRename, ConditionalUnlink, FsId, FsOp, FsQuota, Inode,
    InodeKind, NodeType, RenameExpect, SetAttr, TruncateExtent, XattrMode, ROOT_INO,
};
pub use placement::{FailureDomain, Node, PlacementPolicy};
pub use prealloc::{PreallocConfig, PreallocStats};
pub use raft::{Envelope, Message, RaftConfig, RaftCounters, RaftError, RaftNode, ReadLease, Role};
pub use raft_server::{RaftMux, RaftServer, RaftStatus};
pub use raw::{open_store, DeviceBackend};
pub use rdma_link::{FakeTransport, RdmaConfig, RdmaSnapshot, RdmaStats, RdmaTransport};
pub use restart::{DeviceRestart, RestartPolicy};
pub use tls::TlsIdentity;
