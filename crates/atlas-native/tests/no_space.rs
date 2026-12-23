// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Writes refused because data nodes have no room say so, and `statfs` reports the room there
//! is. Devices here only pretend to be full; `tests/full_disk.rs` uses a full filesystem.

use std::{
    io,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        mpsc::{channel, Receiver, Sender},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use atlas_native::{
    device::{BlockStore, FileDevice},
    ec::EcScheme,
    EngineConfig, FailureDomain, MetaBackend, NativeEngine, NativeError, Node, Space,
};

const EXTENT: usize = 64 << 10;
const WORKS: u8 = 0;
const FULL: u8 = 1;
const BROKEN: u8 = 2;

#[derive(Debug)]
struct Device {
    inner: FileDevice,
    state: Arc<AtomicU8>,
    /// What [`BlockStore::space`] answers; `u64::MAX` for a device that cannot tell.
    free: Arc<AtomicU64>,
}

impl Device {
    fn refuse(&self) -> Result<(), NativeError> {
        match self.state.load(Ordering::SeqCst) {
            FULL => Err(io::Error::from_raw_os_error(libc::ENOSPC).into()),
            BROKEN => Err(io::Error::other("broken").into()),
            _ => Ok(()),
        }
    }
}

impl BlockStore for Device {
    fn append(&self, fence: u64, data: &[u8]) -> Result<u64, NativeError> {
        self.refuse()?;
        BlockStore::append(&self.inner, fence, data)
    }
    fn write_at(&self, fence: u64, offset: u64, data: &[u8]) -> Result<(), NativeError> {
        self.refuse()?;
        BlockStore::write_at(&self.inner, fence, offset, data)
    }
    fn read_exact_at(&self, offset: u64, len: usize) -> Result<Vec<u8>, NativeError> {
        self.inner.read_exact_at(offset, len)
    }
    fn len(&self) -> Result<u64, NativeError> {
        BlockStore::len(&self.inner)
    }
    fn space(&self) -> Result<Option<Space>, NativeError> {
        let free = self.free.load(Ordering::SeqCst);
        Ok((free != u64::MAX).then_some(Space {
            free,
            total: 0,
            pool: 1,
        }))
    }
}

struct Cluster {
    engine: NativeEngine,
    states: Vec<Arc<AtomicU8>>,
    free: Vec<Arc<AtomicU64>>,
    volume: String,
    _root: tempfile::TempDir,
}

impl Cluster {
    /// `n` nodes, three replicas.
    fn new(n: usize, retry_after: Duration) -> Self {
        Self::with(n, retry_after, None)
    }

    fn with(n: usize, retry_after: Duration, erasure: Option<EcScheme>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut c = EngineConfig::new(root.path());
        c.extent_bytes = EXTENT;
        c.node_retry_after = retry_after;
        c.erasure = erasure;
        c.erasure_min_bytes = 0;
        let (mut states, mut free) = (Vec::new(), Vec::new());
        let stores = (1..=n)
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
                let device = Device {
                    inner: FileDevice::open(root.path().join(format!("n{i}.data"))).unwrap(),
                    state: Arc::new(AtomicU8::new(WORKS)),
                    free: Arc::new(AtomicU64::new(1 << 30)),
                };
                states.push(device.state.clone());
                free.push(device.free.clone());
                (node, vec![Arc::new(device) as Arc<dyn BlockStore>])
            })
            .collect();
        let engine = NativeEngine::open_with_devices(c, stores, MetaBackend::Local).unwrap();
        let volume = engine.create_volume("v", 8 * EXTENT as u64).unwrap();
        Self {
            engine,
            states,
            free,
            volume,
            _root: root,
        }
    }

    fn set(&self, nodes: &[usize], state: u8) {
        for &i in nodes {
            self.states[i].store(state, Ordering::SeqCst);
        }
    }

    fn write(&self) -> Result<(), NativeError> {
        self.engine.write(&self.volume, 0, &[7u8; EXTENT])
    }
}

const LONG: Duration = Duration::from_secs(600);

#[test]
fn full_nodes_make_a_write_fail_for_lack_of_space() {
    for full in [&[0, 1, 2][..], &[2], &[0, 2]] {
        let c = Cluster::new(3, LONG);
        c.set(full, FULL);
        let found = 3 - full.len();
        // Asked twice: the second time the full nodes are backed off and not even tried.
        for attempt in 0..2 {
            assert!(
                matches!(
                    c.write(),
                    Err(NativeError::NoSpace { needed: 3, found: f }) if f == found
                ),
                "{full:?} attempt {attempt}"
            );
        }
    }
}

#[test]
fn other_failures_are_not_called_lack_of_space() {
    let c = Cluster::new(3, LONG);
    c.set(&[1], BROKEN);
    for _ in 0..2 {
        assert!(matches!(
            c.write(),
            Err(NativeError::InsufficientReplicas { .. })
        ));
    }
    // Space would not be enough: two of four are broken and only two others exist.
    let c = Cluster::new(4, LONG);
    c.set(&[0, 1], BROKEN);
    c.set(&[2], FULL);
    for _ in 0..2 {
        assert!(matches!(
            c.write(),
            Err(NativeError::InsufficientReplicas { .. })
        ));
    }
}

