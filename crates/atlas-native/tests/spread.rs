// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Spread placement (`metadata.spread_placement`, `docs/NATIVE_METADATA.md`): new data goes to
//! every eligible node, and without it equal nodes are always picked in id order.

use std::path::Path;

use atlas_native::{EngineConfig, FailureDomain, NativeEngine, Node};

const CELL: usize = 4096;
const CELLS: usize = 200;

fn nodes(n: usize) -> Vec<Node> {
    (1..=n)
        .map(|i| Node {
            id: format!("n{i}"),
            failure_domain: FailureDomain {
                zone: "z1".into(),
                rack: format!("r{i}"),
                host: format!("h{i}"),
            },
            free_bytes: 1 << 30,
            healthy: true,
        })
        .collect()
}

fn open(root: &Path, n: usize, spread: bool) -> NativeEngine {
    let mut c = EngineConfig::new(root);
    c.extent_bytes = CELL;
    c.spread_placement = spread;
    NativeEngine::open(c, nodes(n)).unwrap()
}

fn data(seed: u8) -> Vec<u8> {
    (0..CELLS * CELL).map(|i| (i / CELL) as u8 ^ seed).collect()
}

/// Cells stored on each of nodes `1..=n`.
fn cells(e: &NativeEngine, n: usize) -> Vec<u64> {
    (1..=n)
        .map(|i| e.device_len(&format!("n{i}")).unwrap() / CELL as u64)
        .collect()
}

#[test]
fn without_it_only_as_many_nodes_as_replicas_get_data() {
    let td = tempfile::tempdir().unwrap();
    let e = open(td.path(), 5, false);
    let v = e.create_volume("v", (CELLS * CELL) as u64).unwrap();
    e.write(&v, 0, &data(1)).unwrap();
    assert_eq!(cells(&e, 5), [200, 200, 200, 0, 0]);
}

#[test]
fn every_node_gets_a_share_in_three_copies() {
    let td = tempfile::tempdir().unwrap();
    let e = open(td.path(), 5, true);
    let v = e.create_volume("v", (CELLS * CELL) as u64).unwrap();
    e.write(&v, 0, &data(1)).unwrap();
    let got = cells(&e, 5);
    // Three copies of every cell; an even share is 120 a node.
    assert_eq!(got.iter().sum::<u64>(), 3 * CELLS as u64, "{got:?}");
    assert!(got.iter().all(|c| (80..=160).contains(c)), "{got:?}");
    assert_eq!(e.read(&v, 0, CELLS * CELL).unwrap(), data(1));
    let st = e.repair_once().unwrap();
    assert_eq!((st.replicas_repaired, st.unrecoverable), (0, 0));
}

#[test]
fn an_added_node_receives_new_data_and_old_data_stays() {
    let td = tempfile::tempdir().unwrap();
    let (v, before) = {
        let e = open(td.path(), 3, true);
        let v = e.create_volume("v", (2 * CELLS * CELL) as u64).unwrap();
        e.write(&v, 0, &data(1)).unwrap();
        (v, cells(&e, 3))
    };
    assert_eq!(before, [200, 200, 200]);
    let e = open(td.path(), 4, true);
    assert_eq!(cells(&e, 4), [200, 200, 200, 0]);
    e.write(&v, (CELLS * CELL) as u64, &data(2)).unwrap();
    let got = cells(&e, 4);
    // An even share of the new data is 150 a node.
    assert!((110..=190).contains(&got[3]), "{got:?}");
    assert_eq!(got.iter().sum::<u64>(), 6 * CELLS as u64, "{got:?}");
    assert_eq!(e.read(&v, 0, CELLS * CELL).unwrap(), data(1));
    assert_eq!(
        e.read(&v, (CELLS * CELL) as u64, CELLS * CELL).unwrap(),
        data(2)
    );
}
