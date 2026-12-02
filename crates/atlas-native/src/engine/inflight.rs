// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Free-space allocation shared by every placement in flight.
//!
//! A placement writes data into free ranges before the command that installs it commits, so
//! the applied free list alone can't stop two placements from picking the same range. Every
//! placement (locked writes, unlocked aligned writes, repair) therefore draws from one view:
//! the applied free list minus each range a placement holds. A placement holds its ranges until
//! its commit has applied or failed; a commit whose outcome is unknown (a timeout, a lost
//! leadership) may still apply, so its ranges stay out of the view for [`QUARANTINE`].
//!
//! A placement that fails has proposed nothing, so what it appended is referenced by nothing
//! and never will be. No catalog lists those ranges, so this engine remembers them and gives
//! them to later placements; otherwise every retry of a write that cannot succeed (some nodes
//! full, say) would use up more of the others. Only the memory of this engine holds them: after
//! a restart they stay unused. Ranges it took from the catalog's free list are never
//! remembered: another leader may have given them out meanwhile.

use std::{
    collections::BTreeMap,
    sync::{atomic::Ordering, Mutex},
    time::{Duration, Instant},
};

use super::{NativeEngine, NativeError};
use crate::{
    alloc::{FreeList, FreeRange},
    metadata::ReplicaRef,
    raft::RaftError,
    wal::WalError,
};

/// How long a view may be reused before it is rebuilt from the applied free list (picking up
/// space freed meanwhile).
const REFRESH: Duration = Duration::from_secs(1);
/// How long the ranges of a commit with an unknown outcome stay unavailable.
pub(super) const QUARANTINE: Duration = Duration::from_secs(300);

#[derive(Debug, Default)]
pub(super) struct Inflight {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    /// The applied free list minus held and quarantined ranges, when it was built, and the term
    /// of the lease that built it.
    view: Option<(FreeList, Instant, u64)>,
    held: BTreeMap<u64, Vec<FreeRange>>,
    quarantine: Vec<(Instant, FreeRange)>,
    /// Ranges appended for placements that failed.
    recycled: FreeList,
    /// Of what each lease holds, the ranges it took from the catalog's free list.
    listed: BTreeMap<u64, Vec<FreeRange>>,
    next: u64,
}

/// One placement's claim on free space; dropping it releases what it holds.
pub(super) struct Lease<'a> {
    engine: &'a NativeEngine,
    token: u64,
    /// The term the holder allocates in ([`NativeEngine::write_fence`]).
    term: u64,
}

impl NativeEngine {
    /// Errors once the local log has failed. Its unacknowledged record may still apply after a
    /// restart, so nothing may then overwrite or delete what that record could refer to.
    pub(super) fn check_log(&self) -> Result<(), NativeError> {
        if self.log_failed.load(Ordering::SeqCst) {
            return Err(NativeError::Wal(WalError::Failed(
                "no data is placed or deleted until the engine is reopened".into(),
            )));
        }
        Ok(())
    }

    /// The ranges taken back from failed placements and not yet reused.
    pub(super) fn recycled(&self) -> Vec<FreeRange> {
        self.inflight
            .state
            .lock()
            .map(|s| s.recycled.ranges().to_vec())
            .unwrap_or_default()
    }

    /// A claim on free space for data written under term `term`.
    pub(super) fn lease(&self, term: u64) -> Result<Lease<'_>, NativeError> {
        // With a failed local log nothing placed now can commit, and writing it could
        // overwrite ranges that the log's unacknowledged record refers to.
        self.check_log()?;
        // Leases clients held and never committed come due here, so their space is reclaimed
        // by the next placement.
        self.reap_direct();
        let mut s = self
            .inflight
            .state
            .lock()
            .map_err(|_| NativeError::Poisoned("alloc"))?;
        s.next += 1;
        let token = s.next;
        s.held.insert(token, Vec::new());
        Ok(Lease {
            engine: self,
            token,
            term,
        })
    }
}

