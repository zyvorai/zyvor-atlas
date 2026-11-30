// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Moving stored data between data nodes: off the nodes being drained
//! ([`super::EngineConfig::drain_nodes`]) and from fuller nodes to emptier ones
//! ([`super::EngineConfig::rebalance_threshold_percent`]).
//!
//! A move copies one replica or shard to another node and then commits
//! [`MetaCommand::ReplaceReplica`], so the part stays where it was until its replacement is
//! committed, and the number of parts never changes.

use std::{
    collections::{BTreeMap, BTreeSet},
    time::Duration,
};

use super::{NativeEngine, NativeError, NodeRuntime, RepairStats};
use crate::{
    checksum,
    metadata::{ExtentMeta, ExtentRef, MetaCommand, ReplicaRef},
    raft::RaftError,
};

/// Why a part is being moved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveReason {
    /// Its node is being drained.
    Drain,
    /// Its node holds more than its share.
    Balance,
}

/// One replica or shard to move.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Move {
    pub extent_id: String,
    pub from: ReplicaRef,
    /// The node to move it to.
    pub to: String,
    /// Bytes the part takes on a device.
    pub bytes: u64,
    pub reason: MoveReason,
}

/// What a draining node still holds, as of the plan that reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct DrainProgress {
    pub node_id: String,
    /// Extents with a part on the node, including ones no longer referenced that garbage
    /// collection has yet to reclaim.
    pub extents: u64,
    pub bytes: u64,
    /// Of `extents`, referenced ones that no node can take now.
    pub blocked: u64,
}

/// See [`NativeEngine::plan_moves`].
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct MovePlan {
    pub moves: Vec<Move>,
    /// One entry per draining node, in id order.
    pub draining: Vec<DrainProgress>,
}

/// A node that can take parts now.
struct Target<'a> {
    id: &'a str,
    host: &'a str,
    rack: &'a str,
    weight: u64,
    byte_granular: bool,
}

/// What the placement rules need to know of every configured node.
struct Rules<'a> {
    /// Node id to host and rack.
    domains: BTreeMap<&'a str, (&'a str, &'a str)>,
    distinct_hosts: bool,
    distinct_racks: bool,
}

impl Rules<'_> {
    /// Whether the part of `e` on `from` may move to `to`: no other part there, none on its
    /// host where hosts must differ, and byte-granular writes for a delta.
    fn allows(&self, e: &ExtentRef, from: &str, to: &Target<'_>) -> bool {
        (!e.delta || to.byte_granular)
            && e.replicas.iter().all(|r| {
                r.node_id != to.id
                    && !(self.distinct_hosts
                        && r.node_id != from
                        && self
                            .domains
                            .get(r.node_id.as_str())
                            .is_some_and(|d| d.0 == to.host))
            })
    }

    /// Whether that move leaves the extent on fewer racks than it is on.
    fn narrows(&self, e: &ExtentRef, from: &str, to: &Target<'_>) -> bool {
        if !self.distinct_racks {
            return false;
        }
        let rack = |id: &str| self.domains.get(id).map(|d| d.1);
        let before: BTreeSet<_> = e.replicas.iter().filter_map(|r| rack(&r.node_id)).collect();
        let mut after: BTreeSet<_> = e
            .replicas
            .iter()
            .filter(|r| r.node_id != from)
            .filter_map(|r| rack(&r.node_id))
            .collect();
        after.insert(to.rack);
        after.len() < before.len()
    }
}

fn live(m: &ExtentMeta) -> bool {
    !m.tombstoned && m.refs > 0
}

impl NativeEngine {
    /// Whether `node_id` is being drained.
    pub(super) fn draining(&self, node_id: &str) -> bool {
        self.cfg.drain_nodes.contains(node_id)
    }

    /// Whether there is ever anything to move: a node to drain, or balancing asked for.
    pub fn moves_configured(&self) -> bool {
        !self.cfg.drain_nodes.is_empty() || self.cfg.rebalance_threshold_percent.is_some()
    }

