// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! How much new data the data nodes have room for: what `statfs` reports as free.

use std::{
    collections::BTreeMap,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use super::{NativeEngine, NodeRuntime};

/// How long an answer is reused: every ask is a request to each data node.
const FRESH_FOR: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
pub(super) struct Capacity(Mutex<Option<(Instant, Option<u64>)>>);

/// What one node answered.
enum Room {
    Bytes(u64),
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
            .0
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
        // Space inside the devices' data that appends need not find on the filesystem.
        let mut ranges = self.with_catalog(|c| c.free.ranges().to_vec()).ok()?;
        ranges.extend(self.recycled());
        let mut freed = BTreeMap::<(String, usize), u64>::new();
        for r in ranges {
            *freed.entry((r.node_id, r.device_index)).or_default() += r.len;
        }
        let rooms: Vec<Room> = std::thread::scope(|s| {
            let asked: Vec<_> = self
                .nodes
                .iter()
                .map(|n| s.spawn(|| self.node_room(n, &freed)))
                .collect();
            asked
                .into_iter()
                .map(|h| h.join().unwrap_or(Room::Unknown))
                .collect()
        });
        let mut free = Vec::with_capacity(rooms.len());
        for room in rooms {
            match room {
                Room::Bytes(b) => free.push(b),
                Room::Unusable => {}
                Room::Unknown => return None,
            }
        }
        // Each byte of data takes one byte on each of `parts` nodes, `per_part` times over.
        let (parts, per_part) = match self.cfg.erasure {
            Some(scheme) => (scheme.shards(), scheme.data),
            None => (self.cfg.placement.replicas, 1),
        };
        Some(placeable(free, parts).saturating_mul(per_part as u64))
    }

    fn node_room(&self, node: &NodeRuntime, freed: &BTreeMap<(String, usize), u64>) -> Room {
        // A node backed off for being full still has the room it says it has.
        if !self.is_up(node) && !node.health.is_full() {
            return Room::Unusable;
        }
        // Devices sharing a filesystem share its room.
        let mut pools = BTreeMap::new();
        let mut inside = 0u64;
        for (i, device) in node.devices.iter().enumerate() {
            match device.space() {
                Ok(Some(space)) => {
                    pools.insert(space.pool, space.free);
                    inside += freed.get(&(node.spec.id.clone(), i)).copied().unwrap_or(0);
                }
                Ok(None) if device.failure().is_some() => {}
                Ok(None) => match device.probe() {
                    // A failed device reports no room.
                    Ok(Some(_)) => {}
                    _ => return Room::Unknown,
                },
                Err(_) => return Room::Unusable,
            }
        }
        Room::Bytes(pools.values().sum::<u64>() + inside)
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
