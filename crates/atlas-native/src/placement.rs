// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

use serde::{Deserialize, Serialize};

use crate::checksum;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailureDomain {
    pub zone: String,
    pub rack: String,
    pub host: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub failure_domain: FailureDomain,
    pub free_bytes: u64,
    pub healthy: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementPolicy {
    pub replicas: usize,
    pub require_distinct_hosts: bool,
    pub prefer_distinct_racks: bool,
}

impl Default for PlacementPolicy {
    fn default() -> Self {
        Self {
            replicas: 3,
            require_distinct_hosts: true,
            prefer_distinct_racks: true,
        }
    }
}

fn eligible(nodes: &[Node], bytes: u64) -> impl Iterator<Item = &Node> {
    nodes
        .iter()
        .filter(move |n| n.healthy && n.free_bytes >= bytes)
}

/// Picks nodes in order of `free_bytes` (most first, then by id), so equal nodes are always
/// picked in the same order.
pub fn select_replicas(nodes: &[Node], bytes: u64, policy: PlacementPolicy) -> Vec<String> {
    let mut candidates: Vec<&Node> = eligible(nodes, bytes).collect();
    candidates.sort_by(|a, b| {
        b.free_bytes
            .cmp(&a.free_bytes)
            .then_with(|| a.id.cmp(&b.id))
    });
    choose(candidates, policy)
}

/// Like [`select_replicas`], with an order that depends on `key`: weighted rendezvous hashing,
/// so that over many keys each node comes first in proportion to its `free_bytes`. The same key
/// and nodes give the same order, and adding a node leaves the others in their relative order.
pub fn select_replicas_spread(
    nodes: &[Node],
    bytes: u64,
    policy: PlacementPolicy,
    key: &[u8],
) -> Vec<String> {
    let mut candidates: Vec<(f64, &Node)> = eligible(nodes, bytes)
        .map(|n| (rendezvous_score(key, n), n))
        .collect();
    candidates.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.id.cmp(&b.1.id)));
    choose(candidates.into_iter().map(|(_, n)| n).collect(), policy)
}

/// Lower comes first: an exponential variate with rate `free_bytes`, drawn from a hash of the key
/// and the node id.
fn rendezvous_score(key: &[u8], node: &Node) -> f64 {
    let mut input = Vec::with_capacity(key.len() + node.id.len() + 8);
    input.extend_from_slice(&(key.len() as u64).to_le_bytes());
    input.extend_from_slice(key);
    input.extend_from_slice(node.id.as_bytes());
    let mut head = [0u8; 8];
    head.copy_from_slice(&checksum::sha256(&input)[..8]);
    // 53 bits, shifted into (0, 1] so that the logarithm is finite.
    let unit = ((u64::from_le_bytes(head) >> 11) + 1) as f64 / (1u64 << 53) as f64;
    -unit.ln() / node.free_bytes.max(1) as f64
}

