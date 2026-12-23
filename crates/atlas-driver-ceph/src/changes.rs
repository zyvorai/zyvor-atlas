// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Samples the data in an `rbd export-diff --from-snap A pool/image@B -` stream (format: see
//! [`crate::dedup`]) for the block-volume ransomware assessment.
//!
//! The diff carries its data inline, so bytes that are not examined still have to be read past.
//! When the size of the change is known in advance, the examined chunks are spread evenly over
//! what will be read; otherwise they are simply the first ones, in offset order.

use atlas_api_types::{BlockChangeOptions, BlockChangeSample};
use atlas_driver_core::block_sample::{account, ENTROPY_BLOCK};
use atlas_driver_core::DriverError;
use tokio::io::{AsyncRead, AsyncReadExt};

const HEADER: &[u8] = b"rbd diff v1\n";
const MAX_CHUNK: u64 = 1 << 20;

fn io(e: std::io::Error) -> DriverError {
    DriverError::Parse(format!("rbd export-diff stream: {e}"))
}

/// Both names must be plain RBD snapshot names, and different.
pub(crate) fn check_snaps(from: &str, to: &str) -> Result<(), DriverError> {
    let ok = |s: &str| crate::cmd::rbd_name_ok(s) && !s.starts_with('-');
    if !ok(from) || !ok(to) || from == to {
        return Err(DriverError::Backend(
            "invalid: `from` and `to` must be two different RBD snapshot names".into(),
        ));
    }
    Ok(())
}

/// Read a diff stream into `sample`. `sample.changed_bytes` (if already set) spreads the analysis.
/// `sample.complete` is set only if the stream ended and nothing was skipped, so a caller that
/// drops this future on a timeout is left with an honest partial sample.
pub async fn sample_export_diff<R: AsyncRead + Unpin>(
    r: &mut R,
    sample: &mut BlockChangeSample,
    opts: BlockChangeOptions,
) -> Result<(), DriverError> {
    let block = ENTROPY_BLOCK as u64;
    // Small enough that a tight budget is still cut into many pieces.
    let chunk = (opts.max_bytes / 64 / block * block).clamp(block, MAX_CHUNK);
    let share = match sample.changed_bytes {
        Some(total) if total > 0 => {
            (opts.max_bytes as f64 / total.min(opts.max_read_bytes).max(1) as f64).min(1.0)
        }
        _ => 1.0,
    };
    let mut zeroed = 0u64;

    let mut header = [0u8; HEADER.len()];
    r.read_exact(&mut header).await.map_err(io)?;
    if header != *HEADER {
        return Err(DriverError::Parse("not an `rbd diff v1` stream".into()));
    }
    loop {
        match r.read_u8().await.map_err(io)? {
            b'e' => {
                sample.complete = sample.examined_bytes == sample.read_bytes;
                return Ok(());
            }
            b'f' | b't' => {
                let n = r.read_u32_le().await.map_err(io)?;
                if n > 4096 {
                    return Err(DriverError::Parse(format!(
                        "rbd diff: snapshot name of {n} bytes"
                    )));
                }
                let mut name = vec![0u8; n as usize];
                r.read_exact(&mut name).await.map_err(io)?;
            }
            b's' => {
                r.read_u64_le().await.map_err(io)?;
            }
            b'z' => {
                let _offset = r.read_u64_le().await.map_err(io)?;
                zeroed = zeroed.saturating_add(r.read_u64_le().await.map_err(io)?);
                // The extent listing may already have counted these.
                sample.zeroed_bytes = sample.zeroed_bytes.max(zeroed);
            }
            b'w' => {
                let _offset = r.read_u64_le().await.map_err(io)?;
                let mut left = r.read_u64_le().await.map_err(io)?;
                while left > 0 {
                    if sample.read_bytes >= opts.max_read_bytes
                        || sample.examined_bytes >= opts.max_bytes
                    {
                        return Ok(());
                    }
                    let want = left.min(chunk).min(opts.max_read_bytes - sample.read_bytes);
                    let mut buf = vec![0u8; want as usize];
                    r.read_exact(&mut buf).await.map_err(io)?;
                    left -= want;
                    sample.read_bytes += want;
                    if (sample.examined_bytes as f64) < share * sample.read_bytes as f64 {
                        let n = want.min(opts.max_bytes - sample.examined_bytes);
                        account(sample, &buf[..n as usize]);
                    }
                }
            }
            other => {
                return Err(DriverError::Parse(format!(
                    "rbd diff: unknown record tag 0x{other:02x}"
                )))
            }
        }
    }
}

/// Total `(data, zeroed)` bytes from `rbd diff --format json`; `None` if the shape is not the
/// expected array of extents.
pub(crate) fn parse_diff_extents(v: &serde_json::Value) -> Option<(u64, u64)> {
    v.as_array()?
        .iter()
        .try_fold((0u64, 0u64), |(data, zero), e| {
            let len = e.get("length")?.as_u64()?;
            let exists = match e.get("exists")? {
                serde_json::Value::Bool(b) => *b,
                serde_json::Value::String(s) => s == "true",
                _ => return None,
            };
            Some(if exists {
                (data.saturating_add(len), zero)
            } else {
                (data, zero.saturating_add(len))
            })
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stream(data: &[u8]) -> Vec<u8> {
        let mut v = HEADER.to_vec();
        v.push(b'w');
        v.extend_from_slice(&0u64.to_le_bytes());
        v.extend_from_slice(&(data.len() as u64).to_le_bytes());
        v.extend_from_slice(data);
        v.push(b'e');
        v
    }

    fn opts(max_bytes: u64, max_read_bytes: u64) -> BlockChangeOptions {
        BlockChangeOptions {
            max_bytes,
            max_read_bytes,
            max_secs: 60,
        }
    }

    async fn run(data: &[u8], total: Option<u64>, o: BlockChangeOptions) -> BlockChangeSample {
        let mut s = BlockChangeSample {
            changed_bytes: total,
            ..Default::default()
        };
        sample_export_diff(&mut stream(data).as_slice(), &mut s, o)
            .await
            .unwrap();
        s
    }

    #[tokio::test]
    async fn a_small_diff_is_read_completely() {
        let s = run(&[7u8; 8192], Some(8192), opts(1 << 20, 1 << 20)).await;
        assert!(s.complete);
        assert_eq!((s.read_bytes, s.examined_bytes), (8192, 8192));
        assert_eq!(s.high_entropy_bytes, 0);
    }

    #[tokio::test]
    async fn a_known_total_spreads_the_budget_over_the_whole_diff() {
        let data = vec![7u8; 64 * 4096];
        let s = run(&data, Some(data.len() as u64), opts(4096 * 8, 1 << 30)).await;
        assert!(!s.complete);
        assert_eq!(s.examined_bytes, 4096 * 8);
        assert!(s.read_bytes > data.len() as u64 / 2, "{s:?}");
    }

    #[tokio::test]
    async fn the_read_ceiling_stops_the_scan() {
        let s = run(&[7u8; 64 * 4096], None, opts(1 << 30, 4 * 4096)).await;
        assert!(!s.complete);
        assert_eq!(s.read_bytes, 4 * 4096);
    }

    #[test]
    fn extent_listing_splits_data_from_discards() {
        let v = serde_json::json!([
            {"offset": 0, "length": 10, "exists": "true"},
            {"offset": 10, "length": 4, "exists": "false"},
        ]);
        assert_eq!(parse_diff_extents(&v), Some((10, 4)));
        assert_eq!(parse_diff_extents(&serde_json::json!({})), None);
    }
}
