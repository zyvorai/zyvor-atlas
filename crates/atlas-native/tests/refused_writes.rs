// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! A write the metadata refuses has already put its copies on the data nodes. Their space is
//! reused, so trying again and again does not fill the devices.

use std::sync::Arc;

use atlas_native::{
    engine::NewNode, BlockStore, EngineConfig, FailureDomain, FileDevice, FsQuota, MetaBackend,
    NativeEngine, NativeError, Node, NodeType, ROOT_INO,
};

const EXTENT: usize = 64 << 10;

fn cluster(root: &std::path::Path, concurrent: bool) -> (NativeEngine, Vec<Arc<FileDevice>>) {
    let mut c = EngineConfig::new(root);
    c.extent_bytes = EXTENT;
    c.concurrent_commits = concurrent;
    let mut devices = Vec::new();
    let stores = (1..=3)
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
            let device = Arc::new(FileDevice::open(root.join(format!("n{i}.data"))).unwrap());
            devices.push(device.clone());
            (node, vec![device as Arc<dyn BlockStore>])
        })
        .collect();
    let engine = NativeEngine::open_with_devices(c, stores, MetaBackend::Local).unwrap();
    (engine, devices)
}

fn used(devices: &[Arc<FileDevice>]) -> Vec<u64> {
    devices
        .iter()
        .map(|d| BlockStore::len(d.as_ref()).unwrap())
        .collect()
}

#[test]
fn writes_over_a_quota_do_not_use_up_the_devices() {
    for concurrent in [false, true] {
        // Whole cells, and a write that starts inside one.
        for within in [0, 100] {
            let root = tempfile::tempdir().unwrap();
            let (e, devices) = cluster(root.path(), concurrent);
            e.create_fs_as("f".into(), "fs").unwrap();
            let file = NewNode {
                name: "a".into(),
                op_id: "op-a".into(),
                kind: NodeType::File,
                target: None,
                rdev: 0,
                mode: 0o644,
                create_mode: None,
                uid: 0,
                gid: 0,
            };
            let a = e.fs_mknode("f", ROOT_INO, file).unwrap().ino;
            let quota = FsQuota {
                max_bytes: Some(EXTENT as u64),
                max_inodes: None,
            };
            e.fs_set_quota("f", quota).unwrap();
            e.write_file("f", a, 0, &[1; EXTENT]).unwrap();

            let at = (EXTENT + within) as u64;
            let data = vec![2; 2 * EXTENT];
            let refused = || e.write_file("f", a, at, &data).unwrap_err();
            let first = refused();
            assert!(matches!(first, NativeError::Metadata(_)), "{first}");
            let after_one = used(&devices);
            for _ in 0..10 {
                refused();
            }
            assert_eq!(
                used(&devices),
                after_one,
                "concurrent={concurrent} within={within}"
            );

            // A write that is allowed takes that space.
            e.fs_set_quota("f", FsQuota::default()).unwrap();
            e.write_file("f", a, at, &data).unwrap();
            assert_eq!(used(&devices), after_one);
            assert_eq!(e.read_file("f", a, 0, EXTENT).unwrap(), [1; EXTENT]);
            assert_eq!(e.read_file("f", a, at, data.len()).unwrap(), data);
        }
    }
}
