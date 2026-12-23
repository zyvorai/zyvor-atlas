// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Install checks behind `GET /doctor`: things a deployment needs that otherwise only show up at
//! first use (default RBD pool, object store, pool mirroring, StorageClasses,
//! VolumeSnapshotClasses). Read-only, bounded, and never fatal: startup only logs the result.

use std::fmt::Display;
use std::future::Future;
use std::time::Duration;

use atlas_api_types::{StorageClassInfo, StoragePool};
use atlas_common::config::CephDriverMode;
use atlas_driver_k8s::rook::RookCrStatus;
use serde::Serialize;
use serde_json::{json, Value};

use crate::routes::util::{default_rbd_pool, CEPH_BACKEND_ID};
use crate::state::AppState;

/// Upper bound for each probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// The StorageClass `POST /buckets` claims from when the request names none.
const BUCKET_STORAGE_CLASS: &str = "zyvor-rgw-bucket";
/// The VolumeSnapshotClass scheduled snapshots, backups and the gRPC edge use.
const RBD_SNAPSHOT_CLASS: &str = "zyvor-rbd-snapclass";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    /// An optional feature will not work, or the check could not be made.
    Warn,
    /// A default provisioning path will fail.
    Fail,
    /// Not applicable to this deployment.
    Skip,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub id: &'static str,
    pub status: Status,
    pub reason: String,
    /// What to do about it; absent when nothing needs doing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

fn check(id: &'static str, status: Status, reason: impl Into<String>) -> Check {
    Check {
        id,
        status,
        reason: reason.into(),
        fix: None,
    }
}

impl Check {
    fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }
}

async fn bounded<T, E: Display>(f: impl Future<Output = Result<T, E>>) -> Result<T, String> {
    match tokio::time::timeout(PROBE_TIMEOUT, f).await {
        Ok(r) => r.map_err(|e| e.to_string()),
        Err(_) => Err("probe timed out".into()),
    }
}

fn pool_check(pool: &str, pools: &Result<Vec<StoragePool>, String>) -> Check {
    const ID: &str = "default_rbd_pool";
    match pools {
        Err(e) => check(ID, Status::Warn, format!("could not list Ceph pools: {e}"))
            .fix("Check that the gateway can reach Ceph (ceph.conf, keyring, monitors)."),
        Ok(list) if list.iter().any(|p| p.name == pool) => {
            check(ID, Status::Ok, format!("default RBD pool '{pool}' exists"))
        }
        Ok(list) => {
            let rbd: Vec<&str> = list
                .iter()
                .filter(|p| p.kind == "rbd")
                .map(|p| p.name.as_str())
                .collect();
            let found = if rbd.is_empty() {
                "none".to_string()
            } else {
                rbd.join(", ")
            };
            check(
                ID,
                Status::Fail,
                format!("default RBD pool '{pool}' does not exist (RBD pools found: {found})"),
            )
            .fix(format!(
                "Set ATLAS_CEPH_DEFAULT_RBD_POOL (Helm: ceph.defaultRbdPool) to an existing RBD pool, or create '{pool}'."
            ))
        }
    }
}

/// `info` is `rbd mirror pool info`; `None` when the default pool was not found.
fn mirroring_check(pool: &str, info: Option<Result<Value, String>>) -> Check {
    const ID: &str = "rbd_mirroring";
    let enable = format!(
        "Only needed for DR: set spec.mirroring on the CephBlockPool (or run `rbd mirror pool enable {pool} image`) and add a peer, see docs/DR.md."
    );
    match info {
        None => check(ID, Status::Skip, "the default RBD pool was not found"),
        Some(Err(e)) => check(
            ID,
            Status::Warn,
            format!("could not read mirroring state of pool '{pool}': {e}"),
        )
        .fix(enable),
        Some(Ok(v)) => {
            let mode = v["mode"].as_str().unwrap_or("disabled");
            if mode == "disabled" {
                check(
                    ID,
                    Status::Warn,
                    format!("RBD mirroring is not enabled on pool '{pool}'"),
                )
                .fix(enable)
            } else if v["peers"].as_array().is_none_or(|p| p.is_empty()) {
                check(
                    ID,
                    Status::Warn,
                    format!("pool '{pool}' has mirroring mode '{mode}' but no peer cluster"),
                )
                .fix("Exchange a bootstrap token with the DR cluster, see docs/DR.md.")
            } else {
                check(
                    ID,
                    Status::Ok,
                    format!("pool '{pool}' is mirrored (mode '{mode}')"),
                )
            }
        }
    }
}

