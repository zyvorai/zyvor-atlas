// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! A truncate into an extent as one command (`metadata.atomic_truncate`, `docs/NATIVE_FS.md`):
//! what a leader stopping around it leaves, when it is used, and that the log replays it.

use std::{
    collections::BTreeMap,
    net::{SocketAddr, TcpListener},
    path::Path,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use atlas_native::{
    engine::{NewNode, TruncatePoint},
    metadata::{Catalog, MetaCommand, MetaError},
    raft::{CAPABILITIES, CAP_ATOMIC_TRUNCATE},
    wal::Wal,
    BlockStore, DeltaConfig, EngineConfig, FailureDomain, FileDevice, FsOp, MetaBackend,
    NativeEngine, NativeError, Node, NodeType, RaftConfig, RaftError, RaftServer, SetAttr,
    ROOT_INO,
};

const GRID: usize = 4096;
/// Where the tests cut a file of two cells: into the second.
const CUT: usize = GRID + 100;
const TICK: Duration = Duration::from_millis(10);
/// With much shorter ticks an fsync on a busy disk outlasts an election timeout.
const RAFT_TICK: Duration = Duration::from_millis(50);
const WAIT: Duration = Duration::from_secs(30);

const ONE: [TruncatePoint; 2] = [TruncatePoint::BeforePropose, TruncatePoint::Proposed];
const TWO: [TruncatePoint; 1] = [TruncatePoint::Between];

#[derive(Debug, Clone, Copy)]
struct Options {
    atomic: bool,
    delta: bool,
}

const ON: Options = Options {
    atomic: true,
    delta: false,
};
const OFF: Options = Options {
    atomic: false,
    delta: false,
};

fn nodes() -> impl Iterator<Item = Node> {
    (1..=3).map(|i| Node {
        id: format!("n{i}"),
        failure_domain: FailureDomain {
            zone: "z1".into(),
            rack: format!("r{i}"),
            host: format!("h{i}"),
        },
        free_bytes: 1 << 30,
        healthy: true,
    })
}

fn config(root: &Path, o: Options) -> EngineConfig {
    let mut c = EngineConfig::new(root);
    c.extent_bytes = GRID;
    c.atomic_truncate = o.atomic;
    // The whole log stays, for the tests that read it back.
    c.wal_compact_after = 0;
    c.delta_writes = DeltaConfig {
        enabled: o.delta,
        max_bytes: 1024,
        gc_grace_ms: 0,
        ..DeltaConfig::default()
    };
    c
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(TICK);
    }
}

fn truncate(e: &NativeEngine, ino: u64, size: usize) -> Result<(), NativeError> {
    let attr = SetAttr {
        size: Some(size as u64),
        ..SetAttr::default()
    };
    e.fs_setattr("f", ino, attr).map(drop)
}

fn read(e: &NativeEngine, fs: &str, ino: u64) -> Result<Vec<u8>, NativeError> {
    let size = e.fs_getattr(fs, ino)?.size;
    e.read_file(fs, ino, 0, size as usize)
}

fn contents(e: &NativeEngine, fs: &str, ino: u64) -> Vec<u8> {
    read(e, fs, ino).unwrap()
}

/// Filesystem `f` with a file of two cells, with deltas in both where those are on. `run` runs
/// each step on whatever takes writes.
fn make_file(
    mut run: impl FnMut(&dyn Fn(&NativeEngine) -> Result<u64, NativeError>) -> u64,
) -> u64 {
    run(&|e| e.create_fs_as("f".into(), "f").map(|_| 0));
    let ino = run(&|e| {
        let node = NewNode {
            name: "a".into(),
            op_id: "a".into(),
            kind: NodeType::File,
            target: None,
            rdev: 0,
            mode: 0o644,
            create_mode: None,
            uid: 0,
            gid: 0,
        };
        e.fs_mknode("f", ROOT_INO, node).map(|a| a.ino)
    });
    run(&|e| e.write_file("f", ino, 0, &[1; 2 * GRID]).map(|_| 0));
    // Before the cut, in the part of the cut cell that stays, and in the part that goes.
    for (at, byte) in [(8, 2), (GRID + 8, 3), (GRID + 200, 4)] {
        run(&|e| e.write_file("f", ino, at as u64, &[byte; 8]).map(|_| 0));
    }
    ino
}