impl Lease<'_> {
    /// Finds and holds `len` free bytes on `node_id`'s device `device_index`.
    pub fn take(
        &self,
        node_id: &str,
        device_index: usize,
        len: u64,
    ) -> Result<Option<u64>, NativeError> {
        let mut s = self
            .engine
            .inflight
            .state
            .lock()
            .map_err(|_| NativeError::Poisoned("alloc"))?;
        let s = &mut *s;
        if let Some(offset) = s.recycled.find(node_id, device_index, len) {
            s.recycled.reserve(node_id, device_index, offset, len);
            s.held.entry(self.token).or_default().push(FreeRange {
                node_id: node_id.to_string(),
                device_index,
                offset,
                len,
            });
            return Ok(Some(offset));
        }
        // A view from another term may predate another leader's allocations.
        if s.view
            .as_ref()
            .is_none_or(|(_, at, term)| at.elapsed() >= REFRESH || *term != self.term)
        {
            let mut view = self.engine.with_catalog(|c| c.free.clone())?;
            let now = Instant::now();
            s.quarantine.retain(|(until, _)| *until > now);
            for r in s
                .held
                .values()
                .flatten()
                .chain(s.quarantine.iter().map(|(_, r)| r))
            {
                // A range whose commit already applied is no longer free: nothing to do.
                view.reserve(&r.node_id, r.device_index, r.offset, r.len);
            }
            s.view = Some((view, now, self.term));
        }
        let Some((view, ..)) = s.view.as_mut() else {
            return Ok(None);
        };
        let Some(offset) = view.find(node_id, device_index, len) else {
            return Ok(None);
        };
        view.reserve(node_id, device_index, offset, len);
        let range = FreeRange {
            node_id: node_id.to_string(),
            device_index,
            offset,
            len,
        };
        s.listed.entry(self.token).or_default().push(range.clone());
        s.held.entry(self.token).or_default().push(range);
        Ok(Some(offset))
    }

    /// Takes back the `len` bytes written at each of `replicas` for a placement that failed
    /// before anything referring to them was proposed, except those this lease took from the
    /// catalog's free list.
    pub fn recycle(&self, replicas: &[ReplicaRef], len: u64) {
        // Best effort: ranges not taken back are only unused.
        let Ok(mut s) = self.engine.inflight.state.lock() else {
            return;
        };
        let s = &mut *s;
        let listed = s.listed.get(&self.token);
        for r in replicas {
            let from_list = listed.into_iter().flatten().any(|f| {
                f.node_id == r.node_id && f.device_index == r.device_index && f.offset == r.offset
            });
            if !from_list {
                // Refused only for a range already held here.
                let _ = s
                    .recycled
                    .release(&r.node_id, r.device_index, r.offset, len);
            }
        }
    }

    /// Keeps this lease's ranges out of the view after `e`, if `e` leaves it unknown whether
    /// the commit using them will apply.
    pub fn settle(&self, e: &NativeError) {
        let unknown = matches!(
            e,
            NativeError::Raft(
                RaftError::Timeout { .. }
                    | RaftError::LeadershipLost { .. }
                    | RaftError::Shutdown
                    | RaftError::Io(_)
                    | RaftError::Wal(_)
                    | RaftError::StorageFailed(_)
                    | RaftError::OutOfSpace(_)
            )
            // The local log: a restart may find the record and apply it.
            | NativeError::Wal(_)
        );
        if unknown {
            self.quarantine(QUARANTINE);
        }
    }

    /// Keeps everything this lease holds out of the view for `grace`, then lets it go. For
    /// ranges a client may still be writing, or whose commit may still apply.
    pub fn quarantine(&self, grace: Duration) {
        if let Ok(mut s) = self.engine.inflight.state.lock() {
            let until = Instant::now() + grace;
            let held = s.held.insert(self.token, Vec::new()).unwrap_or_default();
            s.quarantine.extend(held.into_iter().map(|r| (until, r)));
        }
    }

    /// Keeps the ranges held after this value is gone, identified by the returned token, so a
    /// client can hold a lease across requests ([`NativeEngine::adopt`] takes it back).
    pub fn detach(self) -> u64 {
        let token = self.token;
        std::mem::forget(self);
        token
    }
}

impl NativeEngine {
    /// The lease a [`Lease::detach`] returned the token of.
    pub(super) fn adopt(&self, token: u64) -> Lease<'_> {
        // Adopted leases only settle or release what they hold; they never take more.
        Lease {
            engine: self,
            token,
            term: 0,
        }
    }
}

impl Drop for Lease<'_> {
    fn drop(&mut self) {
        if let Ok(mut s) = self.engine.inflight.state.lock() {
            s.held.remove(&self.token);
            s.listed.remove(&self.token);
            if s.held.is_empty() && s.quarantine.is_empty() {
                s.view = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::{engine::NativeEngine, metadata::ReplicaRef, EngineConfig, FailureDomain, Node};

    #[test]
    fn only_appended_ranges_are_taken_back() {
        let td = tempfile::tempdir().unwrap();
        let mut cfg = EngineConfig::new(td.path());
        cfg.extent_bytes = 16;
        let nodes = (1..=3)
            .map(|i| Node {
                id: format!("n{i}"),
                failure_domain: FailureDomain {
                    zone: "z".into(),
                    rack: format!("r{i}"),
                    host: format!("h{i}"),
                },
                free_bytes: 1 << 30,
                healthy: true,
            })
            .collect();
        let e = NativeEngine::open(cfg, nodes).unwrap();
        // An overwritten extent, reclaimed, puts a range per replica on the free list.
        let v = e.create_volume("v", 16).unwrap();
        e.write(&v, 0, &[1; 16]).unwrap();
        e.write(&v, 0, &[2; 16]).unwrap();
        e.gc_once().unwrap();
        let free = e.with_catalog(|c| c.free.ranges().to_vec()).unwrap();
        let listed = free.first().expect("a free range").clone();

        let lease = e.lease(1).unwrap();
        let offset = lease
            .take(&listed.node_id, listed.device_index, 16)
            .unwrap()
            .expect("space from the free list");
        let from_list = ReplicaRef {
            node_id: listed.node_id.clone(),
            device_index: listed.device_index,
            offset,
        };
        let appended = ReplicaRef {
            offset: 1 << 20,
            ..from_list.clone()
        };
        lease.recycle(&[from_list, appended], 16);
        drop(lease);
        let taken_back: Vec<u64> = e.recycled().iter().map(|r| r.offset).collect();
        assert_eq!(taken_back, [1 << 20]);

        // It is used before the free list, by one placement at a time.
        let (a, b) = (e.lease(1).unwrap(), e.lease(1).unwrap());
        let node = (listed.node_id.as_str(), listed.device_index);
        assert_eq!(a.take(node.0, node.1, 16).unwrap(), Some(1 << 20));
        assert_eq!(b.take(node.0, node.1, 16).unwrap(), Some(offset));
        assert!(e.recycled().is_empty());
    }
}
