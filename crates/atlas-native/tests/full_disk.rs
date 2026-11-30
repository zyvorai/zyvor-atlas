// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! A data node on a really full filesystem. Needs a small one of its own, which it fills, so it
//! is ignored by default: mount a tmpfs of a few MiB and run
//! `ATLAS_FULL_DISK_DIR=/that/mount cargo test -p atlas-native --test full_disk -- --ignored`.
#![cfg(target_os = "linux")]

use std::{
    ffi::CString,
    fs::{self, File},
    io::Write,
    net::TcpListener,
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::Duration,
};

use atlas_native::{BlockStore, DataNodeServer, NativeError, RemoteDevice};

/// Filling more than this is taken to mean the directory is not a disposable one.
const MAX_FREE: u64 = 64 << 20;

fn free_bytes(dir: &Path) -> u64 {
    let path = CString::new(dir.as_os_str().as_bytes()).unwrap();
    // SAFETY: `statvfs` is plain data, so all zeros is a value of it.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `path` is a C string and `s` is writable for the duration of the call.
    assert_eq!(unsafe { libc::statvfs(path.as_ptr(), &mut s) }, 0);
    s.f_bavail as u64 * s.f_frsize as u64
}

fn fill(dir: &Path) {
    assert!(
        free_bytes(dir) <= MAX_FREE,
        "{} has more than {MAX_FREE} bytes free; use a small filesystem of its own",
        dir.display()
    );
    let mut ballast = File::create(dir.join("ballast")).unwrap();
    for chunk in [64 << 10, 4 << 10, 1] {
        let bytes = vec![0xaau8; chunk];
        while ballast.write_all(&bytes).is_ok() {}
    }
    let probe = dir.join("probe");
    assert!(
        fs::write(&probe, b"x").is_err(),
        "the filesystem is not full"
    );
    let _ = fs::remove_file(probe);
}

fn start(root: &Path) -> (DataNodeServer, RemoteDevice) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let node = DataNodeServer::start("n1", root, listener).unwrap();
    let device = RemoteDevice::new(node.local_addr(), Duration::from_secs(5));
    (node, device)
}

#[test]
#[ignore = "fills ATLAS_FULL_DISK_DIR"]
fn a_new_term_overwrites_freed_space_on_a_full_disk_even_after_restarts() {
    let dir = PathBuf::from(std::env::var("ATLAS_FULL_DISK_DIR").expect("ATLAS_FULL_DISK_DIR"));
    let root = dir.join("node");
    let (mut node, device) = start(&root);
    device.append(1, &[1u8; 8192]).unwrap();
    fill(&dir);

    // A new leader writes into a range that was freed.
    device.write_at(2, 0, &[2u8; 4096]).unwrap();
    assert_eq!(node.fence(), 2);
    // Appending still needs space, and says that is why.
    assert!(matches!(
        device.append(2, &[9u8; 1 << 20]),
        Err(NativeError::Full(_))
    ));
    assert!(device.space().unwrap().unwrap().free < 1 << 20);
    assert!(node
        .render_metrics()
        .unwrap()
        .contains("atlas_native_data_no_space_total{node=\"n1\"} 1"));

    // Restarts with the disk still full, at the same term and at later ones.
    for (term, next) in [(2u64, 3u64), (3, 4), (4, 4), (4, 5)] {
        node.shutdown();
        drop(node);
        let (restarted, device) = start(&root);
        node = restarted;
        assert_eq!(node.fence(), term);
        assert!(matches!(
            device.write_at(term - 1, 0, &[9u8; 4096]),
            Err(NativeError::Fenced { current }) if current == term
        ));
        device.write_at(next, 0, &[next as u8; 4096]).unwrap();
        assert_eq!(
            device.read_exact_at(0, 4096).unwrap(),
            vec![next as u8; 4096]
        );
        assert_eq!(device.read_exact_at(4096, 4096).unwrap(), vec![1u8; 4096]);
    }

    // Space comes back: later terms are recorded and survive as before.
    fs::remove_file(dir.join("ballast")).unwrap();
    node.shutdown();
    drop(node);
    let (mut node, device) = start(&root);
    assert!(device.space().unwrap().unwrap().free > 1 << 20);
    device.write_at(6, 0, &[6u8; 4096]).unwrap();
    node.shutdown();
    drop(node);
    assert_eq!(start(&root).0.fence(), 6);
}
