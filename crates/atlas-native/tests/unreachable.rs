// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Data that cannot be read because its data nodes cannot be reached is reported as that, which
//! a client retries, not as corruption, which it gives up on.

use std::{net::TcpListener, path::Path, sync::Arc, time::Duration};

use atlas_native::{
    ec::EcScheme, BlockStore, DataNodeServer, EngineConfig, FailureDomain, MetaBackend,
    NativeEngine, NativeError, Node, RemoteDevice,
};

const EXTENT: usize = 64 << 10;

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

fn cluster(root: &Path, n: usize, erasure: Option<&str>) -> (Vec<DataNodeServer>, NativeEngine) {
    let servers: Vec<DataNodeServer> = (1..=n)
        .map(|i| {
            let l = TcpListener::bind("127.0.0.1:0").unwrap();
            DataNodeServer::start(format!("n{i}"), root.join(format!("dn{i}")), l).unwrap()
        })
        .collect();
    let stores = servers
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let d: Arc<dyn BlockStore> =
                Arc::new(RemoteDevice::new(s.local_addr(), Duration::from_secs(2)));
            (node(i + 1), d)
        })
        .collect();
    let mut cfg = EngineConfig::new(root.join("meta"));
    cfg.extent_bytes = EXTENT;
    cfg.erasure = erasure.map(|s| s.parse::<EcScheme>().unwrap());
    cfg.erasure_min_bytes = 4096;
    let engine = NativeEngine::open_with(cfg, stores, MetaBackend::Local).unwrap();
    (servers, engine)
}

fn stop_all_and_read(n: usize, erasure: Option<&str>) {
    let td = tempfile::tempdir().unwrap();
    let (mut servers, e) = cluster(td.path(), n, erasure);
    let v = e.create_volume("v", EXTENT as u64).unwrap();
    e.write(&v, 0, &[7; EXTENT]).unwrap();
    for s in &mut servers {
        s.shutdown();
    }
    // The first read finds out; the later ones do not ask nodes already known to be away.
    for _ in 0..4 {
        let err = e.read(&v, 0, EXTENT).unwrap_err();
        assert!(matches!(err, NativeError::Unreachable(_)), "{err:?}");
    }
}

#[test]
fn replicas_that_cannot_be_reached_are_not_corrupt() {
    stop_all_and_read(3, None);
}

#[test]
fn shards_that_cannot_be_reached_are_not_corrupt() {
    stop_all_and_read(6, Some("4+2"));
}