type Points = Arc<Mutex<Vec<TruncatePoint>>>;

/// Truncates on `e` and returns the steps the truncate went through.
fn steps(e: &NativeEngine, ino: u64, size: usize) -> Vec<TruncatePoint> {
    let points = Points::default();
    let seen = points.clone();
    e.set_truncate_hook(Some(Arc::new(move |p| seen.lock().unwrap().push(p))));
    truncate(e, ino, size).unwrap();
    e.set_truncate_hook(None);
    let points = points.lock().unwrap().clone();
    points
}

/// What replicas must agree on: everything but where in the log they are.
fn state(c: &Catalog) -> serde_json::Value {
    let mut v = serde_json::to_value(c).unwrap();
    v["applied_index"] = serde_json::Value::Null;
    v["current_term"] = serde_json::Value::Null;
    v
}

/// One-command truncates in the local engine's log.
fn records(root: &Path) -> usize {
    let wal = Wal::open(root.join("wal")).unwrap();
    wal.replay::<MetaCommand>()
        .unwrap()
        .into_iter()
        .filter(|r| {
            matches!(
                r.command,
                MetaCommand::Fs {
                    op: FsOp::TruncateExtent(_)
                }
            )
        })
        .count()
}

fn local(root: &Path, o: Options) -> NativeEngine {
    NativeEngine::open(config(root, o), nodes().collect()).unwrap()
}

#[derive(Clone)]
struct Meta {
    engine: Arc<NativeEngine>,
    raft: Arc<RaftServer>,
}

/// Three metadata replicas over three data devices they share.
struct Cluster {
    td: tempfile::TempDir,
    options: Options,
    compact_after: u64,
    stores: Vec<(Node, Arc<dyn BlockStore>)>,
    addrs: BTreeMap<String, SocketAddr>,
    metas: BTreeMap<String, Option<Meta>>,
    /// What a replica advertises when opened, if not this build's capabilities.
    capabilities: BTreeMap<String, u64>,
}

impl Cluster {
    fn start(options: Options) -> Self {
        Self::start_with(options, BTreeMap::new(), 1024)
    }

