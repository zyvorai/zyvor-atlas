// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Tiering and the orphan sweep across leader changes. Three metadata replicas talk Raft through
//! proxies on localhost, so a leader can be cut off while its engine keeps reaching the data
//! devices and the bucket. Each engine's object store can be held at a chosen call.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    net::{Shutdown, SocketAddr, TcpListener, TcpStream},
    path::Path,
    sync::{
        mpsc::{channel, Receiver, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use atlas_native::{
    object::{DirObjectStore, ObjectStore},
    BlockStore, EngineConfig, FailureDomain, FileDevice, MetaBackend, NativeEngine, Node,
    RaftConfig, RaftServer, Role, TierPolicy,
};

const EXTENT: usize = 4096;
const PREFIX: &str = "t/g0/";
const TICK: Duration = Duration::from_millis(10);
const WAIT: Duration = Duration::from_secs(20);

#[derive(Default)]
struct Net {
    cut: BTreeSet<String>,
    open: Vec<(String, String, TcpStream)>,
}

fn bind() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").unwrap()
}

fn pump(mut from: TcpStream, mut to: TcpStream) {
    thread::spawn(move || {
        let _ = std::io::copy(&mut from, &mut to);
        let _ = from.shutdown(Shutdown::Both);
        let _ = to.shutdown(Shutdown::Both);
    });
}

/// The address `from` dials to reach `to`, which listens at `target`.
fn link(net: Arc<Mutex<Net>>, from: String, to: String, target: SocketAddr) -> SocketAddr {
    let listener = bind();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for inbound in listener.incoming() {
            let Ok(inbound) = inbound else { return };
            let mut n = net.lock().unwrap();
            if n.cut.contains(&from) || n.cut.contains(&to) {
                continue;
            }
            let Ok(outbound) = TcpStream::connect(target) else {
                continue;
            };
            for s in [&inbound, &outbound] {
                n.open
                    .push((from.clone(), to.clone(), s.try_clone().unwrap()));
            }
            pump(inbound.try_clone().unwrap(), outbound.try_clone().unwrap());
            pump(outbound, inbound);
        }
    });
    addr
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Call {
    /// Before a listing is taken.
    List,
    /// Before an object is deleted.
    Delete,
    /// After an object is stored, before the caller hears of it.
    Stored,
}

#[derive(Debug)]
struct Hold {
    at: Call,
    reached: Sender<()>,
    release: Receiver<()>,
}

/// A held call: `wait` until the engine is in it, then `release` it.
struct Held {
    reached: Receiver<()>,
    release: Sender<()>,
}

impl Held {
    fn wait(&self) {
        self.reached.recv_timeout(WAIT).expect("the call was made");
    }

    fn release(&self) {
        self.release.send(()).unwrap();
    }
}

#[derive(Debug)]
struct Bucket {
    inner: Arc<DirObjectStore>,
    hold: Mutex<Option<Hold>>,
    lose_put_answer: Mutex<bool>,
}

impl Bucket {
    fn hold(&self, at: Call) -> Held {
        let (reached, reached_rx) = channel();
        let (release_tx, release) = channel();
        *self.hold.lock().unwrap() = Some(Hold {
            at,
            reached,
            release,
        });
        Held {
            reached: reached_rx,
            release: release_tx,
        }
    }

    fn pass(&self, at: Call) {
        let hold = {
            let mut h = self.hold.lock().unwrap();
            if h.as_ref().is_some_and(|h| h.at == at) {
                h.take()
            } else {
                None
            }
        };
        if let Some(h) = hold {
            let _ = h.reached.send(());
            let _ = h.release.recv_timeout(WAIT * 3);
        }
    }
}

impl ObjectStore for Bucket {
    fn put(&self, key: &str, data: &[u8]) -> io::Result<()> {
        self.inner.put(key, data)?;
        if std::mem::take(&mut *self.lose_put_answer.lock().unwrap()) {
            return Err(io::Error::other("the answer to the upload was lost"));
        }
        self.pass(Call::Stored);
        Ok(())
    }

    fn get(&self, key: &str) -> io::Result<Vec<u8>> {
        self.inner.get(key)
    }

    fn delete(&self, key: &str) -> io::Result<()> {
        self.pass(Call::Delete);
        self.inner.delete(key)
    }

