// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Drain and rebalance (`metadata.drain_nodes`, `metadata.rebalance_threshold_percent`,
//! `docs/NATIVE_METADATA.md`): stored parts move off a draining node and from fuller nodes to
//! emptier ones, without ever losing a copy.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant},
};

use atlas_native::{
    ec::EcScheme,
    metadata::Catalog,
    rebuild::{RebuildConfig, Rebuilder},
    BlockStore, DataNodeServer, DeltaConfig, EngineConfig, FailureDomain, MetaBackend,
    NativeEngine, NativeError, Node, RaftConfig, RaftServer, RemoteDevice,
};

const GRID: usize = 4096;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_millis(200);

fn node(i: usize) -> Node {
    Node {
        id: format!("n{i}"),
        failure_domain: FailureDomain {
            zone: "z1".into(),
            rack: format!("r{i}"),
            host: format!("h{i}"),
        },
        free_bytes: 1 << 30,
        healthy: true,
    }
}

fn config(root: &Path, replicas: usize) -> EngineConfig {
    let mut c = EngineConfig::new(root);
    c.extent_bytes = GRID;
    c.placement.replicas = replicas;
    c.node_retry_after = RETRY;
    c
}

fn drain(mut c: EngineConfig, nodes: &[&str]) -> EngineConfig {
    c.drain_nodes = nodes.iter().map(|n| n.to_string()).collect();
    c
}

fn balance(mut c: EngineConfig, percent: u32) -> EngineConfig {
    c.rebalance_threshold_percent = Some(percent);
    c
}

struct DataNodes {
    root: PathBuf,
    specs: Vec<Node>,
    servers: Vec<Option<DataNodeServer>>,
    addrs: Vec<SocketAddr>,
}

impl DataNodes {
    fn start(root: &Path, n: usize) -> Self {
        Self::with(root, (1..=n).map(node).collect())
    }

    fn with(root: &Path, specs: Vec<Node>) -> Self {
        let servers: Vec<DataNodeServer> = (1..=specs.len())
            .map(|i| {
                let l = TcpListener::bind("127.0.0.1:0").unwrap();
                DataNodeServer::start(format!("n{i}"), root.join(format!("dn{i}")), l).unwrap()
            })
            .collect();
        let addrs = servers.iter().map(DataNodeServer::local_addr).collect();
        Self {
            root: root.to_path_buf(),
            specs,
            servers: servers.into_iter().map(Some).collect(),
            addrs,
        }
    }

    fn stores(&self) -> Vec<(Node, Arc<dyn BlockStore>)> {
        self.specs
            .iter()
            .zip(&self.addrs)
            .map(|(spec, a)| {
                (
                    spec.clone(),
                    Arc::new(RemoteDevice::new(*a, IO_TIMEOUT)) as Arc<dyn BlockStore>,
                )
            })
            .collect()
    }

    fn engine(&self, c: EngineConfig) -> NativeEngine {
        NativeEngine::open_with(c, self.stores(), MetaBackend::Local).unwrap()
    }

    /// Stops data node `i` (1-based).
    fn stop(&mut self, i: usize) {
        if let Some(mut s) = self.servers[i - 1].take() {
            s.shutdown();
        }
    }

    fn restart(&mut self, i: usize) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let l = loop {
            match TcpListener::bind(self.addrs[i - 1]) {
                Ok(l) => break l,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(50)),
                Err(e) => panic!("rebind n{i}: {e}"),
            }
        };
        let s =
            DataNodeServer::start(format!("n{i}"), self.root.join(format!("dn{i}")), l).unwrap();
        self.servers[i - 1] = Some(s);
        // Past the back-off window.
        thread::sleep(RETRY + Duration::from_millis(100));
    }
}

fn controller() -> Rebuilder {
    Rebuilder::new(RebuildConfig {
        delay: Duration::from_secs(3600),
        rebuild_bytes_per_sec: 0,
        scrub_interval: Duration::ZERO,
        scrub_bytes_per_sec: 0,
    })
}

/// Steps a new controller until it has nothing left to do.
fn settle(e: &NativeEngine) -> Rebuilder {
    let mut r = controller();
    let stop = AtomicBool::new(false);
    let mut steps = 0;
    while r.step(e, &stop).unwrap() {
        steps += 1;
        assert!(steps < 100, "{:?}", r.status());
    }
    r
}

/// Parts of referenced extents on each node.
fn held(c: &Catalog) -> BTreeMap<String, usize> {
    let mut held = BTreeMap::new();
    for m in c.extents.values().filter(|m| m.refs > 0 && !m.tombstoned) {
        for r in &m.extent.replicas {
            *held.entry(r.node_id.clone()).or_default() += 1;
        }
    }
    held
}