fn object_store_check(
    namespace: &str,
    stores: &Result<Vec<RookCrStatus>, String>,
    classes: &Result<Vec<StorageClassInfo>, String>,
) -> Check {
    const ID: &str = "object_store";
    let create =
        "Create a CephObjectStore (Rook) and its bucket StorageClass; buckets fail without them.";
    let stores = match stores {
        Ok(s) => s,
        Err(e) => {
            return check(
                ID,
                Status::Warn,
                format!("could not list CephObjectStores in '{namespace}': {e}"),
            )
            .fix("Check that Rook is installed, ATLAS_ROOK_NAMESPACE is right and the gateway may list cephobjectstores.")
        }
    };
    if stores.is_empty() {
        return check(
            ID,
            Status::Fail,
            format!("there is no object store in namespace '{namespace}'"),
        )
        .fix(create);
    }
    if !stores
        .iter()
        .any(|s| matches!(s.phase.as_deref(), Some("Ready" | "Connected")))
    {
        return check(ID, Status::Warn, "no CephObjectStore is Ready yet")
            .fix("Inspect `kubectl describe cephobjectstore` and the Rook operator log.");
    }
    match classes {
        Ok(list) if !list.iter().any(|c| c.name == BUCKET_STORAGE_CLASS) => check(
            ID,
            Status::Fail,
            format!("bucket StorageClass '{BUCKET_STORAGE_CLASS}' does not exist"),
        )
        .fix(create),
        Ok(_) => check(ID, Status::Ok, "an object store is Ready"),
        Err(e) => check(
            ID,
            Status::Warn,
            format!("an object store is Ready but StorageClasses could not be listed: {e}"),
        ),
    }
}

fn storage_class_check(classes: &Result<Vec<StorageClassInfo>, String>) -> Check {
    const ID: &str = "storage_classes";
    let block = atlas_policy::DEFAULT_BLOCK_SC;
    let file = atlas_policy::DEFAULT_FILE_SC;
    let list = match classes {
        Ok(l) => l,
        Err(e) => {
            return check(
                ID,
                Status::Warn,
                format!("could not list StorageClasses: {e}"),
            )
            .fix("Check the gateway's ClusterRole allows listing storageclasses.")
        }
    };
    let has = |name: &str| list.iter().any(|c| c.name == name);
    let fix = "Install Ceph CSI and create the StorageClasses (see deploy/rook-ceph-lab/).";
    match (has(block), has(file)) {
        (true, true) => check(ID, Status::Ok, format!("'{block}' and '{file}' exist")),
        (true, false) => check(
            ID,
            Status::Warn,
            format!("StorageClass '{file}' is missing; shared (RWX) volumes will fail"),
        )
        .fix(fix),
        (false, _) => check(
            ID,
            Status::Fail,
            format!(
                "StorageClass '{block}' is missing; volumes without an explicit class will fail"
            ),
        )
        .fix(fix),
    }
}

fn snapshot_class_check(classes: &Result<Vec<String>, String>) -> Check {
    const ID: &str = "volume_snapshot_classes";
    let fix = format!(
        "Install the CSI snapshot CRDs and snapshot-controller, then create VolumeSnapshotClass '{RBD_SNAPSHOT_CLASS}'."
    );
    match classes {
        Err(e) => check(
            ID,
            Status::Fail,
            format!("could not list VolumeSnapshotClasses: {e}"),
        )
        .fix(fix),
        Ok(l) if l.iter().any(|n| n == RBD_SNAPSHOT_CLASS) => {
            check(ID, Status::Ok, format!("'{RBD_SNAPSHOT_CLASS}' exists"))
        }
        Ok(_) => check(
            ID,
            Status::Fail,
            format!("VolumeSnapshotClass '{RBD_SNAPSHOT_CLASS}' is missing; snapshots and backups will fail"),
        )
        .fix(fix),
    }
}

