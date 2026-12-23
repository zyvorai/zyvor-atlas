// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! How much room the data nodes report: what `statfs` shows as free, what spread placement
//! weighs nodes by, and what the near-full and full limits are judged against
//! ([`super::EngineConfig::nearfull_percent`], [`super::EngineConfig::full_percent`]).

use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, MutexGuard, PoisonError,
    },
    time::{Duration, Instant},
};

use super::{NativeEngine, NodeRuntime};

/// How long an answer is reused: every ask is a request to each data node.
const FRESH_FOR: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
pub(super) struct Capacity {
    /// The last answer to [`NativeEngine::available_bytes`].
    available: Mutex<Option<(Instant, Option<u64>)>>,
    /// When the nodes were last asked for placement; held while they are being asked.
    asked: Mutex<Option<Instant>>,
    /// Set once the first round of answers is in.
    answered: AtomicBool,
    /// What each node that could tell answered then.
    fill: Mutex<BTreeMap<String, Room>>,
}

/// The room on one node's filesystems.
#[derive(Debug, Clone, Copy)]
pub(super) struct Room {
    /// Including freed ranges inside its devices.
    pub free: u64,
    /// 0 if the node cannot tell.
    pub total: u64,
}

/// How full a node is against the configured limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fill {
    /// Below the limits, or nothing is known.
    Normal,
    NearFull,
    Full,
}

/// What one node answered.
enum Answer {
    Room(Room),
    /// It cannot take writes now, so it adds none.
    Unusable,
    /// It cannot tell (an older build, or a raw device), so nothing can be said of the whole.
    Unknown,
}

impl NativeEngine {
    /// Bytes of new file or volume data the cluster has room for, counting every copy or shard
    /// each one needs. `None` if a data node that takes writes cannot tell. Compression and
    /// deduplication are not counted on, and the figure is up to [`FRESH_FOR`] old.
    pub(super) fn available_bytes(&self) -> Option<u64> {
        let mut cached = self
            .capacity
            .available
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((at, answer)) = *cached {
            if at.elapsed() < FRESH_FOR {
                return answer;
            }
        }
        let answer = self.ask_for_room();
        *cached = Some((Instant::now(), answer));
        answer
    }

    fn ask_for_room(&self) -> Option<u64> {
        let answers = self.ask_nodes()?;
        let mut free = Vec::with_capacity(answers.len());
        for (_, answer) in answers {
            match answer {
                // What the full limit keeps back is not room for new data.
                Answer::Room(room) => free.push(match self.cfg.full_percent {
                    Some(percent) => {
                        let kept =
                            u128::from(room.total) * u128::from(100 - percent.min(100)) / 100;
                        room.free.saturating_sub(kept as u64)
                    }
                    None => room.free,
                }),
                Answer::Unusable => {}
                Answer::Unknown => return None,
            }
        }
        // Each byte of data takes one byte on each of `parts` nodes, `per_part` times over.
        let (parts, per_part) = match self.cfg.erasure {
            Some(scheme) => (scheme.shards(), scheme.data),
            None => (self.cfg.placement.replicas, 1),
        };
        Some(placeable(free, parts).saturating_mul(per_part as u64))
    }

    /// What every data node answers, asked in parallel. `None` if the catalog cannot be read.
    fn ask_nodes(&self) -> Option<Vec<(String, Answer)>> {
        // Space inside the devices' data that appends need not find on the filesystem.
        let mut ranges = self.with_catalog(|c| c.free.ranges().to_vec()).ok()?;
        ranges.extend(self.recycled());
        let mut freed = BTreeMap::<(String, usize), u64>::new();
        for r in ranges {
            *freed.entry((r.node_id, r.device_index)).or_default() += r.len;
        }
        Some(std::thread::scope(|s| {
            let asked: Vec<_> = self
                .nodes
                .iter()
                .map(|n| (n.spec.id.clone(), s.spawn(|| self.node_room(n, &freed))))
                .collect();
            asked
                .into_iter()
                .map(|(id, h)| (id, h.join().unwrap_or(Answer::Unknown)))
                .collect()
        }))
    }