/// Every referenced extent has `parts` parts, each on a node of its own.
fn assert_whole(c: &Catalog, parts: usize) {
    for m in c.extents.values().filter(|m| m.refs > 0 && !m.tombstoned) {
        let nodes: BTreeSet<&str> = m
            .extent
            .replicas
            .iter()
            .map(|r| r.node_id.as_str())
            .collect();
        assert_eq!(
            (m.extent.replicas.len(), nodes.len()),
            (parts, parts),
            "{:?}",
            m.extent
        );
    }
}

/// `n` extents of distinct content in a new volume.
fn fill(e: &NativeEngine, n: usize) -> (String, Vec<u8>) {
    let data: Vec<u8> = (0..n * GRID).map(|i| (i / GRID + i % 251) as u8).collect();
    let v = e.create_volume("v", data.len() as u64).unwrap();
    e.write(&v, 0, &data).unwrap();
    (v, data)
}

/// The volume reads back with any one of the nodes down.
fn assert_survives_any_node(e: &NativeEngine, dn: &mut DataNodes, v: &str, want: &[u8]) {
    for i in 1..=dn.specs.len() {
        dn.stop(i);
        assert_eq!(e.read(v, 0, want.len()).unwrap(), want, "n{i} down");
        dn.restart(i);
    }
}

#[test]
fn draining_a_node_moves_everything_off_it() {
    let td = tempfile::tempdir().unwrap();
    let mut dn = DataNodes::start(td.path(), 4);
    let root = td.path().join("meta");
    let (v, data) = fill(&dn.engine(config(&root, 3)), 100);

    let e = dn.engine(drain(config(&root, 3), &["n1"]));
    assert_eq!(held(&e.catalog_copy().unwrap())["n1"], 100);
    let plan = e
        .plan_moves(&BTreeSet::new(), &BTreeSet::new(), 1000)
        .unwrap();
    assert_eq!(plan.moves.len(), 100);
    assert_eq!(plan.draining.len(), 1);
    assert_eq!(
        (plan.draining[0].extents, plan.draining[0].blocked),
        (100, 0)
    );

    let r = settle(&e);
    assert_eq!(r.status().moved_parts, 100, "{:?}", r.status());
    assert_eq!(r.status().moved_bytes, (100 * GRID) as u64);
    assert_eq!(r.status().draining[0].node_id, "n1");
    assert_eq!(r.status().draining[0].extents, 0);
    let c = e.catalog_copy().unwrap();
    assert_eq!(held(&c).get("n1"), None);
    assert_whole(&c, 3);
    assert_eq!(e.read(&v, 0, data.len()).unwrap(), data);
    // Nothing needs the node now.
    dn.stop(1);
    dn.stop(2);
    dn.stop(3);
    assert_eq!(e.read(&v, 0, data.len()).unwrap(), data);
}

#[test]
fn a_drain_with_nowhere_to_go_keeps_every_copy() {
    let td = tempfile::tempdir().unwrap();
    let dn = DataNodes::start(td.path(), 3);
    let root = td.path().join("meta");
    let (v, data) = fill(&dn.engine(config(&root, 3)), 10);

    let e = dn.engine(drain(config(&root, 3), &["n1"]));
    let r = settle(&e);
    assert_eq!(r.status().moved_parts, 0);
    assert_eq!(
        (
            r.status().draining[0].extents,
            r.status().draining[0].blocked
        ),
        (10, 10)
    );
    // Writes still have somewhere to put every copy.
    e.write(&v, 0, &[9; GRID]).unwrap();
    assert_whole(&e.catalog_copy().unwrap(), 3);
    assert_eq!(e.read(&v, GRID as u64, GRID).unwrap(), data[GRID..2 * GRID]);
}

#[test]
fn a_draining_node_takes_new_data_only_when_the_others_cannot() {
    let td = tempfile::tempdir().unwrap();
    let mut dn = DataNodes::start(td.path(), 4);
    let e = dn.engine(drain(config(&td.path().join("meta"), 3), &["n1"]));
    let v = e.create_volume("v", 2 * GRID as u64).unwrap();
    e.write(&v, 0, &[1; GRID]).unwrap();
    assert_eq!(e.device_len("n1").unwrap(), 0);
    assert!(e.node_status().iter().all(|n| n.draining == (n.id == "n1")));

    dn.stop(2);
    e.write(&v, GRID as u64, &[2; GRID]).unwrap();
    assert_eq!(e.device_len("n1").unwrap(), GRID as u64);
    assert_whole(&e.catalog_copy().unwrap(), 3);

    // And what it took then moves off it later.
    dn.restart(2);
    settle(&e);
    let c = e.catalog_copy().unwrap();
    assert_eq!(held(&c).get("n1"), None);
    assert_whole(&c, 3);
}

