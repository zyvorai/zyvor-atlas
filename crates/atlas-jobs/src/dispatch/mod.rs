// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
mod databridge;
mod dedup;
mod group_snapshots;
mod helpers;
mod image_import;
mod macos;
mod object;
mod rbd;
mod rook;
mod selftest;
mod volumes;
mod zfs;

pub(crate) use group_snapshots::check_pvcs;
pub(crate) use helpers::sha256_hex;

use std::sync::Arc;

use anyhow::Result;
use atlas_driver_core::DriverRegistry;
use atlas_driver_k8s::K8sDriver;
use sqlx::AnyPool;

use crate::spec::JobSpec;

#[tracing::instrument(skip(pool, k8s, drivers, spec), fields(job_id = %job_id, tenant_id = %tenant_id))]
pub(crate) async fn dispatch(
    pool: &AnyPool,
    k8s: &Option<Arc<K8sDriver>>,
    drivers: &Option<Arc<DriverRegistry>>,
    job_id: &str,
    tenant_id: &str,
    spec: JobSpec,
) -> Result<serde_json::Value> {
    match &spec {
        JobSpec::ImageImport { .. } => {
            image_import::dispatch_image_import(pool, drivers, job_id, spec).await
        }
        JobSpec::DedupEstimate { .. } => dedup::dispatch_dedup(pool, drivers, job_id, spec).await,
        JobSpec::RbdCreate { .. }
        | JobSpec::RbdDelete { .. }
        | JobSpec::RbdClone { .. }
        | JobSpec::RbdResize { .. }
        | JobSpec::RbdMigrate { .. }
        | JobSpec::RbdFlatten { .. }
        | JobSpec::RbdQos { .. }
        | JobSpec::CephOsdOp { .. }
        | JobSpec::RbdMirror { .. }
        | JobSpec::RbdSnapshot { .. }
        | JobSpec::RbdRollback { .. }
        | JobSpec::RbdGroupRollback { .. }
        | JobSpec::RbdSnapDelete { .. } => rbd::dispatch_rbd(pool, k8s, tenant_id, spec).await,
        JobSpec::VolumeCreate { .. }
        | JobSpec::VolumeDelete { .. }
        | JobSpec::VolumeExpand { .. }
        | JobSpec::SnapshotCreate { .. }
        | JobSpec::SnapshotDelete { .. }
        | JobSpec::SnapshotClone { .. } => {
            volumes::dispatch_volumes(pool, k8s, tenant_id, spec).await
        }
        JobSpec::GroupSnapshotCreate { .. } | JobSpec::GroupSnapshotDelete { .. } => {
            group_snapshots::dispatch_group_snapshots(k8s, spec).await
        }
        JobSpec::BucketCreate { .. }
        | JobSpec::BackupCreate { .. }
        | JobSpec::RestoreBackup { .. }
        | JobSpec::BackupDelete { .. }
        | JobSpec::BucketDelete { .. } => object::dispatch_object(pool, k8s, tenant_id, spec).await,
        JobSpec::BucketCreateRustfs { .. }
        | JobSpec::BucketDeleteRustfs { .. }
        | JobSpec::RustfsDriveProvision { .. }
        | JobSpec::RustfsInstance { .. } => {
            anyhow::bail!(
                "RustFS job variants are retired; reprovision on Ceph RGW (bkd_ceph_lab) or a generic S3 endpoint"
            )
        }
        JobSpec::CephPoolCreate { .. }
        | JobSpec::CephPoolDelete { .. }
        | JobSpec::CephFilesystemCreate { .. }
        | JobSpec::CephFilesystemDelete { .. }
        | JobSpec::CephObjectStoreCreate { .. }
        | JobSpec::CephObjectStoreDelete { .. }
        | JobSpec::CephOsdAddDevice { .. } => rook::dispatch_rook(pool, k8s, tenant_id, spec).await,
        JobSpec::ZfsPoolCreateFromDevice { .. } | JobSpec::ZfsPoolDestroy { .. } => {
            zfs::dispatch_zfs(pool, k8s, tenant_id, spec).await
        }
        JobSpec::MacosDiskErase { .. }
        | JobSpec::MacosVolumeAdd { .. }
        | JobSpec::MacosVolumeDelete { .. }
        | JobSpec::MacosContainerResize { .. }
        | JobSpec::MacosSnapshotCreate { .. }
        | JobSpec::MacosSnapshotDelete { .. }
        | JobSpec::MacosDiskEject { .. } => macos::dispatch_macos(pool, spec).await,
        JobSpec::S3BackendSelfTest { .. } => selftest::dispatch_selftest(pool, k8s, spec).await,
        JobSpec::SourceDiscover { .. }
        | JobSpec::MigrationAssess { .. }
        | JobSpec::EdgeDbProvision { .. }
        | JobSpec::FullLoad { .. }
        | JobSpec::CdcStart { .. }
        | JobSpec::CdcStop { .. }
        | JobSpec::CdcRestart { .. }
        | JobSpec::ValidateRun { .. }
        | JobSpec::Cutover { .. }
        | JobSpec::Rollback { .. }
        | JobSpec::ObjectMigrate { .. } => databridge::dispatch_databridge(pool, k8s, spec).await,
    }
}
