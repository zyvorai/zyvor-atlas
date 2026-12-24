// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! `VolumeGroupSnapshot` (`groupsnapshot.storage.k8s.io/v1`): one snapshot of every PVC a label
//! selector matches. The snapshot controller and the CSI driver do the work; the members appear as
//! ordinary `VolumeSnapshot`s owned by the group (docs/SNAPSHOTS.md).

use std::collections::BTreeMap;

use k8s_openapi::api::core::v1::PersistentVolumeClaim;
use kube::api::{DeleteParams, ListParams, PostParams};
use kube::core::{ApiResource, DynamicObject, GroupVersionKind};
use kube::Api;
use serde_json::{json, Value};

use crate::{list_all, K8sDriver, K8sError, PvcSummary};

const GROUP: &str = "groupsnapshot.storage.k8s.io";
/// Label on the group snapshots Atlas created; only those are deleted by Atlas.
pub const MANAGED_LABEL: &str = "zyvor.dev/managed-by-atlas";
/// The id of the Atlas schedule that created a group snapshot; retention only deletes these.
pub const SCHEDULE_LABEL: &str = "zyvor.dev/schedule";

#[derive(Debug, Clone, serde::Serialize)]
pub struct GroupSnapshotClass {
    pub name: String,
    pub driver: String,
    pub deletion_policy: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct GroupSnapshot {
    pub namespace: String,
    pub name: String,
    pub class: Option<String>,
    pub match_labels: BTreeMap<String, String>,
    /// `status.readyToUse`; `None` until the controller reports it.
    pub ready: Option<bool>,
    pub content_name: Option<String>,
    pub created_at: Option<String>,
    pub error: Option<String>,
    pub managed_by_atlas: bool,
    /// The schedule that created it, if one did.
    pub schedule_id: Option<String>,
    /// `metadata.creationTimestamp`.
    pub requested_at: Option<String>,
    /// Deletion was requested but the object is still there.
    pub deleting: bool,
}

/// One `VolumeSnapshot` belonging to a group; a PVC is restored from it like from any other.
#[derive(Debug, Clone, serde::Serialize)]
pub struct GroupSnapshotMember {
    pub snapshot: String,
    pub pvc: Option<String>,
    pub ready: Option<bool>,
    pub restore_size: Option<String>,
}

fn resource(group: &str, kind: &str, plural: &str) -> ApiResource {
    ApiResource::from_gvk_with_plural(&GroupVersionKind::gvk(group, "v1", kind), plural)
}

fn group_resource() -> ApiResource {
    resource(GROUP, "VolumeGroupSnapshot", "volumegroupsnapshots")
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_string)
}

fn group_snapshot(obj: DynamicObject) -> GroupSnapshot {
    let spec = &obj.data["spec"];
    let status = &obj.data["status"];
    let match_labels = spec["source"]["selector"]["matchLabels"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| Some((k.clone(), text(v)?)))
        .collect();
    GroupSnapshot {
        class: text(&spec["volumeGroupSnapshotClassName"]),
        match_labels,
        ready: status["readyToUse"].as_bool(),
        content_name: text(&status["boundVolumeGroupSnapshotContentName"]),
        created_at: text(&status["creationTime"]),
        error: text(&status["error"]["message"]),
        managed_by_atlas: obj
            .metadata
            .labels
            .as_ref()
            .is_some_and(|l| l.contains_key(MANAGED_LABEL)),
        schedule_id: obj
            .metadata
            .labels
            .as_ref()
            .and_then(|l| l.get(SCHEDULE_LABEL).cloned()),
        requested_at: obj
            .metadata
            .creation_timestamp
            .as_ref()
            .map(|t| t.0.to_string()),
        deleting: obj.metadata.deletion_timestamp.is_some(),
        namespace: obj.metadata.namespace.unwrap_or_default(),
        name: obj.metadata.name.unwrap_or_default(),
    }
}

impl K8sDriver {
    fn group_snapshot_api(&self, ns: &str) -> Api<DynamicObject> {
        Api::namespaced_with(self.client.clone(), ns, &group_resource())
    }

    fn group_class_api(&self) -> Api<DynamicObject> {
        let ar = resource(
            GROUP,
            "VolumeGroupSnapshotClass",
            "volumegroupsnapshotclasses",
        );
        Api::all_with(self.client.clone(), &ar)
    }

