// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! The binaries' logger when its log cannot be written.
#![cfg(target_os = "linux")]

use std::{fs::File, process::Command};

/// Runs itself again with stderr on a full device.
#[test]
fn logging_to_a_full_device_does_not_panic() {
    const CHILD: &str = "ATLAS_LOGGING_FULL_LOG";
    if std::env::var_os(CHILD).is_some() {
        atlas_native_fuse::logging::init("info", std::io::stderr);
        tracing::error!("nowhere to go");
        return;
    }
    let full = File::options().write(true).open("/dev/full").unwrap();
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "logging_to_a_full_device_does_not_panic",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .env_remove("RUST_LOG")
        .stderr(full)
        .status()
        .unwrap();
    assert!(status.success(), "{status}");
}
