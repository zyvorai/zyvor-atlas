// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Volume-full alerts, and the usage refresh for backends that nothing else rescans.
//!
//! Alerts only report: no volume is ever expanded from here.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use atlas_api_types::{StorageVolume, VolumeKind};
use atlas_driver_core::StorageDriver;
use serde_json::json;
use sqlx::AnyPool;

/// Volume utilization thresholds (`used_bytes / size_bytes`).
const VOLUME_WARN: f64 = 0.85;
const VOLUME_CRITICAL: f64 = 0.95;

const ALERT_PREFIX: &str = "alert_volume_full_";

/// Shortest time between two usage refreshes: a listing can be expensive on a large backend.
const MIN_REFRESH_SECS: u64 = 300;
/// Longest one backend may take to list before the refresh moves on.
const REFRESH_TIMEOUT: Duration = Duration::from_secs(120);

/// Whether `size_bytes` is a limit the volume can fill. Native filesystems and ZFS datasets report
/// their current usage as their size, so they would always look full.
fn has_size_limit(v: &StorageVolume) -> bool {
    v.size_bytes > 0
        && !(v.kind == VolumeKind::Filesystem
            && (v.id.starts_with("vol_native_fs_") || v.id.starts_with("vol_zfs_")))
}

/// Raise or clear the near-full alert of every volume. A volume whose usage is unknown keeps the
/// alert it has: one failed measurement must not resolve it and page again on the next one.
pub(crate) async fn evaluate(pool: &AnyPool) -> Result<()> {
    let mut open: HashSet<String> = atlas_inventory::alerts::list(pool, Some("open"))
        .await?
        .into_iter()
        .filter(|a| a.id.starts_with(ALERT_PREFIX))
        .map(|a| a.id)
        .collect();
    for v in atlas_inventory::list_volumes(pool).await? {
        let id = format!("{ALERT_PREFIX}{}", v.id);
        if !has_size_limit(&v) || v.state == "deleting" {
            continue;
        }
        let Some(used) = v.used_bytes else {
            open.remove(&id);
            continue;
        };
        let ratio = used as f64 / v.size_bytes as f64;
        if ratio < VOLUME_WARN {
            continue;
        }
        open.remove(&id);
        let severity = if ratio >= VOLUME_CRITICAL {
            "critical"
        } else {
            "warning"
        };
        atlas_inventory::alerts::upsert_open(
            pool,
            &id,
            severity,
            "monitor",
            "volume",
            &v.id,
            "Volume near full",
            &format!("Volume {} is {:.0}% full", v.name, ratio * 100.0),
            &json!({ "used_bytes": used, "size_bytes": v.size_bytes, "ratio": ratio }),
        )
        .await?;
    }
    // What is left recovered, lost its size limit, is being deleted or is gone.
    for id in open {
        atlas_inventory::alerts::resolve(pool, &id).await?;
    }
    Ok(())
}

/// Update `used_bytes` of the volumes already in the inventory from one listing of `driver`.
/// Unlike discovery it adds, resizes and removes nothing. Returns how many rows changed.
pub async fn refresh_usage(pool: &AnyPool, driver: &dyn StorageDriver) -> Result<u64> {
    let backend_id = driver.backend_id();
    let listing = tokio::time::timeout(REFRESH_TIMEOUT, driver.discover())
        .await
        .with_context(|| format!("usage listing of {backend_id} timed out"))?
        .with_context(|| format!("usage listing of {backend_id} failed"))?;
    let measured: HashMap<String, i64> = listing
        .volumes
        .into_iter()
        .filter_map(|v| Some((v.backend_native_id?, v.used_bytes?)))
        .collect();
    let mut updated = 0;
    for (native, used) in measured {
        updated +=
            atlas_inventory::set_volume_used_by_native(pool, backend_id, &native, used).await?;
    }
    Ok(updated)
}

/// Periodically refresh usage for `drivers`, one backend at a time, on the leader only. Meant for
/// backends without periodic discovery. `interval_secs == 0` disables it.
pub fn spawn_usage_refresh(
    pool: AnyPool,
    drivers: Vec<Arc<dyn StorageDriver>>,
    interval_secs: u64,
    is_leader: Arc<AtomicBool>,
) {
    if interval_secs == 0 || drivers.is_empty() {
        return;
    }
    let every = Duration::from_secs(interval_secs.max(MIN_REFRESH_SECS));
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // The first tick is immediate, and startup discovery has only just run.
        tick.tick().await;
        loop {
            tick.tick().await;
            if !is_leader.load(Ordering::Relaxed) {
                continue;
            }
            for driver in &drivers {
                if let Err(e) = refresh_usage(&pool, driver.as_ref()).await {
                    tracing::warn!("volume usage refresh failed: {e:#}");
                }
            }
        }
    });
}