    fn move_target<'a>(&self, n: &'a NodeRuntime) -> Target<'a> {
        Target {
            id: &n.spec.id,
            host: &n.spec.failure_domain.host,
            rack: &n.spec.failure_domain.rack,
            weight: n.spec.free_bytes.max(1),
            byte_granular: self.byte_granular(&n.spec.id),
        }
    }

    fn move_rules(&self) -> Rules<'_> {
        Rules {
            domains: self
                .nodes
                .iter()
                .map(|n| {
                    let d = &n.spec.failure_domain;
                    (n.spec.id.as_str(), (d.host.as_str(), d.rack.as_str()))
                })
                .collect(),
            distinct_hosts: self.cfg.placement.require_distinct_hosts,
            distinct_racks: self.cfg.placement.prefer_distinct_racks,
        }
    }

    /// The next moves to make, at most `limit` and none of an extent in `skip`. Reads metadata
    /// only, but walks the whole extent table.
    ///
    /// Parts on draining nodes come first, each to the node that holds the least for its
    /// `free_bytes`, preferring one that keeps the extent on as many racks. When none can
    /// leave, and every node that is not draining answering, parts move from nodes above
    /// their share to nodes below it, until each is within the threshold of its share or no
    /// move brings them closer. A move never takes a node past its share, so balancing ends.
    pub fn plan_moves(
        &self,
        lost: &BTreeSet<String>,
        skip: &BTreeSet<String>,
        limit: usize,
    ) -> Result<MovePlan, NativeError> {
        if !self.moves_configured() {
            return Ok(MovePlan::default());
        }
        // Nodes that have not answered since they last failed a request, however recently.
        let failing = self.lost_nodes(Duration::ZERO);
        let targets: Vec<Target<'_>> = self
            .nodes
            .iter()
            .filter(|n| {
                !lost.contains(&n.spec.id)
                    && !failing.contains(&n.spec.id)
                    && !self.draining(&n.spec.id)
                    && self.has_offered_device(n)
            })
            .map(|n| self.move_target(n))
            .collect();
        let rules = self.move_rules();
        let all_up = self
            .nodes
            .iter()
            .filter(|n| !self.draining(&n.spec.id))
            .all(|n| targets.iter().any(|t| t.id == n.spec.id));
        self.with_catalog(|c| {
            let mut used: BTreeMap<&str, u64> = targets.iter().map(|t| (t.id, 0)).collect();
            let mut draining: BTreeMap<&str, DrainProgress> = self
                .cfg
                .drain_nodes
                .iter()
                .map(|id| {
                    let progress = DrainProgress {
                        node_id: id.clone(),
                        ..DrainProgress::default()
                    };
                    (id.as_str(), progress)
                })
                .collect();
            for m in c.extents.values() {
                let e = &m.extent;
                for r in &e.replicas {
                    if live(m) {
                        if let Some(u) = used.get_mut(r.node_id.as_str()) {
                            *u += e.stored_len();
                        }
                    }
                    if let Some(p) = draining.get_mut(r.node_id.as_str()) {
                        p.extents += 1;
                        p.bytes += e.stored_len();
                        if live(m) && !targets.iter().any(|t| rules.allows(e, &r.node_id, t)) {
                            p.blocked += 1;
                        }
                    }
                }
            }
            let mut moves = Vec::new();
            // Whether any part could leave a draining node, skipped ones included.
            let mut drainable = false;
            if draining.values().any(|p| p.extents > p.blocked) {
                for (id, m) in c.extents.iter() {
                    if moves.len() >= limit {
                        break;
                    }
                    if !live(m) {
                        continue;
                    }
                    let e = &m.extent;
                    // One move of an extent at a time: the next plan sees where it went.
                    let Some((from, to)) = e
                        .replicas
                        .iter()
                        .filter(|r| draining.contains_key(r.node_id.as_str()))
                        .find_map(|r| {
                            targets
                                .iter()
                                .filter(|t| rules.allows(e, &r.node_id, t))
                                .min_by(|a, b| {
                                    let share =
                                        |t: &Target<'_>| used[t.id] as f64 / t.weight as f64;
                                    rules
                                        .narrows(e, &r.node_id, a)
                                        .cmp(&rules.narrows(e, &r.node_id, b))
                                        .then_with(|| share(a).total_cmp(&share(b)))
                                        .then_with(|| a.id.cmp(b.id))
                                })
                                .map(|t| (r, t))
                        })
                    else {
                        continue;
                    };
                    drainable = true;
                    if skip.contains(id) {
                        continue;
                    }
                    if let Some(u) = used.get_mut(to.id) {
                        *u += e.stored_len();
                    }
                    moves.push(Move {
                        extent_id: id.clone(),
                        from: from.clone(),
                        to: to.id.to_string(),
                        bytes: e.stored_len(),
                        reason: MoveReason::Drain,
                    });
                }
            }
            if let Some(percent) = self.cfg.rebalance_threshold_percent {
                if !drainable && all_up {
                    moves = balance_moves(
                        &targets,
                        &rules,
                        used,
                        c.extents
                            .iter()
                            .filter(|(id, m)| live(m) && !skip.contains(*id)),
                        percent,
                        limit,
                    );
                }
            }
            MovePlan {
                moves,
                draining: draining.into_values().collect(),
            }
        })
    }

    /// Makes one move of a plan. Counts it in `replicas_repaired` when committed, and in
    /// `deferred` when it could not be made now: the extent changed or went away, its data
    /// could not be read, or the target did not take it. Under Raft only the leader can.
    pub fn move_part(&self, mv: &Move) -> Result<RepairStats, NativeError> {
        let fence = self.write_fence()?;
        let _repair = self
            .repair_lock
            .lock()
            .map_err(|_| NativeError::Poisoned("repair"))?;
        let mut st = RepairStats::default();
        let current = |id: &str| {
            self.with_catalog(|c| {
                c.extents
                    .get(id)
                    .filter(|m| live(m))
                    .map(|m| m.extent.clone())
            })
        };
        let Some(ext) = current(&mv.extent_id)? else {
            st.deferred += 1;
            return Ok(st);
        };
        st.extents_checked += 1;
        let Some(part) = ext.replicas.iter().position(|r| *r == mv.from) else {
            st.deferred += 1;
            return Ok(st);
        };
        let Some(data) = self.read_part(&ext, part) else {
            st.deferred += 1;
            return Ok(st);
        };
        st.bytes_read += data.len() as u64;
        let _write = self
            .write_lock
            .lock()
            .map_err(|_| NativeError::Poisoned("write"))?;
        let unchanged = current(&ext.id)?.is_some_and(|e| e.replicas == ext.replicas);
        // The rules again: the plan may be older than the extent's replicas.
        let target = self.move_target(self.node(&mv.to)?);
        let rules = self.move_rules();
        let from = mv.from.node_id.as_str();
        let allowed = !self.draining(&mv.to)
            && rules.allows(&ext, from, &target)
            && (mv.reason == MoveReason::Drain || !rules.narrows(&ext, from, &target));
        // Empty while the target is backed off or none of its devices is offered.
        let order = self.placement_order(data.len() as u64, |n| n.id != mv.to);
        if !unchanged || !allowed || order.is_empty() {
            st.deferred += 1;
            return Ok(st);
        }
        let alloc = self.lease(fence)?;
        let Some(new) = self.place_replica(&mv.to, fence, &data, &alloc)? else {
            st.deferred += 1;
            return Ok(st);
        };
        let cmd = MetaCommand::ReplaceReplica {
            extent_id: ext.id.clone(),
            old: mv.from.clone(),
            new,
        };
        match self
            .commit(cmd, Some(fence))
            .inspect_err(|e| alloc.settle(e))
        {
            Ok(()) => {
                st.replicas_repaired += 1;
                st.bytes_written += data.len() as u64;
            }
            // The extent was reclaimed or rewritten meanwhile.
            Err(NativeError::Metadata(_) | NativeError::Raft(RaftError::Rejected(_))) => {
                st.deferred += 1;
            }
            Err(e) => return Err(e),
        }
        Ok(st)
    }

    /// The verified bytes of part `part` of `ext`: that shard of an erasure-coded extent, and
    /// of a replicated one the first replica that verifies, trying that part's own first.
    fn read_part(&self, ext: &ExtentRef, part: usize) -> Option<Vec<u8>> {
        if let Some(ec) = &ext.ec {
            return self.read_shard(ext, ec, part);
        }
        let others = (0..ext.replicas.len()).filter(|i| *i != part);
        for i in std::iter::once(part).chain(others) {
            let r = &ext.replicas[i];
            let Ok(node) = self.node(&r.node_id) else {
                continue;
            };
            let Some(device) = node.devices.get(r.device_index) else {
                continue;
            };
            match device.read_exact_at(r.offset, ext.payload_len) {
                Ok(buf) if checksum::verify(&buf, &ext.checksum) => {
                    self.mark_up(node);
                    return Some(buf);
                }
                Ok(_) => self.telemetry.checksum_failure(),
                Err(e) => self.read_failed(node, r.device_index, &e),
            }
        }
        None
    }
}