async fn ceph_checks(s: &AppState) -> Vec<Check> {
    let pool = default_rbd_pool();
    // Not `driver_for`: another backend's pools say nothing about Ceph.
    let Some(driver) = s.drivers.get(CEPH_BACKEND_ID) else {
        return ["default_rbd_pool", "rbd_mirroring"]
            .map(|id| check(id, Status::Skip, "no Ceph driver is registered"))
            .into();
    };
    let pools = bounded(driver.list_pools()).await;
    let found = pools
        .as_ref()
        .is_ok_and(|l| l.iter().any(|p| p.name == pool));
    let info = if found {
        Some(bounded(driver.ceph_pool_mirror_info(&pool)).await)
    } else {
        None
    };
    let mut out = vec![pool_check(&pool, &pools), mirroring_check(&pool, info)];
    if s.config.ceph_driver_mode == CephDriverMode::Fake {
        for c in &mut out {
            c.reason.push_str(" (fake Ceph driver: fixture data)");
        }
    }
    out
}

async fn kubernetes_checks(s: &AppState) -> Vec<Check> {
    let Some(k8s) = &s.k8s else {
        return ["object_store", "storage_classes", "volume_snapshot_classes"]
            .map(|id| {
                check(
                    id,
                    Status::Warn,
                    "not checked: no Kubernetes cluster is attached",
                )
                .fix("Run the gateway in the cluster or set KUBECONFIG.")
            })
            .into();
    };
    let ns = &s.config.rook_namespace;
    let (stores, classes, snapshot_classes) = tokio::join!(
        bounded(k8s.list_ceph_object_stores(ns)),
        bounded(k8s.list_storage_classes()),
        bounded(k8s.list_volume_snapshot_classes()),
    );
    vec![
        object_store_check(ns, &stores, &classes),
        storage_class_check(&classes),
        snapshot_class_check(&snapshot_classes),
    ]
}

/// Where the control plane's own backups go, when they are turned on.
async fn state_backup_check() -> Check {
    const ID: &str = "state_backup";
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    if var("ATLAS_STATE_BACKUP_SECS").parse::<u64>().unwrap_or(0) == 0 {
        return check(ID, Status::Skip, "state backup is off");
    }
    let fix = "Point ATLAS_STATE_BACKUP_ENDPOINT / _BUCKET / _ACCESS_KEY / _SECRET_KEY at a reachable S3 object store.";
    let (endpoint, bucket) = (
        var("ATLAS_STATE_BACKUP_ENDPOINT"),
        var("ATLAS_STATE_BACKUP_BUCKET"),
    );
    if endpoint.is_empty() || bucket.is_empty() {
        return check(
            ID,
            Status::Fail,
            "state backup is on but has no endpoint or bucket",
        )
        .fix(fix);
    }
    let region = std::env::var("ATLAS_STATE_BACKUP_REGION").unwrap_or_else(|_| "us-east-1".into());
    let target = atlas_driver_rgw::S3Target::new(
        &endpoint,
        &region,
        &bucket,
        &var("ATLAS_STATE_BACKUP_ACCESS_KEY"),
        &var("ATLAS_STATE_BACKUP_SECRET_KEY"),
    );
    match target {
        Err(e) => check(
            ID,
            Status::Fail,
            format!("invalid state backup target: {e}"),
        )
        .fix(fix),
        Ok(s3) => match tokio::time::timeout(PROBE_TIMEOUT, s3.bucket_exists()).await {
            Ok(true) => check(ID, Status::Ok, "the state backup bucket is reachable"),
            _ => check(
                ID,
                Status::Warn,
                "the state backup bucket is missing or its endpoint is unreachable",
            )
            .fix(fix),
        },
    }
}

