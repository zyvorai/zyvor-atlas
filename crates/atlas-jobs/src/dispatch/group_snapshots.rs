// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Scheduled `VolumeGroupSnapshot`s. Kubernetes is their only record.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::{Context, Result};
use atlas_driver_k8s::K8sDriver;

use super::helpers::require_k8s;
use crate::spec::JobSpec;

/// As the API route allows: a selector that has grown past this is not snapshotted.
const MAX_PVCS: usize = 64;

/// The labels must select 1 to [`MAX_PVCS`] PVCs, all of them bound.
pub(crate) async fn check_pvcs(
    k8s: &K8sDriver,
    namespace: &str,
    match_labels: &BTreeMap<String, String>,
) -> Result<()> {
    let pvcs = k8s.list_pvcs_by_labels(namespace, match_labels).await?;
    if pvcs.is_empty() || pvcs.len() > MAX_PVCS {
        anyhow::bail!(
            "the labels select {} PVCs; a group takes 1 to {MAX_PVCS}",
            pvcs.len()
        );
    }
    if let Some(p) = pvcs.iter().find(|p| p.phase.as_deref() != Some("Bound")) {
        anyhow::bail!("PVC {} is not Bound", p.name);
    }
    Ok(())
}

pub(crate) async fn dispatch_group_snapshots(
    k8s: &Option<Arc<K8sDriver>>,
    spec: JobSpec,
) -> Result<serde_json::Value> {
    match spec {
        JobSpec::GroupSnapshotCreate {
            schedule_id,
            namespace,
            name,
            class,
            match_labels,
        } => {
            let k8s = require_k8s(k8s)?;
            let existing = k8s
                .get_volume_group_snapshot(&namespace, &name)
                .await
                .with_context(|| format!("look up VolumeGroupSnapshot {namespace}/{name}"))?;
            match existing {
                // A retry of this job.
                Some(g) if g.schedule_id.as_deref() == Some(schedule_id.as_str()) => {}
                Some(_) => anyhow::bail!(
                    "VolumeGroupSnapshot {namespace}/{name} already exists and was not created by this schedule"
                ),
                None => {
                    check_pvcs(&k8s, &namespace, &match_labels).await?;
                    k8s.create_volume_group_snapshot(
                        &namespace,
                        &name,
                        &class,
                        &match_labels,
                        Some(&schedule_id),
                    )
                    .await
                    .with_context(|| format!("create VolumeGroupSnapshot {namespace}/{name}"))?;
                }
            }
            Ok(serde_json::json!({ "group_snapshot": format!("{namespace}/{name}") }))
        }
        JobSpec::GroupSnapshotDelete {
            schedule_id,
            namespace,
            name,
        } => {
            let k8s = require_k8s(k8s)?;
            let found = k8s
                .get_volume_group_snapshot(&namespace, &name)
                .await
                .with_context(|| format!("look up VolumeGroupSnapshot {namespace}/{name}"))?;
            // Checked again here: the name may have been reused since the job was queued.
            let deleted = match found {
                Some(g)
                    if g.managed_by_atlas
                        && g.schedule_id.as_deref() == Some(schedule_id.as_str()) =>
                {
                    k8s.delete_volume_group_snapshot(&namespace, &name)
                        .await
                        .with_context(|| {
                            format!("delete VolumeGroupSnapshot {namespace}/{name}")
                        })?;
                    true
                }
                Some(_) => {
                    tracing::warn!(
                        "VolumeGroupSnapshot {namespace}/{name} is not schedule {schedule_id}'s; kept"
                    );
                    false
                }
                None => false,
            };
            Ok(
                serde_json::json!({ "group_snapshot": format!("{namespace}/{name}"), "deleted": deleted }),
            )
        }
        _ => anyhow::bail!("not a group snapshot spec"),
    }
}