#[test]
fn overwritten_extents_count_until_they_are_reclaimed() {
    let td = tempfile::tempdir().unwrap();
    let dn = DataNodes::start(td.path(), 4);
    let root = td.path().join("meta");
    let (v, _) = fill(&dn.engine(config(&root, 3)), 10);
    let e = dn.engine(drain(config(&root, 3), &["n1"]));
    e.write(&v, 0, &vec![8; 10 * GRID]).unwrap();
    // The old extents are still on the node; the new ones never went there.
    assert_eq!(settle(&e).status().draining[0].extents, 10);
    e.gc_once().unwrap();
    let r = settle(&e);
    assert_eq!(r.status().draining[0].extents, 0, "{:?}", r.status());
}

#[test]
fn nothing_moves_unless_asked_for() {
    let td = tempfile::tempdir().unwrap();
    let dn = DataNodes::start(td.path(), 4);
    let e = dn.engine(config(&td.path().join("meta"), 2));
    fill(&e, 20);
    assert!(!e.moves_configured());
    let before = held(&e.catalog_copy().unwrap());
    let r = settle(&e);
    assert_eq!(r.status().moved_parts, 0);
    assert!(r.status().draining.is_empty());
    assert_eq!(held(&e.catalog_copy().unwrap()), before);
}

#[test]
fn rebalancing_evens_the_nodes_and_then_stops() {
    let td = tempfile::tempdir().unwrap();
    let mut dn = DataNodes::start(td.path(), 4);
    let root = td.path().join("meta");
    let (v, data) = fill(&dn.engine(config(&root, 2)), 100);

    let e = dn.engine(balance(config(&root, 2), 5));
    let before = held(&e.catalog_copy().unwrap());
    assert_eq!((before["n1"], before["n2"]), (100, 100), "{before:?}");
    let r = settle(&e);
    let c = e.catalog_copy().unwrap();
    let after = held(&c);
    for i in 1..=4 {
        let parts = after[&format!("n{i}")];
        assert!((48..=52).contains(&parts), "{after:?}");
    }
    // No part moved that did not have to.
    assert!(r.status().moved_parts <= 100, "{:?}", r.status());
    assert_whole(&c, 2);
    assert_eq!(settle(&e).status().moved_parts, 0);
    assert_survives_any_node(&e, &mut dn, &v, &data);
}

#[test]
fn rebalancing_follows_free_bytes() {
    let td = tempfile::tempdir().unwrap();
    let mut specs: Vec<Node> = (1..=3).map(node).collect();
    specs[2].free_bytes *= 2;
    let dn = DataNodes::with(td.path(), specs);
    let root = td.path().join("meta");
    fill(&dn.engine(config(&root, 1)), 100);

    let e = dn.engine(balance(config(&root, 1), 5));
    assert_eq!(held(&e.catalog_copy().unwrap())["n3"], 100);
    settle(&e);
    let after = held(&e.catalog_copy().unwrap());
    assert!((24..=26).contains(&after["n1"]), "{after:?}");
    assert!((24..=26).contains(&after["n2"]), "{after:?}");
    assert!((48..=52).contains(&after["n3"]), "{after:?}");
}

#[test]
fn rebalancing_keeps_copies_on_different_racks() {
    // The data starts on n1 and n2. In the second layout the first node with room, n3, shares
    // n2's rack, so taking n1's parts to it would leave both copies on one rack.
    for racks in [["a", "a", "b", "b"], ["a", "b", "b", "a"]] {
        let td = tempfile::tempdir().unwrap();
        let mut specs: Vec<Node> = (1..=4).map(node).collect();
        for (s, rack) in specs.iter_mut().zip(racks) {
            s.failure_domain.rack = rack.into();
        }
        let dn = DataNodes::with(td.path(), specs);
        let root = td.path().join("meta");
        fill(&dn.engine(config(&root, 2)), 100);

        let e = dn.engine(balance(config(&root, 2), 5));
        settle(&e);
        let c = e.catalog_copy().unwrap();
        for m in c.extents.values() {
            let on: BTreeSet<&str> = m
                .extent
                .replicas
                .iter()
                .map(|r| {
                    let n: usize = r.node_id[1..].parse().unwrap();
                    racks[n - 1]
                })
                .collect();
            assert_eq!(on.len(), 2, "{racks:?} {:?}", m.extent);
        }
        let after = held(&c);
        assert!(
            after.values().all(|p| (48..=52).contains(p)),
            "{racks:?} {after:?}"
        );
    }
}

