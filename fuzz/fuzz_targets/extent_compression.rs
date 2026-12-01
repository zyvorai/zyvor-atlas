// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Extent compression: any stored bytes must be refused or decompressed to the length asked for,
//! and what the engine compresses must come back unchanged.
#![no_main]

use atlas_native::compress::{compress, decompress};
use libfuzzer_sys::fuzz_target;

/// Longer than an extent in the tests, short enough to keep the fuzzer fast.
const MAX_RAW: usize = 1 << 20;

fuzz_target!(|input: (u32, Vec<u8>)| {
    let (len, bytes) = input;
    let raw_len = len as usize % (MAX_RAW + 1);
    if let Ok(out) = decompress(&bytes, raw_len) {
        assert_eq!(out.len(), raw_len);
    }
    if let Some(stored) = compress(&bytes) {
        assert_eq!(
            decompress(&stored, bytes.len()).expect("own output"),
            bytes
        );
    }
});
