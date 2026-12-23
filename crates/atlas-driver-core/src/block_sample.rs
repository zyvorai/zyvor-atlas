// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Entropy accounting over changed block data, for the block-volume ransomware assessment.
//!
//! High byte entropy means "looks encrypted **or** compressed"; the two cannot be told apart here.

use atlas_api_types::BlockChangeSample;

/// Block size entropy is measured over; shorter pieces are too small to judge.
pub const ENTROPY_BLOCK: usize = 4096;
/// Bits per byte above which a block counts as high entropy (same threshold as atlas-native).
pub const HIGH_ENTROPY: f64 = 7.5;

/// Shannon entropy in bits per byte (0..=8).
pub fn shannon_entropy(block: &[u8]) -> f64 {
    let mut counts = [0u32; 256];
    for &b in block {
        counts[usize::from(b)] += 1;
    }
    let len = block.len() as f64;
    counts.iter().filter(|&&c| c > 0).fold(0.0, |h, &c| {
        let p = f64::from(c) / len;
        h - p * p.log2()
    })
}

/// Add one piece of changed data to `sample`.
pub fn account(sample: &mut BlockChangeSample, data: &[u8]) {
    sample.examined_bytes += data.len() as u64;
    for block in data.as_chunks::<ENTROPY_BLOCK>().0 {
        if block.iter().all(|&b| b == 0) {
            continue;
        }
        sample.scored_bytes += ENTROPY_BLOCK as u64;
        if shannon_entropy(block) > HIGH_ENTROPY {
            sample.high_entropy_bytes += ENTROPY_BLOCK as u64;
        }
    }
}