    fn list(&self, prefix: &str) -> io::Result<Vec<String>> {
        self.pass(Call::List);
        self.inner.list(prefix)
    }
}

struct Meta {
    engine: Arc<NativeEngine>,
    raft: Arc<RaftServer>,
    bucket: Arc<Bucket>,
}

struct Cluster {
    net: Arc<Mutex<Net>>,
    metas: BTreeMap<String, Meta>,
    objects: Arc<DirObjectStore>,
    _td: tempfile::TempDir,
}

/// The data devices, shared by every engine.
fn stores(root: &Path) -> Vec<(Node, Arc<dyn BlockStore>)> {
    (1..=3)
        .map(|i| {
            let node = Node {
                id: format!("n{i}"),
                failure_domain: FailureDomain {
                    zone: "z".into(),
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
    fn start() -> Self {
        let td = tempfile::tempdir().unwrap();
        let objects = Arc::new(DirObjectStore::new(td.path().join("bucket")).unwrap());
        let data = stores(td.path());
        let net = Arc::new(Mutex::new(Net::default()));
        let listeners: BTreeMap<String, TcpListener> =
            (1..=3).map(|i| (format!("m{i}"), bind())).collect();
        let addrs: BTreeMap<String, SocketAddr> = listeners
            .iter()
            .map(|(id, l)| (id.clone(), l.local_addr().unwrap()))
            .collect();
        let metas = listeners
            .into_iter()
            .map(|(id, listener)| {
                let peers: BTreeMap<String, SocketAddr> = addrs
                    .iter()
                    .filter(|(p, _)| **p != id)
                    .map(|(p, target)| {
                        (p.clone(), link(net.clone(), id.clone(), p.clone(), *target))
                    })
                    .collect();
                let root = td.path().join(&id);
                std::fs::create_dir_all(root.join("engine")).unwrap();
                let rcfg = RaftConfig::new(&id, peers.keys().cloned().collect(), root.join("raft"));
                let raft = Arc::new(RaftServer::start(rcfg, listener, peers, TICK).unwrap());
                let bucket = Arc::new(Bucket {
                    inner: objects.clone(),
                    hold: Mutex::new(None),
                    lose_put_answer: Mutex::new(false),
                });
                let mut cfg = EngineConfig::new(root.join("engine"));
                cfg.extent_bytes = EXTENT;
                cfg.objects = Some(bucket.clone() as Arc<dyn ObjectStore>);
                cfg.object_prefix = PREFIX.into();
                let engine = NativeEngine::open_with(
                    cfg,
                    data.clone(),
                    MetaBackend::Raft {
                        server: raft.clone(),
                        timeout: Duration::from_secs(5),
                    },
                )
                .unwrap();
                let meta = Meta {
                    engine: Arc::new(engine),
                    raft,
                    bucket,
                };
                (id, meta)
            })
            .collect();
        Self {
            net,
            metas,
            objects,
            _td: td,
        }
    }

    fn cut(&self, id: &str) {
        let mut n = self.net.lock().unwrap();
        n.cut.insert(id.into());
        n.open.retain(|(from, to, s)| {
            let gone = from == id || to == id;
            if gone {
                let _ = s.shutdown(Shutdown::Both);
            }
            !gone
        });
    }

    fn heal(&self, id: &str) {
        self.net.lock().unwrap().cut.remove(id);
    }

    /// The ready leader among the replicas other than `not`.
    fn leader_without(&self, not: &str) -> String {
        let deadline = Instant::now() + WAIT;
        loop {
            let found = self.metas.iter().find(|(id, m)| {
                *id != not
                    && m.raft.status().unwrap().role == Role::Leader
                    && m.engine.ensure_leader().is_ok()
            });
            if let Some((id, _)) = found {
                return id.clone();
            }
            assert!(Instant::now() < deadline, "no leader");
            thread::sleep(TICK);
        }
    }

    /// Moves leadership to `id` by cutting off whoever else holds it.
    fn make_leader(&self, id: &str) {
        let deadline = Instant::now() + WAIT * 3;
        loop {
            let leader = self.leader_without("");
            if leader == id {
                return;
            }
            let applied = self.metas[&leader].raft.status().unwrap().applied_index;
            while self.metas[id].raft.status().unwrap().applied_index < applied {
                assert!(Instant::now() < deadline, "{id} did not catch up");
                thread::sleep(TICK);
            }
            self.cut(&leader);
            self.leader_without(&leader);
            self.heal(&leader);
            assert!(Instant::now() < deadline, "{id} never led");
        }
    }

    /// A volume with one written extent on a leader: the leader and the extent's id.
    fn with_one_extent(&self) -> (String, String) {
        let leader = self.leader_without("");
        let e = &self.metas[&leader].engine;
        e.create_volume_as("v".into(), "v", EXTENT as u64).unwrap();
        e.write("v", 0, &[7; EXTENT]).unwrap();
        let mut cold = e.cold_extents(&policy()).unwrap();
        assert_eq!(cold.len(), 1);
        (leader, cold.remove(0))
    }

    /// Cuts `old` off and has the next leader tier `extent`.
    fn depose_and_tier(&self, old: &str, extent: &str) -> String {
        self.cut(old);
        let new = self.leader_without(old);
        let tiered = self.metas[&new].engine.tier_extent(extent).unwrap();
        assert_eq!(tiered, Some(EXTENT as u64));
        new
    }

    fn assert_readable(&self, id: &str, after: &str) {
        let got = self.metas[id].engine.read("v", 0, EXTENT);
        assert!(
            matches!(&got, Ok(b) if *b == [7; EXTENT]),
            "acknowledged data lost ({after}): {:?}",
            got.map(|_| "other bytes")
        );
    }

    fn object_count(&self) -> usize {
        self.objects.list(PREFIX).unwrap().len()
    }
}

fn policy() -> TierPolicy {
    TierPolicy {
        cold_after: Duration::ZERO,
        min_bytes: 0,
    }
}

#[test]
fn a_deposed_leaders_sweep_keeps_what_the_new_leader_tiered() {
    let c = Cluster::start();
    let (old, extent) = c.with_one_extent();
    // The sweep has taken its term and is about to list the bucket.
    let held = c.metas[&old].bucket.hold(Call::List);
    let engine = c.metas[&old].engine.clone();
    let sweep = thread::spawn(move || engine.sweep_objects());
    held.wait();
    let new = c.depose_and_tier(&old, &extent);
    held.release();
    let swept = sweep.join().unwrap();
    c.assert_readable(&new, &format!("sweep: {swept:?}"));
    assert!(swept.is_err(), "a deposed leader swept: {swept:?}");
    assert_eq!(c.object_count(), 1);
}

#[test]
fn a_sweep_deposed_before_it_deletes_spares_a_later_upload() {
    let c = Cluster::start();
    let (old, extent) = c.with_one_extent();
    // An orphan of the very extent the next leader tiers.
    *c.metas[&old].bucket.lose_put_answer.lock().unwrap() = true;
    assert!(c.metas[&old].engine.tier_extent(&extent).is_err());
    assert_eq!(c.object_count(), 1);
    // The sweep has decided the orphan is dead and is about to delete it.
    let held = c.metas[&old].bucket.hold(Call::Delete);
    let engine = c.metas[&old].engine.clone();
    let sweep = thread::spawn(move || engine.sweep_objects());
    held.wait();
    let new = c.depose_and_tier(&old, &extent);
    held.release();
    let swept = sweep.join().unwrap();
    c.assert_readable(&new, &format!("sweep: {swept:?}"));
    assert_eq!(c.object_count(), 1, "only the orphan goes");
}

#[test]
fn an_upload_that_outlives_its_term_is_never_committed() {
    let c = Cluster::start();
    let (old, extent) = c.with_one_extent();
    let held = c.metas[&old].bucket.hold(Call::Stored);
    let engine = c.metas[&old].engine.clone();
    let id = extent.clone();
    let tier = thread::spawn(move || engine.tier_extent(&id));
    held.wait();
    c.cut(&old);
    let new = c.leader_without(&old);
    // To the new leader the upload is an orphan.
    assert_eq!(c.metas[&new].engine.sweep_objects().unwrap(), 1);
    c.heal(&old);
    c.make_leader(&old);
    held.release();
    let tiered = tier.join().unwrap();
    c.assert_readable(&old, &format!("tier: {tiered:?}"));
    assert!(tiered.is_err(), "committed a swept upload: {tiered:?}");
}
