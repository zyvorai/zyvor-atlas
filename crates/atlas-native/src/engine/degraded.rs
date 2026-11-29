// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Degraded writes ([`super::EngineConfig::min_replicas`]): committing an extent with fewer
//! copies than configured while nodes are down, and adding the missing copies later.

use std::collections::BTreeSet;

use super::{Meta, NativeEngine, NativeError, RepairStats};
use crate::{
    metadata::{ExtentRef, MetaCommand},
    raft::{RaftError, CAP_DEGRADED_WRITES},
};

impl NativeEngine {
    /// The fewest copies a new replicated extent may be committed with now.
    pub(super) fn write_floor(&self, fence: u64) -> Result<usize, NativeError> {
        let all = self.cfg.placement.replicas;
        let Some(min) = self.cfg.min_replicas.filter(|min| *min < all) else {
            return Ok(all);
        };
        Ok(if self.allow_degraded_writes(fence)? {
            min
        } else {
            all
        })
    }

    /// Whether the catalog records that missing copies can be added. Records it the first time
    /// every metadata node says it decodes the commands, so that it holds from then on, when one
    /// of them is down too.
    fn allow_degraded_writes(&self, fence: u64) -> Result<bool, NativeError> {
        if self.degraded_writes_allowed()? {
            return Ok(true);
        }
        let all_decode = match &self.meta {
            Meta::Local { .. } => true,
            Meta::Raft { server, .. } => server.peers_support(CAP_DEGRADED_WRITES)?,
        };
        if !all_decode {
            return Ok(false);
        }
        self.commit(MetaCommand::AllowDegradedWrites, Some(fence))?;
        Ok(true)
    }

    /// Whether this catalog has recorded degraded writes ([`CAP_DEGRADED_WRITES`]).
    pub fn degraded_writes_allowed(&self) -> Result<bool, NativeError> {
        self.with_catalog(|c| c.features & CAP_DEGRADED_WRITES != 0)
    }

    /// Writes `data` (the verified stored bytes of `ext`) to further nodes until the extent has
    /// the configured number of copies, none on a `lost` node. Counts a copy it could not place
    /// as deferred. Does nothing unless degraded writes have been recorded, and nothing to an
    /// extent that is erasure-coded, tiered or no longer referenced.
    pub(super) fn add_missing_replicas(
        &self,
        ext: &ExtentRef,
        data: &[u8],
        lost: &BTreeSet<String>,
        fence: u64,
        st: &mut RepairStats,
    ) -> Result<(), NativeError> {
        let want = self.cfg.placement.replicas;
        if ext.ec.is_some() || !self.degraded_writes_allowed()? {
            return Ok(());
        }
        loop {
            let _write = self
                .write_lock
                .lock()
                .map_err(|_| NativeError::Poisoned("write"))?;
            let current = self.with_catalog(|c| {
                c.extents
                    .get(&ext.id)
                    .filter(|m| !m.tombstoned && m.refs > 0)
                    .map(|m| m.extent.clone())
            })?;
            let Some(current) = current else {
                return Ok(());
            };
            let have = current.replicas.len();
            if current.ec.is_some() || current.object.is_some() || have == 0 || have >= want {
                return Ok(());
            }
            let taken_nodes: BTreeSet<&str> = current
                .replicas
                .iter()
                .map(|r| r.node_id.as_str())
                .collect();
            let taken_hosts: BTreeSet<&str> = current
                .replicas
                .iter()
                .filter_map(|r| self.node(&r.node_id).ok())
                .map(|n| n.spec.failure_domain.host.as_str())
                .collect();
            let distinct = self.cfg.placement.require_distinct_hosts;
            let order = self.placement_order(data.len() as u64, |n| {
                lost.contains(&n.id)
                    || taken_nodes.contains(n.id.as_str())
                    || (distinct && taken_hosts.contains(n.failure_domain.host.as_str()))
                    || (current.delta && !self.byte_granular(&n.id))
            });
            let alloc = self.lease(fence)?;
            let mut placed = None;
            for node_id in order {
                if let Some(r) = self.place_replica(&node_id, fence, data, &alloc)? {
                    placed = Some(r);
                    break;
                }
            }
            let Some(new) = placed else {
                st.deferred += 1;
                return Ok(());
            };
            let cmd = MetaCommand::AddReplica {
                extent_id: ext.id.clone(),
                new,
            };
            match self
                .commit(cmd, Some(fence))
                .inspect_err(|e| alloc.settle(e))
            {
                Ok(()) => {
                    st.replicas_repaired += 1;
                    st.bytes_written += data.len() as u64;
                    self.telemetry.replica_repaired();
                }
                // The extent was reclaimed or rewritten meanwhile.
                Err(NativeError::Metadata(_) | NativeError::Raft(RaftError::Rejected(_))) => {
                    st.deferred += 1;
                    return Ok(());
                }
                Err(e) => return Err(e),
            }
        }
    }
}