#[test]
fn a_node_that_had_room_again_is_no_longer_counted_as_full() {
    let retry = Duration::from_millis(50);
    let c = Cluster::new(3, retry);
    c.set(&[0], FULL);
    assert!(matches!(c.write(), Err(NativeError::NoSpace { .. })));
    c.set(&[0], WORKS);
    thread::sleep(retry * 2);
    c.write().unwrap();
    c.set(&[0], BROKEN);
    assert!(matches!(
        c.write(),
        Err(NativeError::InsufficientReplicas { .. })
    ));
}

/// Each node's device length.
fn lengths(c: &Cluster) -> Vec<u64> {
    (1..=c.states.len())
        .map(|i| c.engine.device_len(&format!("n{i}")).unwrap())
        .collect()
}

fn failed_writes_reuse_what_they_wrote(erasure: Option<EcScheme>, cells: usize) {
    let retry = Duration::from_millis(20);
    // What one node holds of one cell: a copy, or half of it as a shard of 2+1.
    let part = erasure.map_or(EXTENT, |_| EXTENT / 2) as u64;
    let c = Cluster::with(3, retry, erasure);
    let data: Vec<u8> = (0..cells * EXTENT)
        .map(|i| ((i * 31) ^ (i >> 9)) as u8)
        .collect();
    c.set(&[0], FULL);
    for attempt in 0..8 {
        thread::sleep(retry * 2);
        assert!(
            c.engine.write(&c.volume, 0, &data).is_err(),
            "attempt {attempt}"
        );
    }
    // However often it was tried, the healthy nodes hold no more than one write of it.
    let most = cells as u64 * part;
    let grown = lengths(&c);
    for used in &grown[1..] {
        assert!(*used > 0 && *used <= most, "{grown:?}, at most {most}");
    }
    c.set(&[0], WORKS);
    thread::sleep(retry * 2);
    c.engine.write(&c.volume, 0, &data).unwrap();
    assert_eq!(c.engine.read(&c.volume, 0, data.len()).unwrap(), data);
    assert_eq!(lengths(&c)[1..], [most, most]);
    // Ranges now in use are not handed out again: another write leaves the first intact.
    let other = c.engine.create_volume("other", data.len() as u64).unwrap();
    c.engine.write(&other, 0, &vec![9u8; data.len()]).unwrap();
    assert_eq!(c.engine.read(&c.volume, 0, data.len()).unwrap(), data);
    assert_eq!(
        c.engine.read(&other, 0, data.len()).unwrap(),
        vec![9u8; data.len()]
    );
}

#[test]
fn a_failed_write_does_not_use_up_more_space_each_time_it_is_retried() {
    failed_writes_reuse_what_they_wrote(None, 1);
    failed_writes_reuse_what_they_wrote(None, 4);
    failed_writes_reuse_what_they_wrote(Some(EcScheme::new(2, 1).unwrap()), 1);
}

#[test]
fn statfs_reports_the_room_on_the_data_nodes() {
    // The answer is cached, so each state has its own cluster.
    let available = |free: &[u64]| {
        let c = Cluster::new(free.len(), LONG);
        for (slot, f) in c.free.iter().zip(free) {
            slot.store(*f, Ordering::SeqCst);
        }
        c.engine.create_fs_as("f".into(), "fs").unwrap();
        c.engine.fs_statfs("f").unwrap().available_bytes
    };
    assert_eq!(available(&[900, 900, 900]), Some(900));
    assert_eq!(available(&[900, 900, 900, 900]), Some(1200));
    assert_eq!(available(&[900, 900, 5]), Some(5));
    assert_eq!(available(&[0, 0, 0]), Some(0));
    // One node that cannot tell leaves the whole unknown.
    assert_eq!(available(&[900, 900, u64::MAX]), None);
}

/// Runs between a node's own steps, so that two writes interleave the same way every time.
type Hook = Box<dyn FnOnce() + Send>;

/// A device whose behaviour one test scripts by the first byte written: `HELD` writes wait to
/// be let through and then succeed, and what [`Script::refuse`] names fails as a full device.
#[derive(Debug)]
struct Scripted {
    inner: FileDevice,
    script: Arc<Script>,
}

const HELD: u8 = b'H';

#[derive(Default)]
struct Script {
    /// Writes of these first bytes are refused for lack of space.
    refuse: Mutex<Vec<u8>>,
    /// Every write fails, and not for lack of space.
    broken: AtomicBool,
    /// Told when a held write has arrived, and what it then waits for.
    held: Mutex<Option<(Sender<()>, Receiver<()>)>>,
    /// Run when the engine probes the device, as it does after a write to it failed.
    on_probe: Mutex<Option<Hook>>,
    /// Run before the next write.
    on_write: Mutex<Option<Hook>>,
}

impl std::fmt::Debug for Script {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Script")
    }
}

