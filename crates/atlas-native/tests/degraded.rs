// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Degraded writes (`metadata.min_replicas`, `docs/NATIVE_METADATA.md`): writes carry on with a
//! data node down, the missing copies are added later, and the log replays both.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::{atomic::AtomicBool, Arc},
    thread,
    time::{Duration, Instant},
};

use atlas_native::{
    metadata::Catalog,
    raft::{CAPABILITIES, CAP_DEGRADED_WRITES, CAP_DELTA},
    rebuild::{RebuildConfig, Rebuilder},
    BlockStore, DataNodeServer, DeltaConfig, EngineConfig, FailureDomain, MetaBackend,
    NativeEngine, NativeError, Node, RaftConfig, RaftError, RaftServer, RemoteDevice,
};

const GRID: usize = 4096;
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_millis(200);
const TICK: Duration = Duration::from_millis(10);
/// With much shorter ticks an fsync on a busy disk outlasts an election timeout.
const RAFT_TICK: Duration = Duration::from_millis(50);
const WAIT: Duration = Duration::from_secs(30);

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

fn config(root: &Path, min: Option<usize>) -> EngineConfig {
    let mut c = EngineConfig::new(root);
    c.extent_bytes = GRID;
    c.min_replicas = min;
    c.node_retry_after = RETRY;
    c
}

struct DataNodes {
    root: PathBuf,
    servers: Vec<Option<DataNodeServer>>,
    addrs: Vec<SocketAddr>,
}

impl DataNodes {
    fn start(root: &Path, n: usize) -> Self {
        let servers: Vec<DataNodeServer> = (1..=n)
            .map(|i| {
                let l = TcpListener::bind("127.0.0.1:0").unwrap();
                DataNodeServer::start(format!("n{i}"), root.join(format!("dn{i}")), l).unwrap()
            })
            .collect();
        let addrs = servers.iter().map(DataNodeServer::local_addr).collect();
        Self {
            root: root.to_path_buf(),
            servers: servers.into_iter().map(Some).collect(),
            addrs,
        }
    }

