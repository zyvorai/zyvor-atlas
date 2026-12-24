// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Volumes whose PersistentVolumeClaim has not bound yet. The job that creates a claim waits only
//! briefly for it, so this follows the claim afterwards: it records why it is waiting, marks the
//! volume bound once it is, and failed if the claim is lost or gone.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use atlas_api_types::{Health, StorageVolume};
use atlas_driver_k8s::K8sDriver;
use sqlx::AnyPool;

const INTERVAL: Duration = Duration::from_secs(15);
/// `pending` and `provisioning` are what earlier releases recorded for the same thing.
const WAITING: [&str; 3] = ["creating", "pending", "provisioning"];

/// Run [`reconcile_pending_volumes`] periodically on the leader.
pub fn spawn_pending_volume_reconciler(
    pool: AnyPool,
    k8s: Arc<K8sDriver>,
    is_leader: Arc<AtomicBool>,
) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if !is_leader.load(Ordering::Relaxed) {
                continue;
            }
            if let Err(e) = reconcile_pending_volumes(&pool, &k8s).await {
                tracing::warn!("reconcile pending volumes: {e:#}");
            }
        }
    });
}

/// Bring every volume still waiting on its claim up to date.
pub async fn reconcile_pending_volumes(pool: &AnyPool, k8s: &K8sDriver) -> Result<()> {
    for state in WAITING {
        let volumes =
            atlas_inventory::list_volumes_filtered(pool, Some(state), None, None, None).await?;
        for v in volumes {
            if let Err(e) = reconcile_volume(pool, k8s, &v).await {
                tracing::warn!(volume = %v.id, "check pending volume: {e:#}");
            }
        }
    }
    Ok(())
}

/// Update one claim-backed volume from its claim. A volume that is not waiting on a claim only has
/// any earlier reason cleared.
pub(crate) async fn reconcile_volume(
    pool: &AnyPool,
    k8s: &K8sDriver,
    v: &StorageVolume,
) -> Result<()> {
    let (Some(ns), Some(name)) = (&v.kubernetes_namespace, &v.pvc_name) else {
        return Ok(());
    };
    if !WAITING.contains(&v.state.as_str()) {
        atlas_inventory::set_volume_status_reason(pool, &v.id, None).await?;
        return Ok(());
    }
    // An API error says nothing about the claim: leave the volume as it is.
    let pvc = k8s
        .get_pvc(ns, name)
        .await?
        .filter(|p| p.atlas_volume_id.as_ref().is_none_or(|id| *id == v.id));
    let Some(pvc) = pvc else {
        return fail(pool, v, &format!("PVC {ns}/{name} no longer exists")).await;
    };
    match pvc.phase.as_deref() {
        Some("Bound") => {
            if let Ok(Some((rbd_pool, image))) = k8s.resolve_rbd(ns, name).await {
                let native = format!("rbd:{rbd_pool}/{image}");
                atlas_inventory::set_volume_native_id(pool, &v.id, &native).await?;
            }
            atlas_inventory::set_volume_state(pool, &v.id, "bound").await?;
            atlas_inventory::set_volume_health(pool, &v.id, Health::Ok).await?;
            atlas_inventory::set_volume_status_reason(pool, &v.id, None).await?;
        }
        Some("Lost") => fail(pool, v, &format!("PVC {ns}/{name} lost its volume")).await?,
        _ => {
            if v.state != "creating" {
                atlas_inventory::set_volume_state(pool, &v.id, "creating").await?;
            }
            // Events expire, so a reason seen earlier is kept when there is none now.
            match k8s.pvc_pending_reason(ns, name).await {
                Ok(Some(reason)) => {
                    atlas_inventory::set_volume_status_reason(pool, &v.id, Some(&reason)).await?;
                }
                Ok(None) => {}
                Err(e) => tracing::debug!(volume = %v.id, "no events for {ns}/{name}: {e}"),
            }
        }
    }
    Ok(())
}

async fn fail(pool: &AnyPool, v: &StorageVolume, reason: &str) -> Result<()> {
    atlas_inventory::set_volume_state(pool, &v.id, "failed").await?;
    atlas_inventory::set_volume_status_reason(pool, &v.id, Some(reason)).await?;
    Ok(())
}