/// Takes up to `policy.replicas` of `candidates`, which are in preference order, keeping to the
/// policy's host and rack rules.
fn choose(candidates: Vec<&Node>, policy: PlacementPolicy) -> Vec<String> {
    let mut out = Vec::new();
    let mut hosts = std::collections::BTreeSet::new();
    let mut racks = std::collections::BTreeSet::new();

    // First pass maximizes rack diversity.
    if policy.prefer_distinct_racks {
        for n in &candidates {
            if out.len() == policy.replicas {
                break;
            }
            if policy.require_distinct_hosts && hosts.contains(&n.failure_domain.host) {
                continue;
            }
            if racks.contains(&n.failure_domain.rack) {
                continue;
            }
            out.push(n.id.clone());
            hosts.insert(n.failure_domain.host.clone());
            racks.insert(n.failure_domain.rack.clone());
        }
    }

    // Second pass fills remaining replicas while still respecting host diversity.
    for n in candidates {
        if out.len() == policy.replicas {
            break;
        }
        if out.iter().any(|id| id == &n.id) {
            continue;
        }
        if policy.require_distinct_hosts && hosts.contains(&n.failure_domain.host) {
            continue;
        }
        out.push(n.id.clone());
        hosts.insert(n.failure_domain.host.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn node(id: &str, rack: &str, host: &str, free: u64) -> Node {
        Node {
            id: id.into(),
            failure_domain: FailureDomain {
                zone: "z".into(),
                rack: rack.into(),
                host: host.into(),
            },
            free_bytes: free,
            healthy: true,
        }
    }

    fn equal(n: usize) -> Vec<Node> {
        (0..n)
            .map(|i| {
                node(
                    &format!("n{i}"),
                    &format!("r{i}"),
                    &format!("h{i}"),
                    1 << 40,
                )
            })
            .collect()
    }

    fn policy(replicas: usize) -> PlacementPolicy {
        PlacementPolicy {
            replicas,
            ..PlacementPolicy::default()
        }
    }

    /// How often each node is among the picks of `keys` placements.
    fn counts(nodes: &[Node], replicas: usize, keys: u32) -> BTreeMap<String, u32> {
        let mut out = BTreeMap::new();
        for k in 0..keys {
            for id in select_replicas_spread(nodes, 1, policy(replicas), &k.to_le_bytes()) {
                *out.entry(id).or_insert(0) += 1;
            }
        }
        out
    }

    #[test]
    fn equal_nodes_share_evenly() {
        // 5000 keys of 3 replicas over 5 nodes: 3000 each.
        let got = counts(&equal(5), 3, 5000);
        assert_eq!(got.len(), 5, "{got:?}");
        assert!(got.values().all(|c| (2850..=3150).contains(c)), "{got:?}");
    }

    #[test]
    fn first_choice_follows_free_bytes() {
        let nodes = [
            node("small", "r1", "h1", 1 << 40),
            node("large", "r2", "h2", 3 << 40),
        ];
        // A quarter and three quarters of 8000.
        let got = counts(&nodes, 1, 8000);
        assert!((1800..=2200).contains(&got["small"]), "{got:?}");
        assert!((5800..=6200).contains(&got["large"]), "{got:?}");
    }

    #[test]
    fn a_key_orders_the_same_way_and_a_new_node_moves_no_other() {
        let before = equal(5);
        let mut after = before.clone();
        after.push(node("n9", "r9", "h9", 1 << 40));
        for k in 0..200u32 {
            let key = k.to_le_bytes();
            let order = select_replicas_spread(&before, 1, policy(5), &key);
            assert_eq!(order, select_replicas_spread(&before, 1, policy(5), &key));
            let mut grown = select_replicas_spread(&after, 1, policy(6), &key);
            grown.retain(|id| id != "n9");
            assert_eq!(grown, order);
        }
    }

    #[test]
    fn host_and_rack_rules_still_hold() {
        // Two hosts in each of three racks, two nodes on each host.
        let nodes: Vec<Node> = (0..12)
            .map(|i| {
                node(
                    &format!("n{i}"),
                    &format!("r{}", i / 4),
                    &format!("h{}", i / 2),
                    1 << 40,
                )
            })
            .collect();
        let find = |id: &String| nodes.iter().find(|n| n.id == *id).unwrap();
        for k in 0..500u32 {
            let got = select_replicas_spread(&nodes, 1, policy(3), &k.to_le_bytes());
            let mut racks: Vec<&str> = got
                .iter()
                .map(|i| find(i).failure_domain.rack.as_str())
                .collect();
            racks.sort_unstable();
            racks.dedup();
            assert_eq!((got.len(), racks.len()), (3, 3), "{got:?}");
        }
        assert_eq!(counts(&nodes, 3, 500).len(), 12);
    }

    #[test]
    fn unhealthy_and_too_small_nodes_are_left_out() {
        let mut nodes = equal(4);
        nodes[0].healthy = false;
        nodes[1].free_bytes = 10;
        for k in 0..100u32 {
            let mut got = select_replicas_spread(&nodes, 11, policy(4), &k.to_le_bytes());
            got.sort();
            assert_eq!(got, ["n2", "n3"]);
        }
    }
}