    fn stores(&self) -> Vec<(Node, Arc<dyn BlockStore>)> {
        self.addrs
            .iter()
            .enumerate()
            .map(|(i, a)| {
                (
                    node(i + 1),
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

/// Extents lacking copies.
fn short(e: &NativeEngine) -> usize {
    e.degraded_extents(&BTreeSet::new())
        .unwrap()
        .iter()
        .filter(|d| d.short > 0)
        .count()
}

fn insufficient(r: Result<(), NativeError>) -> (usize, usize) {
    match r {
        Err(NativeError::InsufficientReplicas { needed, found }) => (needed, found),
        other => panic!("expected too few replicas, got {other:?}"),
    }
}

#[test]
fn without_it_a_write_needs_every_copy() {
    let td = tempfile::tempdir().unwrap();
    let mut dn = DataNodes::start(td.path(), 3);
    let e = dn.engine(config(&td.path().join("meta"), None));
    let v = e.create_volume("v", GRID as u64).unwrap();
    dn.stop(2);
    assert_eq!(insufficient(e.write(&v, 0, &[1; GRID])), (3, 2));
    assert!(!e.degraded_writes_allowed().unwrap());
}

#[test]
fn writes_carry_on_with_a_node_down_and_get_their_copy_back() {
    let td = tempfile::tempdir().unwrap();
    let mut dn = DataNodes::start(td.path(), 3);
    let e = dn.engine(config(&td.path().join("meta"), Some(2)));
    let v = e.create_volume("v", 3 * GRID as u64).unwrap();
    e.write(&v, 0, &[1; GRID]).unwrap();
    assert_eq!(short(&e), 0);

    dn.stop(2);
    e.write(&v, GRID as u64, &[2; GRID]).unwrap();
    // An overwrite of part of an extent, too.
    e.write(&v, 8, &[3; 8]).unwrap();
    assert_eq!(e.read(&v, GRID as u64, GRID).unwrap(), vec![2; GRID]);
    let degraded = e.degraded_extents(&BTreeSet::new()).unwrap();
    assert_eq!(degraded.len(), 2, "{degraded:?}");
    for d in &degraded {
        assert_eq!((d.short, d.lost, d.spare), (1, 0, 1), "{d:?}");
    }
    // Nowhere to put the missing copy yet.
    let st = e.repair_once().unwrap();
    assert_eq!(st.unrecoverable, 0, "{st:?}");
    assert_eq!(short(&e), 2);

    dn.restart(2);
    let st = e.repair_once().unwrap();
    assert_eq!(st.unrecoverable, 0, "{st:?}");
    assert_eq!(short(&e), 0);
    assert_eq!(e.repair_once().unwrap().replicas_repaired, 0);

    // Every extent now survives the loss of any two nodes.
    let mut want = vec![1; GRID];
    want[8..16].fill(3);
    for pair in [[1, 2], [1, 3], [2, 3]] {
        for i in pair {
            dn.stop(i);
        }
        assert_eq!(e.read(&v, 0, GRID).unwrap(), want, "{pair:?} down");
        assert_eq!(e.read(&v, GRID as u64, GRID).unwrap(), vec![2; GRID]);
        for i in pair {
            dn.restart(i);
        }
    }
}

#[test]
fn writes_fail_below_the_minimum() {
    let td = tempfile::tempdir().unwrap();
    let mut dn = DataNodes::start(td.path(), 3);
    let e = dn.engine(config(&td.path().join("meta"), Some(2)));
    let v = e.create_volume("v", GRID as u64).unwrap();
    dn.stop(2);
    dn.stop(3);
    assert_eq!(insufficient(e.write(&v, 0, &[1; GRID])), (2, 1));
}

#[test]
fn a_spare_node_still_takes_the_copy_first() {
    let td = tempfile::tempdir().unwrap();
    let mut dn = DataNodes::start(td.path(), 4);
    let e = dn.engine(config(&td.path().join("meta"), Some(2)));
    let v = e.create_volume("v", GRID as u64).unwrap();
    dn.stop(1);
    e.write(&v, 0, &[1; GRID]).unwrap();
    assert_eq!(short(&e), 0);
    assert_eq!(e.device_len("n4").unwrap(), GRID as u64);
}

#[test]
fn the_rebuild_controller_adds_missing_copies_without_the_rebuild_delay() {
    let td = tempfile::tempdir().unwrap();
    let mut dn = DataNodes::start(td.path(), 3);
    let e = dn.engine(config(&td.path().join("meta"), Some(2)));
    let v = e.create_volume("v", 100 * GRID as u64).unwrap();
    dn.stop(3);
    e.write(&v, 0, &vec![7; 100 * GRID]).unwrap();
    assert_eq!(short(&e), 100);
    dn.restart(3);

    let mut r = Rebuilder::new(RebuildConfig {
        delay: Duration::from_secs(3600),
        rebuild_bytes_per_sec: 0,
        scrub_interval: Duration::ZERO,
        scrub_bytes_per_sec: 0,
    });
    let stop = AtomicBool::new(false);
    assert!(r.step(&e, &stop).unwrap());
    assert_eq!(r.status().degraded_extents, 100);
    // More than one batch, each straight after the last.
    let mut steps = 1;
    while r.step(&e, &stop).unwrap() {
        steps += 1;
        assert!(steps < 10, "{:?}", r.status());
    }
    assert_eq!(r.status().degraded_extents, 0);
    assert_eq!(r.status().rebuilt.replicas_repaired, 100);
    assert_eq!(short(&e), 0);
}

#[test]
fn a_delta_extent_gets_its_copy_back() {
    let td = tempfile::tempdir().unwrap();
    let mut dn = DataNodes::start(td.path(), 3);
    let mut c = config(&td.path().join("meta"), Some(2));
    c.delta_writes = DeltaConfig {
        enabled: true,
        max_bytes: 1024,
        gc_grace_ms: 0,
        ..DeltaConfig::default()
    };
    let e = dn.engine(c);
    let v = e.create_volume("v", GRID as u64).unwrap();
    e.write(&v, 0, &[1; GRID]).unwrap();
    dn.stop(2);
    e.write(&v, 8, &[2; 8]).unwrap();
    assert_eq!(short(&e), 1);
    e.check_delta_invariants().unwrap();
    dn.restart(2);
    e.repair_once().unwrap();
    assert_eq!(short(&e), 0);
    e.check_delta_invariants().unwrap();
    let mut want = vec![1; GRID];
    want[8..16].fill(2);
    assert_eq!(e.read(&v, 0, GRID).unwrap(), want);
}

#[test]
fn a_reopened_engine_replays_it() {
    let td = tempfile::tempdir().unwrap();
    let mut dn = DataNodes::start(td.path(), 3);
    let mut c = config(&td.path().join("meta"), Some(2));
    // Keep the whole log, so that reopening replays it.
    c.wal_compact_after = 0;
    let (v, w) = {
        let e = dn.engine(c.clone());
        let v = e.create_volume("v", GRID as u64).unwrap();
        let w = e.create_volume("w", GRID as u64).unwrap();
        dn.stop(2);
        e.write(&v, 0, &[1; GRID]).unwrap();
        dn.restart(2);
        e.repair_once().unwrap();
        dn.stop(3);
        e.write(&w, 0, &[2; GRID]).unwrap();
        (v, w)
    };
    // The missing copy is added even when every copy is required again.
    c.min_replicas = None;
    let e = dn.engine(c);
    assert!(e.degraded_writes_allowed().unwrap());
    assert_eq!(short(&e), 1);
    assert_eq!(insufficient(e.write(&v, 0, &[3; GRID])), (3, 2));
    dn.restart(3);
    e.repair_once().unwrap();
    assert_eq!(short(&e), 0);
    assert_eq!(e.read(&v, 0, GRID).unwrap(), vec![1; GRID]);
    assert_eq!(e.read(&w, 0, GRID).unwrap(), vec![2; GRID]);
}

#[test]
fn the_minimum_is_checked() {
    let td = tempfile::tempdir().unwrap();
    for min in [0, 1, 4] {
        let r = NativeEngine::open(
            config(&td.path().join(min.to_string()), Some(min)),
            (1..=3).map(node).collect(),
        );
        assert!(matches!(r, Err(NativeError::Invalid(_))), "{min}");
    }
    for min in [2, 3] {
        NativeEngine::open(
            config(&td.path().join(min.to_string()), Some(min)),
            (1..=3).map(node).collect(),
        )
        .unwrap();
    }
}

#[derive(Clone)]
struct Meta {
    engine: Arc<NativeEngine>,
    raft: Arc<RaftServer>,
}

/// Three metadata replicas over three data nodes.
struct Cluster {
    td: tempfile::TempDir,
    data: DataNodes,
    addrs: BTreeMap<String, SocketAddr>,
    metas: BTreeMap<String, Option<Meta>>,
    /// What a replica advertises when opened, if not this build's capabilities.
    capabilities: BTreeMap<String, u64>,
}

impl Cluster {
    fn start(capabilities: BTreeMap<String, u64>) -> Self {
        let td = tempfile::tempdir().unwrap();
        let data = DataNodes::start(td.path(), 3);
        let listeners: BTreeMap<String, TcpListener> = (1..=3)
            .map(|i| (format!("m{i}"), TcpListener::bind("127.0.0.1:0").unwrap()))
            .collect();
        let mut c = Self {
            td,
            data,
            addrs: listeners
                .iter()
                .map(|(id, l)| (id.clone(), l.local_addr().unwrap()))
                .collect(),
            metas: BTreeMap::new(),
            capabilities,
        };
        for (id, l) in listeners {
            c.open(&id, l);
        }
        c
    }

    fn open(&mut self, id: &str, listener: TcpListener) {
        let peers: BTreeMap<String, SocketAddr> = self
            .addrs
            .iter()
            .filter(|(p, _)| *p != id)
            .map(|(p, a)| (p.clone(), *a))
            .collect();
        let root = self.td.path().join(id);
        let mut rcfg = RaftConfig::new(id, peers.keys().cloned().collect(), root.join("raft"));
        rcfg.capabilities = self.capabilities.get(id).copied().unwrap_or(CAPABILITIES);
        let raft = Arc::new(RaftServer::start(rcfg, listener, peers, RAFT_TICK).unwrap());
        let engine = NativeEngine::open_with(
            config(&root.join("engine"), Some(2)),
            self.data.stores(),
            MetaBackend::Raft {
                server: raft.clone(),
                timeout: Duration::from_secs(5),
            },
        )
        .unwrap();
        self.metas.insert(
            id.into(),
            Some(Meta {
                engine: Arc::new(engine),
                raft,
            }),
        );
    }

    /// Stops a metadata replica as a crash would.
    fn kill(&mut self, id: &str) {
        if let Some(m) = self.metas.insert(id.into(), None).flatten() {
            m.raft.halt();
        }
    }

    fn restart(&mut self, id: &str) {
        self.kill(id);
        let deadline = Instant::now() + WAIT;
        let listener = loop {
            match TcpListener::bind(self.addrs[id]) {
                Ok(l) => break l,
                Err(e) => assert!(Instant::now() < deadline, "rebind {id}: {e}"),
            }
            thread::sleep(Duration::from_millis(20));
        };
        self.open(id, listener);
    }

    /// Runs `op` on each live replica until one (the leader) accepts it. Too few replicas is
    /// an answer, not a reason to try again.
    fn on_leader<T>(
        &self,
        mut op: impl FnMut(&NativeEngine) -> Result<T, NativeError>,
    ) -> (String, Result<T, NativeError>) {
        let deadline = Instant::now() + WAIT;
        let mut last = String::new();
        loop {
            for (id, m) in self
                .metas
                .iter()
                .filter_map(|(id, m)| m.as_ref().map(|m| (id, m)))
            {
                match op(&m.engine) {
                    Ok(v) => return (id.clone(), Ok(v)),
                    Err(e @ NativeError::InsufficientReplicas { .. }) => {
                        return (id.clone(), Err(e))
                    }
                    Err(NativeError::Raft(
                        e @ (RaftError::NotLeader { .. }
                        | RaftError::LeadershipLost { .. }
                        | RaftError::TermChanged { .. }
                        | RaftError::Timeout { .. }
                        | RaftError::Shutdown),
                    )) => last = e.to_string(),
                    Err(e @ (NativeError::Fenced { .. } | NativeError::Unknown(_))) => {
                        last = e.to_string()
                    }
                    Err(other) => panic!("{id}: {other}"),
                }
            }
            assert!(Instant::now() < deadline, "no leader accepted: {last}");
            thread::sleep(TICK);
        }
    }

    /// Waits until a live leader has heard every metadata node.
    fn heard_every_node(&self) -> String {
        // Every replica here advertises deltas, whatever else it lacks.
        self.heard_every_node_support(CAP_DELTA)
    }

    /// Waits until a live leader has heard from every metadata node that it has `cap`.
    fn heard_every_node_support(&self, cap: u64) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            for (id, m) in &self.metas {
                // True only once every peer has answered this leader.
                if m.as_ref().is_some_and(|m| {
                    m.engine.ensure_leader().is_ok() && m.raft.peers_support(cap).unwrap()
                }) {
                    return id.clone();
                }
            }
            assert!(Instant::now() < deadline, "no leader heard every node");
            thread::sleep(TICK);
        }
    }

    /// Waits until every live replica has applied the same catalog, and returns it.
    fn converged(&self) -> Catalog {
        let deadline = Instant::now() + WAIT;
        loop {
            let seen: Vec<Catalog> = self
                .metas
                .values()
                .flatten()
                .map(|m| m.engine.catalog_copy().unwrap())
                .collect();
            let state = |c: &Catalog| {
                let mut v = serde_json::to_value(c).unwrap();
                v["applied_index"] = serde_json::Value::Null;
                v["current_term"] = serde_json::Value::Null;
                v
            };
            if seen.windows(2).all(|w| state(&w[0]) == state(&w[1])) {
                return seen[0].clone();
            }
            assert!(Instant::now() < deadline, "replicas did not converge");
            thread::sleep(TICK);
        }
    }
}

#[test]
fn a_node_that_is_down_entirely_does_not_stop_writes_after_a_leader_change() {
    let mut c = Cluster::start(BTreeMap::new());
    let leader = c.heard_every_node();
    let (_, v) = c.on_leader(|e| e.create_volume_as("v".into(), "v", 2 * GRID as u64));
    let v = v.unwrap();
    c.on_leader(|e| e.write(&v, 0, &[1; GRID])).1.unwrap();
    assert_ne!(c.converged().features & CAP_DEGRADED_WRITES, 0);

    // One machine: the metadata leader and a data node, both gone.
    c.kill(&leader);
    c.data.stop(2);
    let (next, r) = c.on_leader(|e| e.write(&v, GRID as u64, &[2; GRID]));
    r.unwrap();
    assert_ne!(next, leader);
    assert_eq!(short(&c.metas[&next].as_ref().unwrap().engine), 1);

    c.data.restart(2);
    c.restart(&leader);
    c.on_leader(|e| e.repair_once()).1.unwrap();
    c.converged();
    for m in c.metas.values().flatten() {
        assert_eq!(short(&m.engine), 0);
    }
}

#[test]
fn a_metadata_node_without_the_commands_keeps_every_copy_required() {
    let lacking = CAPABILITIES & !CAP_DEGRADED_WRITES;
    let mut c = Cluster::start(BTreeMap::from([("m3".to_string(), lacking)]));
    c.heard_every_node();
    let (_, v) = c.on_leader(|e| e.create_volume_as("v".into(), "v", GRID as u64));
    let v = v.unwrap();
    c.data.stop(2);
    let (_, r) = c.on_leader(|e| e.write(&v, 0, &[1; GRID]));
    assert_eq!(insufficient(r), (3, 2));
    assert_eq!(c.converged().features & CAP_DEGRADED_WRITES, 0);

    c.capabilities.clear();
    c.restart("m3");
    c.data.restart(2);
    // A leader goes by each replica's last answer, so until the reopened m3 has answered it
    // still refuses degraded writes.
    c.heard_every_node_support(CAP_DEGRADED_WRITES);
    c.data.stop(2);
    c.on_leader(|e| e.write(&v, 0, &[1; GRID])).1.unwrap();
    assert_ne!(c.converged().features & CAP_DEGRADED_WRITES, 0);
}