/// Run every check. Probes live backends, so only platform operators may trigger it over HTTP.
pub async fn run_checks(s: &AppState) -> Vec<Check> {
    let (mut checks, kubernetes, backup) =
        tokio::join!(ceph_checks(s), kubernetes_checks(s), state_backup_check());
    checks.extend(kubernetes);
    checks.push(backup);
    checks
}

/// Count of checks per status.
pub fn summarize(checks: &[Check]) -> Value {
    let n = |status: Status| checks.iter().filter(|c| c.status == status).count();
    json!({
        "ok": n(Status::Ok),
        "warn": n(Status::Warn),
        "fail": n(Status::Fail),
        "skip": n(Status::Skip),
    })
}

/// Log the check results once, off the startup path: nothing here delays or fails startup.
pub fn spawn_startup_log(s: AppState) {
    tokio::spawn(async move {
        let checks = run_checks(&s).await;
        for c in &checks {
            if matches!(c.status, Status::Warn | Status::Fail) {
                tracing::warn!(
                    check = c.id,
                    status = ?c.status,
                    fix = c.fix.as_deref().unwrap_or(""),
                    "install check: {}",
                    c.reason
                );
            }
        }
        tracing::info!(summary = %summarize(&checks), "install checks done (see atlasctl doctor)");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(name: &str) -> StorageClassInfo {
        StorageClassInfo {
            name: name.into(),
            provisioner: "rook-ceph.rbd.csi.ceph.com".into(),
            reclaim_policy: None,
            volume_binding_mode: None,
            allow_volume_expansion: None,
            is_ceph: true,
            backend_type: None,
            labels: Default::default(),
        }
    }

    #[test]
    fn a_missing_default_pool_fails_with_a_fix() {
        let c = pool_check("rbd-nvme-prod", &Ok(Vec::new()));
        assert_eq!(c.status, Status::Fail);
        assert!(c.fix.unwrap().contains("ATLAS_CEPH_DEFAULT_RBD_POOL"));
    }

    #[test]
    fn mirroring_reports_disabled_peerless_and_healthy() {
        let status = |v: Value| mirroring_check("p", Some(Ok(v))).status;
        assert_eq!(status(json!({ "mode": "disabled" })), Status::Warn);
        assert_eq!(
            status(json!({ "mode": "image", "peers": [] })),
            Status::Warn
        );
        assert_eq!(
            status(json!({ "mode": "image", "peers": [{}] })),
            Status::Ok
        );
        assert_eq!(mirroring_check("p", None).status, Status::Skip);
    }

    #[test]
    fn an_object_store_needs_a_ready_store_and_its_bucket_class() {
        let ready = Ok(vec![RookCrStatus {
            name: "s".into(),
            phase: Some("Ready".into()),
        }]);
        let none = Ok(Vec::new());
        let with = Ok(vec![class(BUCKET_STORAGE_CLASS)]);
        let without = Ok(Vec::new());
        assert_eq!(object_store_check("ns", &none, &with).status, Status::Fail);
        assert_eq!(
            object_store_check("ns", &ready, &without).status,
            Status::Fail
        );
        assert_eq!(object_store_check("ns", &ready, &with).status, Status::Ok);
    }

    #[test]
    fn missing_classes_are_reported() {
        let block = Ok(vec![class(atlas_policy::DEFAULT_BLOCK_SC)]);
        assert_eq!(storage_class_check(&block).status, Status::Warn);
        assert_eq!(storage_class_check(&Ok(Vec::new())).status, Status::Fail);
        assert_eq!(snapshot_class_check(&Ok(Vec::new())).status, Status::Fail);
        assert_eq!(
            snapshot_class_check(&Ok(vec![RBD_SNAPSHOT_CLASS.into()])).status,
            Status::Ok
        );
    }
}