#[test]
fn rebalancing_waits_while_a_node_is_not_answering() {
    let td = tempfile::tempdir().unwrap();
    let mut dn = DataNodes::start(td.path(), 4);
    let root = td.path().join("meta");
    fill(&dn.engine(config(&root, 2)), 20);

    let e = dn.engine(balance(config(&root, 2), 5));
    dn.stop(4);
    e.probe_nodes();
    // Also once the back-off window has passed with no answer since.
    thread::sleep(RETRY + Duration::from_millis(100));
    let plan = e
        .plan_moves(&BTreeSet::new(), &BTreeSet::new(), 100)
        .unwrap();
    assert!(plan.moves.is_empty(), "{plan:?}");
    dn.restart(4);
    e.probe_nodes();
    let plan = e
        .plan_moves(&BTreeSet::new(), &BTreeSet::new(), 100)
        .unwrap();
    assert!(!plan.moves.is_empty());
}

#[test]
fn a_move_that_the_extent_has_outrun_changes_nothing() {
    let td = tempfile::tempdir().unwrap();
    let dn = DataNodes::start(td.path(), 4);
    let root = td.path().join("meta");
    fill(&dn.engine(config(&root, 3)), 1);
    let e = dn.engine(drain(config(&root, 3), &["n1"]));
    let plan = e.plan_moves(&BTreeSet::new(), &BTreeSet::new(), 1).unwrap();
    let mv = plan.moves[0].clone();
    assert_eq!(e.move_part(&mv).unwrap().replicas_repaired, 1);
    let before = serde_json::to_value(e.catalog_copy().unwrap().extents.values().next()).unwrap();
    // The part is no longer where the move says.
    let again = e.move_part(&mv).unwrap();
    assert_eq!((again.replicas_repaired, again.deferred), (0, 1));
    let after = serde_json::to_value(e.catalog_copy().unwrap().extents.values().next()).unwrap();
    assert_eq!(before, after);
}

#[test]
fn a_target_that_stops_answering_defers_the_move() {
    let td = tempfile::tempdir().unwrap();
    let mut dn = DataNodes::start(td.path(), 4);
    let root = td.path().join("meta");
    let (v, data) = fill(&dn.engine(config(&root, 3)), 1);
    let e = dn.engine(drain(config(&root, 3), &["n1"]));
    let plan = e.plan_moves(&BTreeSet::new(), &BTreeSet::new(), 1).unwrap();
    dn.stop(4);
    let st = e.move_part(&plan.moves[0]).unwrap();
    assert_eq!((st.replicas_repaired, st.deferred), (0, 1));
    assert_eq!(held(&e.catalog_copy().unwrap())["n1"], 1);
    assert_eq!(e.read(&v, 0, data.len()).unwrap(), data);
}

#[test]
fn shards_of_erasure_coded_extents_move_too() {
    let td = tempfile::tempdir().unwrap();
    let mut dn = DataNodes::start(td.path(), 4);
    let root = td.path().join("meta");
    let ec = |mut c: EngineConfig| {
        c.erasure = Some(EcScheme { data: 2, parity: 1 });
        c.erasure_min_bytes = GRID;
        c
    };
    let (v, data) = fill(&dn.engine(ec(config(&root, 3))), 20);

    let e = dn.engine(drain(ec(config(&root, 3)), &["n1"]));
    assert_eq!(held(&e.catalog_copy().unwrap())["n1"], 20);
    settle(&e);
    let c = e.catalog_copy().unwrap();
    assert_eq!(held(&c).get("n1"), None);
    assert_whole(&c, 3);
    dn.stop(1);
    dn.stop(2);
    assert_eq!(e.read(&v, 0, data.len()).unwrap(), data);
}

