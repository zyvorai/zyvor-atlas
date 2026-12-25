// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Discovery worker: run a driver's discovery pass and normalize it into the SQLite inventory
//! (PDF §8.1). Emits a `storage.backend.discovered` log event on success.

use std::sync::Arc;

use anyhow::{Context, Result};
use atlas_api_types::StorageVolume;
use atlas_driver_core::StorageDriver;
use sqlx::AnyPool;

/// Summary returned to the caller after a discovery pass.
#[derive(Debug, Clone, serde::Serialize)]
pub struct DiscoverySummary {
    pub backend_id: String,
    pub cluster_id: String,
    pub pools: usize,
    pub osds: usize,
    pub volumes: usize,
}

/// Maps a Ceph **RBD image name** → `(namespace, pvc_name, storage_class)` of the owning PVC.
/// Built by the gateway from cluster PersistentVolumes (see `K8sDriver::rbd_image_owners`) and
/// passed in so `atlas-discovery` stays decoupled from the Kubernetes driver.
///
/// The value is `(namespace, pvc name, storage class, claim is bound)`.
pub type RbdOwners = std::collections::HashMap<String, (String, String, Option<String>, bool)>;

/// Maps a Ceph **pool name** → its precise kind (`"rbd"`/`"cephfs_data"`/`"cephfs_metadata"`/
/// `"rgw"`), as read from live Rook CRs. Built by the gateway (see
/// `K8sDriver::known_rook_pool_kinds`) and passed in so `atlas-discovery` stays decoupled from
/// the Kubernetes driver — mirrors the `RbdOwners` enrichment below.
pub type RookPoolKinds = std::collections::HashMap<String, String>;

/// Attribute a listed volume to the claim that owns its image. Returns whether one was found.
fn attribute(v: &mut StorageVolume, owners: &RbdOwners) -> bool {
    if v.kubernetes_namespace.is_some() {
        return false;
    }
    let Some((ns, pvc, sc, bound)) = owners.get(&v.name) else {
        return false;
    };
    v.kubernetes_namespace = Some(ns.clone());
    v.pvc_name = Some(pvc.clone());
    if v.storage_class_name.is_none() {
        v.storage_class_name = sc.clone();
    }
    // A listing only knows the image exists; Kubernetes knows it is in use.
    if *bound && v.state == "available" {
        v.state = "bound".into();
    }
    true
}

/// Run discovery for one driver and persist the result. When `rbd_owners` is provided, block
/// volumes that the driver couldn't attribute to Kubernetes are enriched with their owning PVC —
/// this is what lets raw `rbd ls` images show up as real VM disks (namespace/PVC) in inventory.
/// When `rook_pool_kinds` is provided, pools whose name matches a live Rook CR are reclassified
/// with the precise kind instead of the driver's own name-heuristic guess.
#[tracing::instrument(skip(pool, driver, rbd_owners, rook_pool_kinds), fields(backend_id = %driver.backend_id()))]
pub async fn run_discovery(
    pool: &AnyPool,
    driver: Arc<dyn StorageDriver>,
    rbd_owners: Option<&RbdOwners>,
    rook_pool_kinds: Option<&RookPoolKinds>,
) -> Result<DiscoverySummary> {
    let backend_id = driver.backend_id().to_string();
    // Taken before listing: anything deleted after this must not be re-inserted from the listing.
    let listed_at = atlas_inventory::listing_mark();
    let mut discovery = driver
        .discover()
        .await
        .with_context(|| format!("discovery failed for backend {backend_id}"))?;

    if let Some(owners) = rbd_owners {
        let mut enriched = 0usize;
        for v in discovery.volumes.iter_mut() {
            if attribute(v, owners) {
                enriched += 1;
            }
        }
        if enriched > 0 {
            tracing::info!(backend = %backend_id, enriched, "discovery.rbd_pvc_correlated");
        }
    }

    if let Some(kinds) = rook_pool_kinds {
        let mut reclassified = 0usize;
        for p in discovery.pools.iter_mut() {
            if let Some(kind) = kinds.get(&p.name) {
                if &p.kind != kind {
                    p.kind = kind.clone();
                    reclassified += 1;
                }
            }
        }
        if reclassified > 0 {
            tracing::info!(backend = %backend_id, reclassified, "discovery.pool_kind_via_rook");
        }
    }

    atlas_inventory::upsert_discovery_since(
        pool,
        &backend_id,
        &discovery,
        !driver.is_fixture(),
        &listed_at,
    )
    .await
    .context("persisting discovery result")?;

    let summary = DiscoverySummary {
        backend_id: backend_id.clone(),
        cluster_id: discovery.cluster.id.clone(),
        pools: discovery.pools.len(),
        osds: discovery.osds.len(),
        volumes: discovery.volumes.len(),
    };
    tracing::info!(
        backend = %summary.backend_id,
        cluster = %summary.cluster_id,
        pools = summary.pools,
        osds = summary.osds,
        volumes = summary.volumes,
        "storage.backend.discovered"
    );
    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use atlas_api_types::{Health, VolumeKind};

    fn listed() -> StorageVolume {
        StorageVolume {
            id: "vol_pool_img".into(),
            cluster_id: None,
            pool_id: None,
            name: "img".into(),
            kind: VolumeKind::Block,
            backend_native_id: Some("rbd:pool/img".into()),
            size_bytes: 1,
            used_bytes: None,
            state: "available".into(),
            health: Health::Ok,
            kubernetes_namespace: None,
            pvc_name: None,
            storage_class_name: None,
        }
    }

    fn owners(bound: bool) -> RbdOwners {
        [("img".into(), ("ns".into(), "claim".into(), None, bound))].into()
    }

    #[test]
    fn a_listed_image_is_bound_only_while_its_claim_is() {
        for (bound, state) in [(true, "bound"), (false, "available")] {
            let mut v = listed();
            assert!(attribute(&mut v, &owners(bound)));
            assert_eq!(v.state, state);
            assert_eq!(v.pvc_name.as_deref(), Some("claim"));
        }
    }
}