    /// The room of each node that can tell, up to [`FRESH_FOR`] old, for placement. Empty
    /// unless spread placement or a fill limit needs it. One caller at a time asks the nodes;
    /// the others go on with the last answer, or wait if there is none yet.
    pub(super) fn node_fill(&self) -> BTreeMap<String, Room> {
        let needed = self.cfg.spread_placement || self.fill_limits();
        if !needed {
            return BTreeMap::new();
        }
        let asked = match self.capacity.asked.try_lock() {
            Ok(asked) => Some(asked),
            // Going on with no answer at all would place data past the fill limits.
            Err(_) if !self.capacity.answered.load(Ordering::Acquire) => Some(
                self.capacity
                    .asked
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner),
            ),
            Err(_) => None,
        };
        if let Some(mut asked) = asked {
            if asked.is_none_or(|at| at.elapsed() >= FRESH_FOR) {
                if let Some(answers) = self.ask_nodes() {
                    let rooms: BTreeMap<String, Room> = answers
                        .into_iter()
                        .filter_map(|(id, answer)| match answer {
                            Answer::Room(room) => Some((id, room)),
                            Answer::Unusable | Answer::Unknown => None,
                        })
                        .collect();
                    *self.last_fill() = rooms;
                }
                *asked = Some(Instant::now());
                self.capacity.answered.store(true, Ordering::Release);
            }
        }
        self.last_fill().clone()
    }

    /// What the nodes last answered for placement, without asking them.
    pub(super) fn last_node_fill(&self) -> BTreeMap<String, Room> {
        self.last_fill().clone()
    }

    fn last_fill(&self) -> MutexGuard<'_, BTreeMap<String, Room>> {
        self.capacity
            .fill
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn fill_limits(&self) -> bool {
        self.cfg.nearfull_percent.is_some() || self.cfg.full_percent.is_some()
    }

    /// How full a node that answered `room` is.
    pub(super) fn fill_level(&self, room: Option<&Room>) -> Fill {
        let Some(room) = room.filter(|r| r.total > 0) else {
            return Fill::Normal;
        };
        let used = u128::from(room.total.saturating_sub(room.free));
        let at = |percent: Option<u32>| {
            percent.is_some_and(|p| used * 100 >= u128::from(room.total) * u128::from(p))
        };
        if at(self.cfg.full_percent) {
            Fill::Full
        } else if at(self.cfg.nearfull_percent) {
            Fill::NearFull
        } else {
            Fill::Normal
        }
    }

    fn node_room(&self, node: &NodeRuntime, freed: &BTreeMap<(String, usize), u64>) -> Answer {
        // A node backed off for being full still has the room it says it has.
        if !self.is_up(node) && !node.health.is_full() {
            return Answer::Unusable;
        }
        // Devices sharing a filesystem share its room.
        let mut pools = BTreeMap::new();
        let mut inside = 0u64;
        for (i, device) in node.devices.iter().enumerate() {
            match device.space() {
                Ok(Some(space)) => {
                    pools.insert(space.pool, (space.free, space.total));
                    inside += freed.get(&(node.spec.id.clone(), i)).copied().unwrap_or(0);
                }
                Ok(None) if device.failure().is_some() => {}
                Ok(None) => match device.probe() {
                    // A failed device reports no room.
                    Ok(Some(_)) => {}
                    _ => return Answer::Unknown,
                },
                Err(_) => return Answer::Unusable,
            }
        }
        let free = pools.values().map(|p| p.0).sum::<u64>() + inside;
        let total: u64 = if pools.values().all(|p| p.1 > 0) {
            pools.values().map(|p| p.1).sum()
        } else {
            0
        };
        Answer::Room(Room { free, total })
    }
}

/// The most that can be put on each of `parts` different nodes out of nodes with `free` room:
/// the largest `x` with `sum(min(free, x)) >= parts * x`.
fn placeable(mut free: Vec<u64>, parts: usize) -> u64 {
    if parts == 0 || free.len() < parts {
        return 0;
    }
    free.sort_unstable_by(|a, b| b.cmp(a));
    // With the `k` largest nodes taking a part of everything, the rest share the other parts.
    for k in 0..parts {
        let rest: u64 = free[k..].iter().fold(0, |sum, f| sum.saturating_add(*f));
        let x = rest / (parts - k) as u64;
        if free[k] <= x {
            return x;
        }
    }
    free[parts - 1]
}

#[cfg(test)]
mod tests {
    use super::placeable;

    /// The same answer, found by trying every size.
    fn by_search(free: &[u64], parts: usize) -> u64 {
        // With one part per write, all the room of all nodes can be used.
        let top = free.iter().sum();
        (0..=top)
            .filter(|&x| free.iter().map(|f| x.min(*f)).sum::<u64>() >= parts as u64 * x)
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn room_is_limited_by_how_many_nodes_each_write_needs() {
        assert_eq!(placeable(vec![100, 100, 100], 3), 100);
        assert_eq!(placeable(vec![100, 100, 100, 100], 3), 133);
        assert_eq!(placeable(vec![300, 10, 10], 3), 10);
        assert_eq!(placeable(vec![400, 400, 10, 10], 3), 20);
        assert_eq!(placeable(vec![400, 400, 0, 0], 3), 0);
        assert_eq!(placeable(vec![400, 400], 3), 0);
        assert_eq!(placeable(vec![7, 5], 1), 12);
    }

    #[test]
    fn matches_a_search_over_every_size() {
        let values = [0u64, 1, 2, 3, 7, 20];
        for a in values {
            for b in values {
                for c in values {
                    for d in values {
                        let free = [a, b, c, d];
                        for parts in 1..=4 {
                            assert_eq!(
                                placeable(free.to_vec(), parts),
                                by_search(&free, parts),
                                "{free:?} {parts}"
                            );
                        }
                    }
                }
            }
        }
    }
}