impl Scripted {
    fn gate(&self, data: &[u8]) -> Result<(), NativeError> {
        // The held write meets nothing else a test scripts.
        if data.first() == Some(&HELD) {
            let held = self.script.held.lock().unwrap().take();
            if let Some((arrived, go)) = held {
                arrived.send(()).unwrap();
                go.recv_timeout(Duration::from_secs(10)).unwrap();
            }
            return Ok(());
        }
        let hook = self.script.on_write.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        if self.script.broken.load(Ordering::SeqCst) {
            return Err(io::Error::other("broken").into());
        }
        let refused = data
            .first()
            .is_some_and(|b| self.script.refuse.lock().unwrap().contains(b));
        if refused {
            return Err(io::Error::from_raw_os_error(libc::ENOSPC).into());
        }
        Ok(())
    }
}

impl BlockStore for Scripted {
    fn append(&self, fence: u64, data: &[u8]) -> Result<u64, NativeError> {
        self.gate(data)?;
        BlockStore::append(&self.inner, fence, data)
    }
    fn write_at(&self, fence: u64, offset: u64, data: &[u8]) -> Result<(), NativeError> {
        self.gate(data)?;
        BlockStore::write_at(&self.inner, fence, offset, data)
    }
    fn read_exact_at(&self, offset: u64, len: usize) -> Result<Vec<u8>, NativeError> {
        self.inner.read_exact_at(offset, len)
    }
    fn len(&self) -> Result<u64, NativeError> {
        BlockStore::len(&self.inner)
    }
    fn probe(&self) -> Result<Option<String>, NativeError> {
        let hook = self.script.on_probe.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        Ok(None)
    }
}

struct ScriptedCluster {
    engine: Arc<NativeEngine>,
    scripts: Vec<Arc<Script>>,
    volume: String,
    _root: tempfile::TempDir,
}

impl ScriptedCluster {
    /// `n` nodes, three replicas, and failed nodes stay backed off for the whole test.
    fn new(n: usize) -> Self {
        let root = tempfile::tempdir().unwrap();
        let scripts: Vec<Arc<Script>> = (0..n).map(|_| Arc::default()).collect();
        let nodes = scripts
            .iter()
            .enumerate()
            .map(|(i, script)| {
                let device = Scripted {
                    inner: FileDevice::open(root.path().join(format!("d{i}.data"))).unwrap(),
                    script: script.clone(),
                };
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
                (node, Arc::new(device) as Arc<dyn BlockStore>)
            })
            .collect();
        let mut cfg = EngineConfig::new(root.path());
        cfg.extent_bytes = EXTENT;
        cfg.node_retry_after = LONG;
        let engine = Arc::new(NativeEngine::open_with(cfg, nodes, MetaBackend::Local).unwrap());
        let volume = engine.create_volume("v", 16 * EXTENT as u64).unwrap();
        Self {
            engine,
            scripts,
            volume,
            _root: root,
        }
    }

    fn write(&self, cell: usize, byte: u8) -> Result<(), NativeError> {
        self.engine
            .write(&self.volume, (cell * EXTENT) as u64, &vec![byte; EXTENT])
    }

    /// Starts a write that reaches node `i` and stays there until the returned hook runs, which
    /// returns once the write has succeeded.
    fn held_write(&self, i: usize) -> Hook {
        let (arrived, has_arrived) = channel();
        let (go, may_go) = channel();
        *self.scripts[i].held.lock().unwrap() = Some((arrived, may_go));
        let (engine, volume) = (self.engine.clone(), self.volume.clone());
        let writer = thread::spawn(move || engine.write(&volume, 0, &vec![HELD; EXTENT]));
        has_arrived.recv_timeout(Duration::from_secs(10)).unwrap();
        Box::new(move || {
            go.send(()).unwrap();
            writer.join().unwrap().unwrap();
        })
    }
}

#[track_caller]
fn assert_no_space(result: Result<(), NativeError>) {
    assert!(
        matches!(result, Err(NativeError::NoSpace { .. })),
        "{result:?}"
    );
}

/// Another write succeeds on the node between its refusing one for lack of space and the engine
/// backing it off.
#[test]
fn a_write_refused_for_space_says_so_though_another_then_succeeds_on_the_node() {
    let c = ScriptedCluster::new(3);
    let release = c.held_write(0);
    c.scripts[0].refuse.lock().unwrap().push(b'A');
    *c.scripts[0].on_probe.lock().unwrap() = Some(release);
    assert_no_space(c.write(1, b'A'));
}

/// A node left out of a placement because it was full takes an older write while that
/// placement's other writes are under way.
#[test]
fn a_node_left_out_as_full_still_counts_when_it_recovers_during_the_write() {
    let c = ScriptedCluster::new(4);
    // Nodes are picked in id order: 0, 1, 2, and 3 as the spare.
    let release = c.held_write(0);
    c.scripts[0].refuse.lock().unwrap().push(b'A');
    // Node 0 refuses this one, which the spare takes.
    c.write(1, b'A').unwrap();
    c.scripts[1].broken.store(true, Ordering::SeqCst);
    *c.scripts[2].on_write.lock().unwrap() = Some(release);
    assert_no_space(c.write(2, b'C'));
}
