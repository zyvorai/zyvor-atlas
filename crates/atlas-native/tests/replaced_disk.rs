// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! A data disk that is replaced or wiped: it gets no writes until rejoined, and then takes
//! them again without anything stored on it being trusted.

use std::{
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use atlas_native::{
    data_node::{DataNodeServer, RemoteDevice},
    raw::{PreadIo, RawDevice},
    BlockStore, EngineConfig, FailureDomain, FileDevice, GrantKey, MetaBackend, NativeEngine,
    NativeError, Node,
};

const E: usize = 4096;

fn node(i: usize) -> Node {
    Node {
        id: format!("n{i}"),
        failure_domain: FailureDomain {
            zone: "z".into(),
            rack: format!("r{i}"),
            host: format!("h{i}"),
        },
        free_bytes: 1 << 30,
        healthy: true,
    }
}

fn cfg(root: &Path) -> EngineConfig {
    let mut c = EngineConfig::new(root.join("meta"));
    c.extent_bytes = E;
    c.node_retry_after = Duration::from_millis(1);
    c
}

fn device_path(root: &Path, i: usize) -> PathBuf {
    root.join(format!("n{i}.data"))
}

fn local(root: &Path) -> NativeEngine {
    let nodes = (1..=3)
        .map(|i| {
            let d: Arc<dyn BlockStore> = Arc::new(FileDevice::open(device_path(root, i)).unwrap());
            (node(i), vec![d])
        })
        .collect();
    NativeEngine::open_with_devices(cfg(root), nodes, MetaBackend::Local).unwrap()
}

fn cell(e: &NativeEngine, v: &str, i: usize) -> Vec<u8> {
    e.read(v, (i * E) as u64, E).unwrap()
}

fn awaiting(e: &NativeEngine) -> Vec<(String, Vec<usize>)> {
    e.node_status()
        .into_iter()
        .filter(|n| !n.awaiting_rejoin.is_empty())
        .map(|n| (n.id, n.awaiting_rejoin))
        .collect()
}

/// Writes and rewrites eight cells; with `reclaim`, the overwritten space is on the free lists.
fn fill(e: &NativeEngine, reclaim: bool) -> String {
    let v = e.create_volume("v", 64 * E as u64).unwrap();
    for i in 0..8 {
        e.write(&v, (i * E) as u64, &[1; E]).unwrap();
        e.write(&v, (i * E) as u64, &[10 + i as u8; E]).unwrap();
    }
    if reclaim {
        e.gc_once().unwrap();
    }
    v
}

fn check_healed(e: &NativeEngine, v: &str) {
    for i in 0..8 {
        assert_eq!(cell(e, v, i), [10 + i as u8; E], "cell {i}");
    }
    // Everything referred to reads back where it is: nothing was left on, or lost to, the
    // replaced device.
    let before = e.render_metrics().unwrap();
    let st = e.repair_once().unwrap();
    assert_eq!(
        (st.replicas_repaired, st.unrecoverable, st.deferred),
        (0, 0, 0),
        "{st:?} after:\n{before}"
    );
}

fn replaced_while_stopped(reclaim: bool) {
    let td = tempfile::tempdir().unwrap();
    let e = local(td.path());
    let v = fill(&e, reclaim);
    drop(e);
    std::fs::remove_file(device_path(td.path(), 2)).unwrap();
    let e = local(td.path());

    // Three nodes, three copies: no write can be stored, and none lands on the empty disk,
    // where it would take space the catalog still refers to.
    for _ in 0..3 {
        let refused = e.write(&v, 20 * E as u64, &[7; E]).unwrap_err();
        assert!(
            matches!(
                refused,
                NativeError::InsufficientReplicas {
                    needed: 3,
                    found: 2
                }
            ),
            "{refused}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(
        std::fs::metadata(device_path(td.path(), 2)).unwrap().len(),
        0
    );
    assert_eq!(awaiting(&e), [("n2".to_string(), vec![0])]);
    let st = e.repair_once().unwrap();
    assert_eq!((st.replicas_repaired, st.unrecoverable), (0, 0), "{st:?}");
    assert_eq!(
        std::fs::metadata(device_path(td.path(), 2)).unwrap().len(),
        0
    );
    assert_eq!(cell(&e, &v, 3), [13; E]);

    let end = e.device_end("n2", 0).unwrap();
    let r = e.rejoin_device("n2", 0, 0).unwrap();
    assert_eq!((r.length_before, r.length), (0, end));
    assert!(r.repair.replicas_repaired >= 8, "{r:?}");
    assert_eq!(r.repair.unrecoverable, 0, "{r:?}");
    assert!(awaiting(&e).is_empty());
    for i in 8..16 {
        e.write(&v, (i * E) as u64, &[i as u8; E]).unwrap();
    }
    check_healed(&e, &v);
    drop(e);
    let e = local(td.path());
    check_healed(&e, &v);
    assert!(awaiting(&e).is_empty());
}

#[test]
fn a_replaced_disk_gets_no_writes_until_rejoined() {
    replaced_while_stopped(true);
}

/// With no free space to reuse every write is an append, which on an empty disk would start at
/// offset 0, on top of what the catalog refers to.
#[test]
fn a_replaced_disk_with_nothing_free_is_not_appended_to() {
    replaced_while_stopped(false);
}

#[test]
fn rejoining_a_sound_device_changes_nothing() {
    let td = tempfile::tempdir().unwrap();
    let e = local(td.path());
    let v = fill(&e, true);
    let len = e.device_len("n2").unwrap();
    let r = e.rejoin_device("n2", 0, 0).unwrap();
    assert_eq!((r.length_before, r.length), (len, len));
    assert_eq!(r.repair.replicas_repaired, 0);
    assert!(e.rejoin_device("n9", 0, 0).is_err());
    assert!(e.rejoin_device("n2", 1, 0).is_err());
    check_healed(&e, &v);
}

fn serve(root: &Path, i: usize, listener: TcpListener) -> DataNodeServer {
    DataNodeServer::start(format!("n{i}"), root.join(format!("dn{i}")), listener).unwrap()
}

/// The data node comes back with an empty disk while the leader keeps running: its first append
/// shows it.
#[test]
fn a_disk_replaced_under_a_running_leader_is_noticed_by_the_append() {
    let td = tempfile::tempdir().unwrap();
    let mut servers: Vec<_> = (1..=3)
        .map(|i| serve(td.path(), i, TcpListener::bind("127.0.0.1:0").unwrap()))
        .collect();
    let addrs: Vec<SocketAddr> = servers.iter().map(DataNodeServer::local_addr).collect();
    let nodes = addrs
        .iter()
        .enumerate()
        .map(|(i, a)| {
            let d: Arc<dyn BlockStore> = Arc::new(RemoteDevice::new(*a, Duration::from_secs(5)));
            (node(i + 1), vec![d])
        })
        .collect();
    let e = NativeEngine::open_with_devices(cfg(td.path()), nodes, MetaBackend::Local).unwrap();
    let v = fill(&e, false);

    servers.remove(1).shutdown();
    std::fs::remove_dir_all(td.path().join("dn2")).unwrap();
    servers.push(serve(td.path(), 2, TcpListener::bind(addrs[1]).unwrap()));

    assert!(e.write(&v, 20 * E as u64, &[7; E]).is_err());
    assert_eq!(awaiting(&e), [("n2".to_string(), vec![0])]);
    // The one append that showed it; nothing refers to it, and no more follow.
    assert_eq!(e.device_len("n2").unwrap(), E as u64);
    std::thread::sleep(Duration::from_millis(5));
    assert!(e.write(&v, 20 * E as u64, &[7; E]).is_err());
    assert_eq!(e.device_len("n2").unwrap(), E as u64);

    let r = e.rejoin_device("n2", 0, 0).unwrap();
    assert_eq!(r.length, 16 * E as u64);
    assert_eq!(r.repair.unrecoverable, 0, "{r:?}");
    e.write(&v, 20 * E as u64, &[7; E]).unwrap();
    assert_eq!(cell(&e, &v, 20), [7; E]);
    check_healed(&e, &v);
}

#[test]
fn lengthening_keeps_what_is_there() {
    let td = tempfile::tempdir().unwrap();
    let file = FileDevice::open(td.path().join("file")).unwrap();
    let raw = RawDevice::open(
        PreadIo::open(&td.path().join("raw")).unwrap(),
        td.path().join("raw.hwm"),
        0,
    )
    .unwrap();
    for d in [&file as &dyn BlockStore, &raw] {
        let at = d.append(0, b"kept").unwrap();
        d.extend(0, 1 << 20).unwrap();
        d.extend(0, 10).unwrap();
        assert_eq!(d.len().unwrap(), 1 << 20);
        assert_eq!(d.read_exact_at(at, 4).unwrap(), b"kept");
        assert_eq!(d.read_exact_at(1 << 19, 4).unwrap(), [0; 4]);
        d.write_at(0, 1 << 19, b"free").unwrap();
        assert!(d.append(0, b"after").unwrap() >= 1 << 20);
    }
    drop((file, raw));
    let file = FileDevice::open(td.path().join("file")).unwrap();
    assert!(file.len().unwrap() > 1 << 20);
}

#[test]
fn a_data_node_lengthens_a_device_only_for_the_current_term_and_with_the_key() {
    let td = tempfile::tempdir().unwrap();
    let key = GrantKey::new(b"0123456789abcdef0123").unwrap();
    let d: Arc<dyn BlockStore> = Arc::new(FileDevice::open(td.path().join("d")).unwrap());
    let dn = DataNodeServer::start_devices_with(
        "n1",
        td.path(),
        vec![d],
        TcpListener::bind("127.0.0.1:0").unwrap(),
        None,
        Some(key.clone()),
    )
    .unwrap();
    let plain = RemoteDevice::new(dn.local_addr(), Duration::from_secs(5));
    assert!(plain.extend(1, 8192).is_err());
    let keyed = RemoteDevice::new(dn.local_addr(), Duration::from_secs(5)).with_grant_key(key);
    keyed.extend(3, 8192).unwrap();
    assert_eq!(keyed.len().unwrap(), 8192);
    assert!(matches!(
        keyed.extend(2, 16384),
        Err(NativeError::Fenced { current: 3 })
    ));
    assert_eq!(keyed.len().unwrap(), 8192);
}
