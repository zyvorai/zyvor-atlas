// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Placement by the room data nodes report, and the near-full and full limits
//! (`docs/NATIVE_METADATA.md`, "Near-full and full limits"). The devices only pretend to have
//! the room they report.

use std::sync::Arc;

use atlas_native::{
    device::{BlockStore, FileDevice},
    EngineConfig, FailureDomain, MetaBackend, NativeEngine, NativeError, Node, Space,
};

const CELL: usize = 4096;
const CELLS: usize = 200;
const TOTAL: u64 = 1 << 30;

#[derive(Debug)]
struct Device {
    inner: FileDevice,
    free: u64,
    pool: u64,
}

impl BlockStore for Device {
    fn append(&self, fence: u64, data: &[u8]) -> Result<u64, NativeError> {
        BlockStore::append(&self.inner, fence, data)
    }
    fn write_at(&self, fence: u64, offset: u64, data: &[u8]) -> Result<(), NativeError> {
        BlockStore::write_at(&self.inner, fence, offset, data)
    }
    fn read_exact_at(&self, offset: u64, len: usize) -> Result<Vec<u8>, NativeError> {
        self.inner.read_exact_at(offset, len)
    }
    fn len(&self) -> Result<u64, NativeError> {
        BlockStore::len(&self.inner)
    }
    fn space(&self) -> Result<Option<Space>, NativeError> {
        Ok(Some(Space {
            free: self.free,
            total: TOTAL,
            pool: self.pool,
        }))
    }
}

/// One node per entry of `used`, that percentage of its room used.
fn open(root: &std::path::Path, used: &[u64], set: impl FnOnce(&mut EngineConfig)) -> NativeEngine {
    let mut c = EngineConfig::new(root);
    c.extent_bytes = CELL;
    set(&mut c);
    let stores = used
        .iter()
        .enumerate()
        .map(|(i, used)| {
            let i = i + 1;
            let node = Node {
                id: format!("n{i}"),
                failure_domain: FailureDomain {
                    zone: "z".into(),
                    rack: format!("r{i}"),
                    host: format!("h{i}"),
                },
                free_bytes: TOTAL,
                healthy: true,
            };
            let device = Device {
                inner: FileDevice::open(root.join(format!("n{i}.data"))).unwrap(),
                free: TOTAL - TOTAL * used / 100,
                pool: i as u64,
            };
            (node, vec![Arc::new(device) as Arc<dyn BlockStore>])
        })
        .collect();
    NativeEngine::open_with_devices(c, stores, MetaBackend::Local).unwrap()
}

fn write(e: &NativeEngine) -> Result<(), NativeError> {
    let v = e.create_volume("v", (CELLS * CELL) as u64)?;
    e.write(&v, 0, &vec![7u8; CELLS * CELL])
}

fn cells(e: &NativeEngine, n: usize) -> Vec<u64> {
    (1..=n)
        .map(|i| e.device_len(&format!("n{i}")).unwrap() / CELL as u64)
        .collect()
}

fn limits(c: &mut EngineConfig) {
    c.nearfull_percent = Some(85);
    c.full_percent = Some(95);
}

#[test]
fn a_near_full_node_takes_data_only_when_it_is_needed() {
    let td = tempfile::tempdir().unwrap();
    let e = open(td.path(), &[90, 10, 10, 10], limits);
    write(&e).unwrap();
    assert_eq!(cells(&e, 4), [0, 200, 200, 200]);

    let td = tempfile::tempdir().unwrap();
    let e = open(td.path(), &[90, 10, 10], limits);
    write(&e).unwrap();
    assert_eq!(cells(&e, 3), [200, 200, 200]);
}

#[test]
fn a_full_node_takes_no_data_and_the_write_says_so() {
    let td = tempfile::tempdir().unwrap();
    let e = open(td.path(), &[96, 10, 10, 10], limits);
    write(&e).unwrap();
    assert_eq!(cells(&e, 4), [0, 200, 200, 200]);

    let td = tempfile::tempdir().unwrap();
    let e = open(td.path(), &[96, 10, 10], limits);
    assert!(matches!(
        write(&e),
        Err(NativeError::NoSpace {
            needed: 3,
            found: 2
        })
    ));
}

#[test]
fn without_limits_a_full_node_is_still_offered_data() {
    let td = tempfile::tempdir().unwrap();
    let e = open(td.path(), &[96, 10, 10], |_| {});
    write(&e).unwrap();
    assert_eq!(cells(&e, 3), [200, 200, 200]);
}

#[test]
fn spread_placement_weighs_nodes_by_the_room_they_report() {
    let td = tempfile::tempdir().unwrap();
    // Configured alike, one with a tenth of the room of the others.
    let e = open(td.path(), &[90, 0, 0, 0], |c| c.spread_placement = true);
    write(&e).unwrap();
    let got = cells(&e, 4);
    assert_eq!(got.iter().sum::<u64>(), 3 * CELLS as u64, "{got:?}");
    // An even share would be 150.
    assert!(got[0] < 75, "{got:?}");
}

#[test]
fn limits_out_of_order_are_refused() {
    for (near, full) in [(Some(0), None), (None, Some(101)), (Some(96), Some(95))] {
        let mut c = EngineConfig::new(tempfile::tempdir().unwrap().path());
        c.nearfull_percent = near;
        c.full_percent = full;
        assert!(matches!(
            NativeEngine::open(c, Vec::new()),
            Err(NativeError::Invalid(_))
        ));
    }
}