    /// The cluster's VolumeGroupSnapshotClasses. A 404 means the CRDs are not installed.
    pub async fn list_volume_group_snapshot_classes(
        &self,
    ) -> Result<Vec<GroupSnapshotClass>, K8sError> {
        let items = list_all(&self.group_class_api(), 500).await?;
        Ok(items
            .into_iter()
            .map(|c| GroupSnapshotClass {
                driver: text(&c.data["driver"]).unwrap_or_default(),
                deletion_policy: text(&c.data["deletionPolicy"]).unwrap_or_default(),
                name: c.metadata.name.unwrap_or_default(),
            })
            .collect())
    }

    /// PVCs in `ns` carrying every one of `match_labels`, which must not be empty.
    pub async fn list_pvcs_by_labels(
        &self,
        ns: &str,
        match_labels: &BTreeMap<String, String>,
    ) -> Result<Vec<PvcSummary>, K8sError> {
        let selector = match_labels
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(",");
        let api: Api<PersistentVolumeClaim> = Api::namespaced(self.client.clone(), ns);
        let list = api.list(&ListParams::default().labels(&selector)).await?;
        Ok(list.items.into_iter().map(PvcSummary::from).collect())
    }

    pub async fn create_volume_group_snapshot(
        &self,
        ns: &str,
        name: &str,
        class: &str,
        match_labels: &BTreeMap<String, String>,
        schedule_id: Option<&str>,
    ) -> Result<GroupSnapshot, K8sError> {
        let mut obj = DynamicObject::new(name, &group_resource());
        obj.metadata.namespace = Some(ns.to_string());
        let mut labels = BTreeMap::from([(MANAGED_LABEL.to_string(), "true".to_string())]);
        if let Some(id) = schedule_id {
            labels.insert(SCHEDULE_LABEL.into(), id.into());
        }
        obj.metadata.labels = Some(labels);
        obj.data = json!({ "spec": {
            "volumeGroupSnapshotClassName": class,
            "source": { "selector": { "matchLabels": match_labels } }
        }});
        let created = self
            .group_snapshot_api(ns)
            .create(&PostParams::default(), &obj)
            .await?;
        Ok(group_snapshot(created))
    }

    /// Group snapshots of one namespace, or of all of them.
    pub async fn list_volume_group_snapshots(
        &self,
        ns: Option<&str>,
    ) -> Result<Vec<GroupSnapshot>, K8sError> {
        let api = match ns {
            Some(ns) => self.group_snapshot_api(ns),
            None => Api::all_with(self.client.clone(), &group_resource()),
        };
        let items = list_all(&api, 500).await?;
        Ok(items.into_iter().map(group_snapshot).collect())
    }

    pub async fn get_volume_group_snapshot(
        &self,
        ns: &str,
        name: &str,
    ) -> Result<Option<GroupSnapshot>, K8sError> {
        let found = self.group_snapshot_api(ns).get_opt(name).await?;
        Ok(found.map(group_snapshot))
    }

    /// The member VolumeSnapshots of a group.
    pub async fn volume_group_snapshot_members(
        &self,
        ns: &str,
        name: &str,
    ) -> Result<Vec<GroupSnapshotMember>, K8sError> {
        let ar = resource(
            "snapshot.storage.k8s.io",
            "VolumeSnapshot",
            "volumesnapshots",
        );
        let api: Api<DynamicObject> = Api::namespaced_with(self.client.clone(), ns, &ar);
        let items = list_all(&api, 500).await?;
        Ok(items
            .into_iter()
            .filter(|s| {
                s.metadata
                    .owner_references
                    .iter()
                    .flatten()
                    .any(|o| o.kind == "VolumeGroupSnapshot" && o.name == name)
            })
            .map(|s| GroupSnapshotMember {
                pvc: text(&s.data["spec"]["source"]["persistentVolumeClaimName"]),
                ready: s.data["status"]["readyToUse"].as_bool(),
                restore_size: text(&s.data["status"]["restoreSize"]),
                snapshot: s.metadata.name.unwrap_or_default(),
            })
            .collect())
    }

    /// Delete a group snapshot; the controller removes its members according to the class's
    /// deletion policy. One that is already gone counts as deleted.
    pub async fn delete_volume_group_snapshot(&self, ns: &str, name: &str) -> Result<(), K8sError> {
        match self
            .group_snapshot_api(ns)
            .delete(name, &DeleteParams::default())
            .await
        {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(e)) if e.code == 404 => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}