#[test]
fn deltas_move_with_their_extents() {
    let td = tempfile::tempdir().unwrap();
    let mut dn = DataNodes::start(td.path(), 4);
    let root = td.path().join("meta");
    let delta = |mut c: EngineConfig| {
        c.delta_writes = DeltaConfig {
            enabled: true,
            max_bytes: 1024,
            ..DeltaConfig::default()
        };
        c
    };
    let (v, mut data) = {
        let e = dn.engine(delta(config(&root, 3)));
        let (v, data) = fill(&e, 5);
        e.write(&v, 8, &[200; 8]).unwrap();
        (v, data)
    };
    data[8..16].fill(200);

    let e = dn.engine(drain(delta(config(&root, 3)), &["n1"]));
    assert!(e
        .catalog_copy()
        .unwrap()
        .extents
        .values()
        .any(|m| m.extent.delta));
    settle(&e);
    let c = e.catalog_copy().unwrap();
    assert_eq!(held(&c).get("n1"), None);
    assert_whole(&c, 3);
    e.check_delta_invariants().unwrap();
    dn.stop(1);
    assert_eq!(e.read(&v, 0, data.len()).unwrap(), data);
}

#[test]
fn writes_made_while_draining_are_kept() {
    let td = tempfile::tempdir().unwrap();
    let mut dn = DataNodes::start(td.path(), 4);
    let root = td.path().join("meta");
    let (v, mut data) = fill(&dn.engine(config(&root, 3)), 200);
    let e = Arc::new(dn.engine(drain(config(&root, 3), &["n1"])));
    let done = Arc::new(AtomicBool::new(false));
    let writer = {
        let (e, v, done) = (e.clone(), v.clone(), done.clone());
        thread::spawn(move || {
            let mut written = Vec::new();
            for k in 0..400usize {
                let cell = (k * 73) % 200;
                let bytes = vec![(k % 251) as u8; GRID];
                e.write(&v, (cell * GRID) as u64, &bytes).unwrap();
                written.push((cell, bytes));
                e.gc_once().unwrap();
            }
            done.store(true, Ordering::SeqCst);
            written
        })
    };
    let mut r = controller();
    let stop = AtomicBool::new(false);
    while !done.load(Ordering::SeqCst) {
        r.step(&e, &stop).unwrap();
    }
    for (cell, bytes) in writer.join().unwrap() {
        data[cell * GRID..(cell + 1) * GRID].copy_from_slice(&bytes);
    }
    e.gc_once().unwrap();
    // Extents the controller found stuck are left for a while; a new one tries them at once.
    let r = settle(&e);
    assert_eq!(r.status().draining[0].extents, 0, "{:?}", r.status());
    let c = e.catalog_copy().unwrap();
    assert_whole(&c, 3);
    assert_eq!(e.read(&v, 0, data.len()).unwrap(), data);
    assert_survives_any_node(&e, &mut dn, &v, &data);
}

#[test]
fn moves_commit_through_raft() {
    let td = tempfile::tempdir().unwrap();
    let dn = DataNodes::start(td.path(), 4);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let rcfg = RaftConfig::new("m1", Vec::new(), td.path().join("raft"));
    let peers = BTreeMap::<String, SocketAddr>::new();
    let tick = Duration::from_millis(50);
    let raft = Arc::new(RaftServer::start(rcfg, listener, peers, tick).unwrap());
    let deadline = Instant::now() + Duration::from_secs(30);
    while raft.leader_term().unwrap().is_none() {
        assert!(Instant::now() < deadline, "no leader");
        thread::sleep(Duration::from_millis(10));
    }
    let e = NativeEngine::open_with(
        balance(config(&td.path().join("engine"), 1), 5),
        dn.stores(),
        MetaBackend::Raft {
            server: raft,
            timeout: Duration::from_secs(5),
        },
    )
    .unwrap();
    let (v, data) = fill(&e, 40);
    // With one copy and equal nodes, the first node took everything.
    assert_eq!(held(&e.catalog_copy().unwrap())["n1"], 40);
    settle(&e);
    let after = held(&e.catalog_copy().unwrap());
    assert!(
        after.len() == 4 && after.values().all(|p| *p == 10),
        "{after:?}"
    );
    assert_eq!(e.read(&v, 0, data.len()).unwrap(), data);
}

#[test]
fn the_settings_are_checked() {
    let td = tempfile::tempdir().unwrap();
    let nodes: Vec<Node> = (1..=3).map(node).collect();
    for (i, c) in [
        drain(config(&td.path().join("a"), 3), &["n9"]),
        balance(config(&td.path().join("b"), 3), 0),
        balance(config(&td.path().join("c"), 3), 101),
    ]
    .into_iter()
    .enumerate()
    {
        let r = NativeEngine::open(c, nodes.clone());
        assert!(matches!(r, Err(NativeError::Invalid(_))), "{i}");
    }
    NativeEngine::open(
        balance(drain(config(&td.path().join("d"), 3), &["n1"]), 100),
        nodes,
    )
    .unwrap();
}
