// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! The `diskutil` property lists the macOS driver and agent parse.
#![no_main]

use atlas_driver_macos::parse::{parse_info, parse_layout};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: (Vec<u8>, Vec<u8>)| {
    let (list, apfs) = input;
    let _ = parse_info(&list);
    let _ = parse_layout(&list, &apfs);
});