/// Moves from nodes above their share of `used` to nodes below it. Shares are in proportion to
/// the nodes' weights. Empty when every node is within `percent` of its share.
fn balance_moves<'c>(
    targets: &[Target<'_>],
    rules: &Rules<'_>,
    mut used: BTreeMap<&str, u64>,
    extents: impl Iterator<Item = (&'c String, &'c ExtentMeta)>,
    percent: u32,
    limit: usize,
) -> Vec<Move> {
    let total: u64 = used.values().sum();
    let weights: u128 = targets.iter().map(|t| u128::from(t.weight)).sum();
    if weights == 0 {
        return Vec::new();
    }
    let share: BTreeMap<&str, u64> = targets
        .iter()
        .map(|t| {
            let s = u128::from(total) * u128::from(t.weight) / weights;
            (t.id, s as u64)
        })
        .collect();
    let over = |used: &BTreeMap<&str, u64>, id: &str| used[id].saturating_sub(share[id]);
    let under = |used: &BTreeMap<&str, u64>, id: &str| share[id].saturating_sub(used[id]);
    let out = |used: &BTreeMap<&str, u64>, id: &str| {
        u128::from(used[id].abs_diff(share[id])) * 100 > u128::from(share[id]) * u128::from(percent)
    };
    if !targets.iter().any(|t| out(&used, t.id)) {
        return Vec::new();
    }
    // Up to `limit` parts of each node above its share that some node below could take.
    let mut parts: BTreeMap<&str, Vec<(&String, &ExtentMeta, &ReplicaRef)>> = BTreeMap::new();
    for (id, m) in extents {
        let e = &m.extent;
        let len = e.stored_len();
        for r in &e.replicas {
            let Some(from) = targets.iter().find(|t| t.id == r.node_id) else {
                continue;
            };
            let fits = len <= over(&used, from.id)
                && targets.iter().any(|to| {
                    len <= under(&used, to.id)
                        && rules.allows(e, from.id, to)
                        && !rules.narrows(e, from.id, to)
                });
            if fits {
                let held = parts.entry(from.id).or_default();
                if held.len() < limit {
                    held.push((id, m, r));
                }
            }
        }
    }
    let mut moves = Vec::new();
    let mut moved: BTreeSet<&String> = BTreeSet::new();
    while moves.len() < limit {
        let mut sources: Vec<&Target<'_>> = targets.iter().collect();
        sources.sort_by_key(|t| (std::cmp::Reverse(over(&used, t.id)), t.id));
        let mut sinks: Vec<&Target<'_>> = targets.iter().collect();
        sinks.sort_by_key(|t| (std::cmp::Reverse(under(&used, t.id)), t.id));
        let next = sources.iter().find_map(|from| {
            sinks.iter().find_map(|to| {
                if !(out(&used, from.id) || out(&used, to.id)) {
                    return None;
                }
                let held = parts.get(from.id)?;
                held.iter()
                    .find(|(id, m, _)| {
                        let (e, len) = (&m.extent, m.extent.stored_len());
                        !moved.contains(*id)
                            && len <= over(&used, from.id)
                            && len <= under(&used, to.id)
                            && rules.allows(e, from.id, to)
                            && !rules.narrows(e, from.id, to)
                    })
                    .map(|(id, m, r)| (from.id, to.id, *id, m.extent.stored_len(), *r))
            })
        });
        let Some((from, to, id, len, replica)) = next else {
            break;
        };
        if let Some(u) = used.get_mut(from) {
            *u -= len;
        }
        if let Some(u) = used.get_mut(to) {
            *u += len;
        }
        moved.insert(id);
        moves.push(Move {
            extent_id: id.clone(),
            from: replica.clone(),
            to: to.to_string(),
            bytes: len,
            reason: MoveReason::Balance,
        });
    }
    moves
}