    fn start_with(
        options: Options,
        capabilities: BTreeMap<String, u64>,
        compact_after: u64,
    ) -> Self {
        let td = tempfile::tempdir().unwrap();
        let stores = nodes()
            .map(|n| {
                let device = FileDevice::open(td.path().join(&n.id)).unwrap();
                (n, Arc::new(device) as Arc<dyn BlockStore>)
            })
            .collect();
        let listeners: BTreeMap<String, TcpListener> = (1..=3)
            .map(|i| (format!("m{i}"), TcpListener::bind("127.0.0.1:0").unwrap()))
            .collect();
        let mut c = Self {
            td,
            options,
            compact_after,
            stores,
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
        rcfg.compact_after = self.compact_after;
        let raft = Arc::new(RaftServer::start(rcfg, listener, peers, RAFT_TICK).unwrap());
        let engine = NativeEngine::open_with(
            config(&root.join("engine"), self.options),
            self.stores.clone(),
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

    /// Stops a replica as a crash would: it says nothing more.
    fn kill(&mut self, id: &str) {
        if let Some(m) = self.metas.insert(id.into(), None).flatten() {
            m.raft.halt();
            m.engine.set_truncate_hook(None);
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

    fn live(&self) -> impl Iterator<Item = (&String, &Meta)> {
        self.metas
            .iter()
            .filter_map(|(id, m)| m.as_ref().map(|m| (id, m)))
    }

    fn meta(&self, id: &str) -> Meta {
        self.metas[id].clone().unwrap()
    }

    fn engine(&self, id: &str) -> &Arc<NativeEngine> {
        &self.metas[id].as_ref().unwrap().engine
    }

    /// Runs `op` on each live replica until one (the leader) accepts it.
    fn on_leader<T>(
        &self,
        mut op: impl FnMut(&NativeEngine) -> Result<T, NativeError>,
    ) -> (String, T) {
        let deadline = Instant::now() + WAIT;
        let mut last = String::new();
        loop {
            for (id, m) in self.live() {
                match op(&m.engine) {
                    Ok(v) => return (id.clone(), v),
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

    fn file(&self) -> u64 {
        // Deltas are written only once the leader has heard that every node takes them.
        if self.options.delta {
            self.leader_where("deltas to be allowed", |e| e.delta_supported().unwrap());
        }
        make_file(|step| self.on_leader(step).1)
    }

    /// Waits for a leader for which `holds`, and returns it.
    fn leader_where(&self, what: &str, holds: impl Fn(&NativeEngine) -> bool) -> String {
        let mut found = None;
        until(what, || {
            found = self
                .live()
                .find(|(_, m)| {
                    m.raft.leader_term().unwrap().is_some()
                        && m.engine.ensure_leader().is_ok()
                        && holds(&m.engine)
                })
                .map(|(id, _)| id.clone());
            found.is_some()
        });
        found.unwrap()
    }

    /// A leader that may propose the one-command truncate.
    fn atomic_leader(&self) -> String {
        self.leader_where("every node to advertise the command", |e| {
            e.atomic_truncate_supported().unwrap()
        })
    }

    /// Waits for every live replica to apply the leader's log, checks that they hold the same
    /// catalog, and returns it.
    fn converged(&self) -> Catalog {
        let mut found = None;
        until("the replicas to agree", || {
            let leader = self.leader_where("a leader", |_| true);
            let want = self.meta(&leader).raft.catalog().unwrap();
            let agree = self.live().all(|(_, m)| {
                let c = m.raft.catalog().unwrap();
                c.applied_index == want.applied_index && state(&c) == state(&want)
            });
            found = agree.then_some(want);
            agree
        });
        let c = found.unwrap();
        c.check_delta_invariants().unwrap();
        c
    }
}

/// Where the leader stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stop {
    /// The data is placed and nothing is proposed.
    BeforePropose,
    /// Proposed: whether it commits is up to the next leader.
    Proposed,
    /// Proposed, and applied by a follower.
    Committed,
    /// Appended by a leader whose followers are gone: it never commits.
    Unreplicated,
}

/// Stops the leader at `stop` in an atomic truncate. The live file and a snapshot taken
/// afterwards hold all of it or none of it; repeating it completes it.
fn leader_stopped(stop: Stop, delta: bool) {
    let mut c = Cluster::start(Options {
        atomic: true,
        delta,
    });
    let ino = c.file();
    let leader = c.atomic_leader();
    c.converged();
    let old = contents(c.engine(&leader), "f", ino);
    let new = old[..CUT].to_vec();
    assert_eq!(old.len(), 2 * GRID);

    let points = Points::default();
    let seen = points.clone();
    let raft = c.meta(&leader).raft;
    let followers: Vec<(String, Meta)> = c
        .live()
        .filter(|(id, _)| **id != leader)
        .map(|(id, m)| (id.clone(), m.clone()))
        .collect();
    let follower_ids: Vec<String> = followers.iter().map(|(id, _)| id.clone()).collect();
    c.engine(&leader)
        .set_truncate_hook(Some(Arc::new(move |point| {
            seen.lock().unwrap().push(point);
            if stop == Stop::Unreplicated && point == TruncatePoint::BeforePropose {
                for (_, f) in &followers {
                    f.raft.halt();
                }
            }
            let here = match stop {
                Stop::BeforePropose => TruncatePoint::BeforePropose,
                _ => TruncatePoint::Proposed,
            };
            if point != here {
                return;
            }
            if stop == Stop::Committed {
                until("a follower to apply the truncate", || {
                    followers.iter().any(|(_, f)| {
                        f.engine
                            .fs_getattr("f", ino)
                            .is_ok_and(|a| a.size == CUT as u64)
                    })
                });
            }
            raft.halt();
        })));
    let err = truncate(c.engine(&leader), ino, CUT).unwrap_err();
    let reached = points.lock().unwrap().clone();
    let expected = match stop {
        Stop::BeforePropose => &ONE[..1],
        _ => &ONE[..],
    };
    assert_eq!(reached, expected, "{stop:?}: {err}");
    // Drops the hook's hold on the followers too, so that they can be restarted.
    c.kill(&leader);
    if stop == Stop::Unreplicated {
        for id in &follower_ids {
            c.restart(id);
        }
    }

    let (next, live) = c.on_leader(|e| {
        e.ensure_leader()?;
        read(e, "f", ino)
    });
    assert_ne!(next, leader);
    match stop {
        Stop::BeforePropose | Stop::Unreplicated => assert!(live == old, "{stop:?}"),
        Stop::Committed => assert!(live == new, "{stop:?}"),
        Stop::Proposed => assert!(
            live == old || live == new,
            "{stop:?}: half a truncate, size {}",
            live.len()
        ),
    }
    c.on_leader(|e| e.snapshot_fs_as("s".into(), "f", "s"));
    let (_, held) = c.on_leader(|e| {
        e.ensure_leader()?;
        read(e, "f@s", ino)
    });
    assert!(held == live, "{stop:?}: the snapshot is not the file");
    // The stopped node has not answered the new leader, which therefore takes two commits.
    let next = c.leader_where("a leader", |_| true);
    assert!(!c.engine(&next).atomic_truncate_supported().unwrap());
    c.on_leader(|e| truncate(e, ino, CUT));

    c.restart(&leader);
    c.converged();
    for (id, m) in c.live() {
        assert!(contents(&m.engine, "f", ino) == new, "{stop:?} {id}");
        assert!(contents(&m.engine, "f@s", ino) == held, "{stop:?} {id}");
    }
}

#[test]
fn a_leader_stopped_before_proposing_leaves_the_old_file() {
    for delta in [false, true] {
        leader_stopped(Stop::BeforePropose, delta);
    }
}

#[test]
fn a_leader_stopped_after_proposing_leaves_the_old_file_or_the_new() {
    for delta in [false, true] {
        leader_stopped(Stop::Proposed, delta);
    }
}

#[test]
fn a_leader_stopped_after_the_commit_leaves_the_new_file() {
    for delta in [false, true] {
        leader_stopped(Stop::Committed, delta);
    }
}

#[test]
fn a_truncate_that_never_reaches_a_follower_leaves_the_old_file() {
    for delta in [false, true] {
        leader_stopped(Stop::Unreplicated, delta);
    }
}

#[test]
fn a_node_without_the_command_keeps_truncates_at_two_commits() {
    let lacking = CAPABILITIES & !CAP_ATOMIC_TRUNCATE;
    let mut c = Cluster::start_with(ON, BTreeMap::from([("m3".to_string(), lacking)]), 1024);
    let ino = c.file();
    // `delta_supported` is true once the leader has heard every node, so the answer about the
    // truncate is then final.
    let heard_and_lacking = |c: &Cluster| {
        c.leader_where("a node lacking the command to be heard", |e| {
            e.delta_supported().unwrap() && !e.atomic_truncate_supported().unwrap()
        })
    };
    let leader = heard_and_lacking(&c);
    assert_eq!(steps(c.engine(&leader), ino, CUT), TWO);
    assert_eq!(c.converged().features & CAP_ATOMIC_TRUNCATE, 0);

    c.capabilities.clear();
    c.restart("m3");
    let leader = c.atomic_leader();
    assert_eq!(steps(c.engine(&leader), ino, GRID + 50), ONE);
    assert_ne!(c.converged().features & CAP_ATOMIC_TRUNCATE, 0);

    // A node that stops advertising it ends its use, though the log already holds one.
    let leader = c.leader_where("a leader", |_| true);
    let follower = c
        .live()
        .map(|(id, _)| id.clone())
        .find(|id| *id != leader)
        .unwrap();
    c.capabilities.insert(follower.clone(), lacking);
    c.restart(&follower);
    let leader = heard_and_lacking(&c);
    assert_eq!(steps(c.engine(&leader), ino, GRID + 20), TWO);
    c.converged();
    let want = contents(c.engine(&leader), "f", ino);
    assert_eq!(want.len(), GRID + 20);
}

#[test]
fn with_the_switch_off_a_group_truncates_in_two_commits() {
    let c = Cluster::start(OFF);
    let ino = c.file();
    // Every node decodes the command; the switch alone keeps it out of the log.
    let leader = c.atomic_leader();
    assert_eq!(steps(c.engine(&leader), ino, CUT), TWO);
    assert_eq!(c.converged().features & CAP_ATOMIC_TRUNCATE, 0);
}

#[test]
fn with_the_switch_off_no_new_record_reaches_the_log() {
    let td = tempfile::tempdir().unwrap();
    {
        let e = local(td.path(), OFF);
        let ino = make_file(|step| step(&e).unwrap());
        assert_eq!(steps(&e, ino, CUT), TWO);
        assert_eq!(e.catalog_copy().unwrap().features & CAP_ATOMIC_TRUNCATE, 0);
    }
    assert_eq!(records(td.path()), 0);
    {
        let e = local(td.path(), ON);
        let ino = e.fs_lookup("f", ROOT_INO, "a").unwrap().ino;
        assert_eq!(steps(&e, ino, GRID + 50), ONE);
        // Between cells there is nothing to cut, so no command either.
        assert!(steps(&e, ino, GRID).is_empty());
    }
    assert_eq!(records(td.path()), 1);
}

#[test]
fn a_reopened_engine_replays_atomic_truncates() {
    for delta in [false, true] {
        let o = Options {
            atomic: true,
            delta,
        };
        let td = tempfile::tempdir().unwrap();
        let e = local(td.path(), o);
        let ino = make_file(|step| step(&e).unwrap());
        let old = contents(&e, "f", ino);
        e.snapshot_fs_as("s".into(), "f", "s").unwrap();
        // A delta in the cell about to be cut, where deltas are on.
        e.write_file("f", ino, (GRID + 16) as u64, &[5; 8]).unwrap();
        let mut want = old.clone();
        want[GRID + 16..GRID + 24].fill(5);
        assert_eq!(steps(&e, ino, CUT), ONE);
        want.truncate(CUT);
        // Growing again reads zeros, not what was cut off.
        truncate(&e, ino, 2 * GRID).unwrap();
        want.resize(2 * GRID, 0);
        assert!(contents(&e, "f", ino) == want, "delta {delta}");
        assert_eq!(steps(&e, ino, 10), ONE);
        want.truncate(10);
        e.check_delta_invariants().unwrap();
        e.gc_once().unwrap();
        let before = state(&e.catalog_copy().unwrap());
        drop(e);

        assert_eq!(records(td.path()), 2);
        let e = local(td.path(), o);
        assert_eq!(state(&e.catalog_copy().unwrap()), before, "delta {delta}");
        assert!(contents(&e, "f", ino) == want);
        assert!(contents(&e, "f@s", ino) == old);
        e.check_delta_invariants().unwrap();
    }
}

/// Unlinks the file while the truncate's data is placed, so that the catalog refuses the
/// command; returns the error and checks that it changed nothing.
fn refused(e: &Arc<NativeEngine>, ino: u64) -> NativeError {
    let points = Points::default();
    let left = Arc::new(Mutex::new(None));
    let (seen, after, engine) = (points.clone(), left.clone(), e.clone());
    e.set_truncate_hook(Some(Arc::new(move |point| {
        seen.lock().unwrap().push(point);
        engine.fs_unlink("f", ROOT_INO, "a").unwrap();
        *after.lock().unwrap() = Some(state(&engine.catalog_copy().unwrap()));
    })));
    let err = truncate(e, ino, CUT).unwrap_err();
    e.set_truncate_hook(None);
    assert_eq!(*points.lock().unwrap(), ONE[..1]);
    let after = left.lock().unwrap().take().unwrap();
    assert_eq!(state(&e.catalog_copy().unwrap()), after);
    e.check_delta_invariants().unwrap();
    err
}

#[test]
fn a_refused_atomic_truncate_changes_nothing() {
    let td = tempfile::tempdir().unwrap();
    let e = Arc::new(local(td.path(), ON));
    let ino = make_file(|step| step(&e).unwrap());
    let err = refused(&e, ino);
    assert!(
        matches!(err, NativeError::Metadata(MetaError::NotFound(_))),
        "{err}"
    );
    drop(e);
    assert_eq!(records(td.path()), 0);

    let c = Cluster::start(ON);
    let ino = c.file();
    let leader = c.atomic_leader();
    let err = refused(c.engine(&leader), ino);
    assert!(
        matches!(
            err,
            NativeError::Raft(RaftError::Rejected(MetaError::NotFound(_)))
        ),
        "{err}"
    );
    c.converged();
    // The engine goes on writing.
    c.on_leader(|e| {
        e.fs_mknode(
            "f",
            ROOT_INO,
            NewNode {
                name: "b".into(),
                op_id: "b".into(),
                kind: NodeType::File,
                target: None,
                rdev: 0,
                mode: 0o644,
                create_mode: None,
                uid: 0,
                gid: 0,
            },
        )
        .and_then(|a| e.write_file("f", a.ino, 0, &[7; GRID]))
    });
}

fn snapshot_index(m: &Meta) -> u64 {
    let text = m.raft.render_metrics().unwrap();
    text.lines()
        .find(|l| l.starts_with("atlas_native_raft_snapshot_index{"))
        .and_then(|l| l.rsplit(' ').next()?.parse().ok())
        .unwrap_or_else(|| panic!("no snapshot index in:\n{text}"))
}

#[test]
fn a_replica_rebuilt_from_a_snapshot_holds_the_same_catalog() {
    let mut c = Cluster::start_with(ON, BTreeMap::new(), 4);
    let ino = c.file();
    let leader = c.atomic_leader();
    assert_eq!(steps(c.engine(&leader), ino, CUT), ONE);
    c.on_leader(|e| e.snapshot_fs_as("s".into(), "f", "s"));
    let lost = c
        .live()
        .map(|(id, _)| id.clone())
        .find(|id| *id != leader)
        .unwrap();
    c.kill(&lost);
    std::fs::remove_dir_all(c.td.path().join(&lost)).unwrap();
    for i in 0..24u8 {
        c.on_leader(|e| e.write_file("f", ino, 0, &[i; 64]).map(drop));
    }
    c.on_leader(|e| truncate(e, ino, GRID + 50));
    let leader = c.leader_where("a leader", |_| true);
    // Its log no longer starts at the beginning, so a new replica needs a snapshot.
    assert!(snapshot_index(&c.meta(&leader)) > 0);
    c.restart(&lost);
    let catalog = c.converged();
    assert_ne!(catalog.features & CAP_ATOMIC_TRUNCATE, 0);
    let want = contents(c.engine(&leader), "f", ino);
    assert_eq!(want.len(), GRID + 50);
    assert!(contents(c.engine(&lost), "f", ino) == want);
    assert!(contents(c.engine(&lost), "f@s", ino).len() == CUT);
}
