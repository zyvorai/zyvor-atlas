// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Appends through the engine: every record kept whole and once among concurrent writers, a
//! repeated request applied once (also after a reopen and on a new leader), and the capability
//! gate in a cluster with an older metadata node.

use std::{
    collections::BTreeMap,
    net::{SocketAddr, TcpListener},
    path::Path,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

use atlas_native::{
    engine::{Appended, NewNode},
    metadata::MetaError,
    raft::{CAP_APPEND, CAP_DELTA},
    BlockStore, DeltaConfig, EngineConfig, FailureDomain, FileDevice, MetaBackend, NativeEngine,
    NativeError, Node, NodeType, RaftConfig, RaftError, RaftServer, SetAttr, ROOT_INO,
};

const TICK: Duration = Duration::from_millis(10);
/// The node's default Raft tick: with much shorter ones, an fsync on a busy disk outlasts an
/// election timeout and no leader holds.
const RAFT_TICK: Duration = Duration::from_millis(50);
const WAIT: Duration = Duration::from_secs(30);

#[derive(Clone)]
struct Meta {
    engine: Arc<NativeEngine>,
    raft: Arc<RaftServer>,
}

/// Three metadata replicas, no file data.
struct Cluster {
    td: tempfile::TempDir,
    addrs: BTreeMap<String, SocketAddr>,
    metas: BTreeMap<String, Meta>,
}

fn stores(root: &Path) -> Vec<(Node, Arc<dyn BlockStore>)> {
    (1..=3)
        .map(|i| {
            let node = Node {
                id: format!("n{i}"),
                failure_domain: FailureDomain {
                    zone: "z1".into(),
                    rack: format!("r{i}"),
                    host: format!("h{i}"),
                },
                free_bytes: 1 << 30,
                healthy: true,
            };
            let device = FileDevice::open(root.join(format!("n{i}.data"))).unwrap();
            (node, Arc::new(device) as Arc<dyn BlockStore>)
        })
        .collect()
}

impl Cluster {
    fn start(capabilities: impl Fn(&str) -> u64) -> Self {
        let listeners: BTreeMap<String, TcpListener> = (1..=3)
            .map(|i| (format!("m{i}"), TcpListener::bind("127.0.0.1:0").unwrap()))
            .collect();
        let mut c = Self {
            td: tempfile::tempdir().unwrap(),
            addrs: listeners
                .iter()
                .map(|(id, l)| (id.clone(), l.local_addr().unwrap()))
                .collect(),
            metas: BTreeMap::new(),
        };
        for (id, l) in listeners {
            c.open(&id, l, capabilities(&id));
        }
        c
    }

    fn open(&mut self, id: &str, listener: TcpListener, capabilities: u64) {
        let peers: BTreeMap<String, SocketAddr> = self
            .addrs
            .iter()
            .filter(|(p, _)| *p != id)
            .map(|(p, a)| (p.clone(), *a))
            .collect();
        let root = self.td.path().join(id);
        std::fs::create_dir_all(root.join("engine")).unwrap();
        let mut rcfg = RaftConfig::new(id, peers.keys().cloned().collect(), root.join("raft"));
        rcfg.capabilities = capabilities;
        let raft = Arc::new(RaftServer::start(rcfg, listener, peers, RAFT_TICK).unwrap());
        let engine = NativeEngine::open_with(
            EngineConfig::new(root.join("engine")),
            stores(&root),
            MetaBackend::Raft {
                server: raft.clone(),
                timeout: Duration::from_secs(5),
            },
        )
        .unwrap();
        self.metas.insert(
            id.into(),
            Meta {
                engine: Arc::new(engine),
                raft,
            },
        );
    }

    /// Stops a replica as a crash would: it says nothing more.
    fn kill(&mut self, id: &str) {
        if let Some(m) = self.metas.remove(id) {
            m.raft.halt();
        }
    }

    fn restart(&mut self, id: &str, capabilities: u64) {
        self.kill(id);
        let deadline = Instant::now() + WAIT;
        let listener = loop {
            match TcpListener::bind(self.addrs[id]) {
                Ok(l) => break l,
                Err(e) => assert!(Instant::now() < deadline, "rebind {id}: {e}"),
            }
            thread::sleep(Duration::from_millis(20));
        };
        self.open(id, listener, capabilities);
    }

    /// Runs `op` on each live replica until the leader answers, with success or a metadata
    /// refusal.
    fn on_leader<T>(
        &self,
        mut op: impl FnMut(&NativeEngine) -> Result<T, NativeError>,
    ) -> (String, Result<T, MetaError>) {
        let deadline = Instant::now() + WAIT;
        let mut last = String::new();
        loop {
            for (id, m) in &self.metas {
                match op(&m.engine) {
                    Ok(v) => return (id.clone(), Ok(v)),
                    Err(NativeError::Metadata(e))
                    | Err(NativeError::Raft(RaftError::Rejected(e))) => {
                        return (id.clone(), Err(e))
                    }
                    Err(e) => last = e.to_string(),
                }
            }
            assert!(Instant::now() < deadline, "no leader answered: {last}");
            thread::sleep(TICK);
        }
    }

    fn file(&self, name: &str) -> u64 {
        let node = NewNode {
            name: name.into(),
            op_id: format!("op-{name}"),
            kind: NodeType::File,
            target: None,
            rdev: 0,
            mode: 0o644,
            create_mode: None,
            uid: 0,
            gid: 0,
        };
        self.on_leader(|e| e.fs_mknode("f", ROOT_INO, node.clone()))
            .1
            .unwrap()
            .ino
    }
}

fn node(name: &str) -> NewNode {
    NewNode {
        name: name.into(),
        op_id: format!("op-{name}"),
        kind: NodeType::File,
        target: None,
        rdev: 0,
        mode: 0o644,
        create_mode: None,
        uid: 0,
        gid: 0,
    }
}

fn engine(root: &Path, concurrent: bool, deltas: bool) -> NativeEngine {
    let nodes = (0..3)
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
        .collect();
    let mut cfg = EngineConfig::new(root);
    cfg.extent_bytes = 64;
    cfg.concurrent_commits = concurrent;
    cfg.delta_writes = DeltaConfig {
        enabled: deltas,
        ..DeltaConfig::default()
    };
    NativeEngine::open(cfg, nodes).unwrap()
}

fn content(e: &NativeEngine, ino: u64) -> Vec<u8> {
    let size = e.fs_getattr("f", ino).unwrap().size;
    e.read_file("f", ino, 0, size as usize).unwrap()
}

/// Writers append records that straddle extents while another overwrites the start of the file
/// in place: every record is there once, whole, and each writer's in its order.
#[test]
fn concurrent_appends_are_all_kept() {
    for (concurrent, deltas) in [(false, false), (true, false), (true, true)] {
        let td = tempfile::tempdir().unwrap();
        let e = engine(td.path(), concurrent, deltas);
        e.create_fs_as("f".into(), "f").unwrap();
        let ino = e.fs_mknode("f", ROOT_INO, node("log")).unwrap().ino;
        e.append_file("f", ino, &[b'.'; 100], "head", 1).unwrap();
        thread::scope(|s| {
            for w in 0..4u8 {
                let e = &e;
                s.spawn(move || {
                    for i in 0..40u64 {
                        let line = format!("<{w}:{i:02}:{}>", "x".repeat((i % 37) as usize));
                        let writer = format!("w{w}");
                        e.append_file("f", ino, line.as_bytes(), &writer, i + 1)
                            .unwrap();
                    }
                });
            }
            let e = &e;
            s.spawn(move || {
                for i in 0..40u64 {
                    e.write_file("f", ino, i % 90, b"o").unwrap();
                }
            });
        });
        let all = String::from_utf8(content(&e, ino)).unwrap();
        for w in 0..4u8 {
            let mut at = 0;
            for i in 0..40u64 {
                let line = format!("<{w}:{i:02}:{}>", "x".repeat((i % 37) as usize));
                assert_eq!(all.matches(&line).count(), 1, "{line}");
                let found = all.find(&line).unwrap();
                assert!(found >= at, "{line} out of order");
                at = found;
            }
        }
        let bytes: usize = (0..4).flat_map(|_| (0..40usize).map(|i| 7 + i % 37)).sum();
        assert_eq!(
            all.len(),
            100 + bytes,
            "concurrent={concurrent} deltas={deltas}"
        );
    }
}

#[test]
fn a_repeated_append_is_applied_once() {
    let td = tempfile::tempdir().unwrap();
    let e = engine(td.path(), false, false);
    e.create_fs_as("f".into(), "f").unwrap();
    let ino = e.fs_mknode("f", ROOT_INO, node("log")).unwrap().ino;
    let first = e.append_file("f", ino, b"one.", "a", 1).unwrap();
    assert_eq!((first.offset, first.attr.size), (0, 4));
    e.append_file("f", ino, b"two.", "b", 1).unwrap();
    // Repeated after another writer's append: answered, not applied.
    let again = e.append_file("f", ino, b"one.", "a", 1).unwrap();
    assert_eq!((again.offset, again.attr.size), (0, 8));
    // Also by a reopened engine: the record is in the log and the checkpoint.
    drop(e);
    let e = engine(td.path(), false, false);
    assert_eq!(e.append_file("f", ino, b"two.", "b", 1).unwrap().offset, 4);
    // A truncate does not make an old request new.
    e.fs_setattr(
        "f",
        ino,
        SetAttr {
            size: Some(0),
            ..SetAttr::default()
        },
    )
    .unwrap();
    e.append_file("f", ino, b"two.", "b", 1).unwrap();
    assert_eq!(content(&e, ino), b"");
    assert_eq!(e.append_file("f", ino, b"six.", "b", 2).unwrap().offset, 0);
    assert_eq!(content(&e, ino), b"six.");
}

fn append(c: &Cluster, ino: u64, writer: &str, seq: u64) -> Result<Appended, MetaError> {
    c.on_leader(|e| e.append_file("f", ino, b"line", writer, seq))
        .1
}

#[test]
fn an_older_metadata_node_closes_the_gate_until_the_cluster_has_used_it() {
    let mut c = Cluster::start(|id| {
        if id == "m3" {
            CAP_DELTA
        } else {
            CAP_DELTA | CAP_APPEND
        }
    });
    c.on_leader(|e| e.create_fs_as("f".into(), "f")).1.unwrap();
    let ino = c.file("log");
    thread::sleep(Duration::from_millis(500));
    let err = append(&c, ino, "a", 1).unwrap_err();
    assert!(matches!(err, MetaError::Unsupported(_)), "{err}");
    c.restart("m3", CAP_DELTA | CAP_APPEND);
    let deadline = Instant::now() + WAIT;
    let first = loop {
        match append(&c, ino, "a", 1) {
            Ok(done) => break done,
            Err(MetaError::Unsupported(_)) => assert!(Instant::now() < deadline),
            Err(e) => panic!("{e}"),
        }
        thread::sleep(TICK);
    };
    assert_eq!(first.offset, 0);
    // A new leader, with a replica down: it knows the request was applied, from the record
    // alone. (Each replica of this harness keeps data on devices of its own, so it could not
    // write more data; `atlas-native-fuse` appends across a leader change.)
    let (leader, _) = c.on_leader(|e| e.ensure_leader());
    c.kill(&leader);
    let again = append(&c, ino, "a", 1).unwrap();
    assert_eq!((again.offset, again.attr.size), (0, 4));
}
