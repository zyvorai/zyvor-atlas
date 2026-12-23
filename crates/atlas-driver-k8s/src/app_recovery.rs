// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Kubernetes side of application recovery points: capture a namespace's manifests and restore
//! them into a namespace that did not exist. Secrets are never read. The only writes outside the
//! new namespace are on VolumeSnapshotContents. Nothing here replaces an existing object.

use std::collections::BTreeMap;

use kube::api::{Patch, PatchParams, PostParams};
use kube::core::{ApiResource, DynamicObject, GroupVersionKind};
use kube::Api;
use serde_json::{json, Map, Value};

use crate::{list_all, K8sDriver, K8sError};

/// Label on everything a recovery point creates or retains.
pub const RECOVERY_POINT_LABEL: &str = "zyvor.dev/recovery-point";
/// The replica count a restored workload had, when it was restored scaled to zero.
pub const ORIGINAL_REPLICAS_ANNOTATION: &str = "zyvor.dev/original-replicas";

/// The captured kinds besides PVCs, in restore order: `(group, version, kind)`. There is no Secret
/// here on purpose.
const KINDS: &[(&str, &str, &str)] = &[
    ("", "v1", "ServiceAccount"),
    ("", "v1", "ConfigMap"),
    ("", "v1", "Service"),
    ("apps", "v1", "Deployment"),
    ("apps", "v1", "StatefulSet"),
];

const SNAPSHOT_GROUP: &str = "snapshot.storage.k8s.io";

/// What was read from a namespace.
#[derive(Debug, Default)]
pub struct NamespaceCapture {
    /// Cleaned manifests, in restore order.
    pub objects: Vec<Value>,
    pub pvcs: Vec<CapturedPvc>,
    /// The namespace's `pod-security.kubernetes.io/*` labels.
    pub namespace_labels: BTreeMap<String, String>,
    /// `Kind/name` of objects left out because a controller or Kubernetes itself creates them.
    pub skipped: Vec<String>,
}

#[derive(Debug)]
pub struct CapturedPvc {
    pub name: String,
    pub bound: bool,
    pub manifest: Value,
}

/// A VolumeSnapshot's bound content, once the snapshot is ready.
#[derive(Debug, Clone)]
pub struct SnapshotContent {
    pub content_name: String,
    pub driver: String,
    pub snapshot_handle: String,
    pub source_volume_mode: Option<String>,
}

#[derive(Debug)]
pub enum SnapshotProgress {
    /// No such VolumeSnapshot.
    Missing,
    /// Not ready; carries the last error the snapshotter reported, if any.
    Waiting(Option<String>),
    Ready(SnapshotContent),
}

fn resource(group: &str, version: &str, kind: &str) -> ApiResource {
    ApiResource::from_gvk(&GroupVersionKind::gvk(group, version, kind))
}

/// Strip what belongs to the source object's identity or cluster allocation. `None` means the
/// object is not captured.
fn clean(api_version: &str, kind: &str, mut obj: Value) -> Option<Value> {
    let root = obj.as_object_mut()?;
    root.remove("status");
    let meta = root.remove("metadata")?;
    let name = meta.get("name")?.as_str()?.to_string();
    let owners = meta
        .get("ownerReferences")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    // A PVC is data: keep it unless it is a Pod's ephemeral volume.
    let managed = if kind == "PersistentVolumeClaim" {
        owners.iter().any(|o| o["kind"] == "Pod")
    } else {
        !owners.is_empty()
    };
    let built_in = matches!(
        (kind, name.as_str()),
        ("ServiceAccount", "default")
            | ("ConfigMap", "kube-root-ca.crt")
            | ("Service", "kubernetes")
    );
    if managed || built_in {
        return None;
    }

    let mut kept = Map::new();
    kept.insert("name".into(), json!(name));
    if let Some(labels) = meta.get("labels") {
        kept.insert("labels".into(), labels.clone());
    }
    // PVC annotations describe the old binding, so none are kept.
    if kind != "PersistentVolumeClaim" {
        if let Some(mut annotations) = meta.get("annotations").and_then(Value::as_object).cloned() {
            annotations.remove("kubectl.kubernetes.io/last-applied-configuration");
            annotations.remove("deployment.kubernetes.io/revision");
            kept.insert("annotations".into(), Value::Object(annotations));
        }
    }
    root.insert("metadata".into(), Value::Object(kept));
    root.insert("apiVersion".into(), json!(api_version));
    root.insert("kind".into(), json!(kind));

    match kind {
        // Token Secret references.
        "ServiceAccount" => {
            root.remove("secrets");
        }
        "Service" => {
            if let Some(spec) = root.get_mut("spec").and_then(Value::as_object_mut) {
                if spec.get("clusterIP").and_then(Value::as_str) != Some("None") {
                    spec.remove("clusterIP");
                    spec.remove("clusterIPs");
                }
                // Addresses and ports the source still holds (or could be used to take traffic).
                spec.remove("externalIPs");
                spec.remove("loadBalancerIP");
                spec.remove("healthCheckNodePort");
                if let Some(ports) = spec.get_mut("ports").and_then(Value::as_array_mut) {
                    for port in ports.iter_mut().filter_map(Value::as_object_mut) {
                        port.remove("nodePort");
                    }
                }
            }
        }
        "PersistentVolumeClaim" => {
            if let Some(spec) = root.get_mut("spec").and_then(Value::as_object_mut) {
                for field in ["volumeName", "dataSource", "dataSourceRef", "selector"] {
                    spec.remove(field);
                }
            }
        }
        _ => {}
    }
    Some(obj)
}

fn clean_pvc(raw: Value) -> Option<CapturedPvc> {
    let bound = raw["status"]["phase"] == "Bound";
    // An expanded volume is larger than its original request, and a restore must not be smaller.
    let capacity = raw["status"]["capacity"]["storage"].clone();
    let mut manifest = clean("v1", "PersistentVolumeClaim", raw)?;
    if capacity.is_string() {
        manifest["spec"]["resources"]["requests"]["storage"] = capacity;
    }
    Some(CapturedPvc {
        name: manifest["metadata"]["name"].as_str()?.to_string(),
        bound,
        manifest,
    })
}

/// Scale a Deployment or StatefulSet manifest to zero, remembering what it was.
fn scale_to_zero(manifest: &mut Value) {
    if !matches!(
        manifest["kind"].as_str(),
        Some("Deployment") | Some("StatefulSet")
    ) {
        return;
    }
    let replicas = manifest["spec"]["replicas"].as_i64().unwrap_or(1);
    manifest["spec"]["replicas"] = json!(0);
    manifest["metadata"]["annotations"][ORIGINAL_REPLICAS_ANNOTATION] = json!(replicas.to_string());
}

impl K8sDriver {
    fn namespaced_dynamic(&self, ar: &ApiResource, ns: &str) -> Api<DynamicObject> {
        Api::namespaced_with(self.client.clone(), ns, ar)
    }

    fn cluster_dynamic(&self, ar: &ApiResource) -> Api<DynamicObject> {
        Api::all_with(self.client.clone(), ar)
    }

    /// Read the manifests of `ns`. `NotFound` when there is no such namespace.
    pub async fn capture_namespace(&self, ns: &str) -> Result<NamespaceCapture, K8sError> {
        let namespace = self
            .cluster_dynamic(&resource("", "v1", "Namespace"))
            .get_opt(ns)
            .await?
            .ok_or_else(|| K8sError::NotFound(format!("namespace {ns}")))?;
        let mut capture = NamespaceCapture {
            namespace_labels: namespace
                .metadata
                .labels
                .unwrap_or_default()
                .into_iter()
                .filter(|(k, _)| k.starts_with("pod-security.kubernetes.io/"))
                .collect(),
            ..Default::default()
        };
        for (group, version, kind) in KINDS {
            let ar = resource(group, version, kind);
            for item in list_all(&self.namespaced_dynamic(&ar, ns), 500).await? {
                let name = item.metadata.name.clone().unwrap_or_default();
                let raw = serde_json::to_value(&item)
                    .map_err(|e| K8sError::Init(format!("serialize {kind}/{name}: {e}")))?;
                match clean(&ar.api_version, kind, raw) {
                    Some(manifest) => capture.objects.push(manifest),
                    None => capture.skipped.push(format!("{kind}/{name}")),
                }
            }
        }
        let ar = resource("", "v1", "PersistentVolumeClaim");
        for item in list_all(&self.namespaced_dynamic(&ar, ns), 500).await? {
            let name = item.metadata.name.clone().unwrap_or_default();
            let raw = serde_json::to_value(&item)
                .map_err(|e| K8sError::Init(format!("serialize PVC {name}: {e}")))?;
            match clean_pvc(raw) {
                Some(pvc) => capture.pvcs.push(pvc),
                None => capture
                    .skipped
                    .push(format!("PersistentVolumeClaim/{name}")),
            }
        }
        Ok(capture)
    }

    /// Where a VolumeSnapshot has got to.
    pub async fn snapshot_progress(
        &self,
        ns: &str,
        name: &str,
    ) -> Result<SnapshotProgress, K8sError> {
        let ar = resource(SNAPSHOT_GROUP, "v1", "VolumeSnapshot");
        let Some(snapshot) = self.namespaced_dynamic(&ar, ns).get_opt(name).await? else {
            return Ok(SnapshotProgress::Missing);
        };
        let status = &snapshot.data["status"];
        let error = status["error"]["message"].as_str().map(str::to_string);
        let content_name = status["boundVolumeSnapshotContentName"].as_str();
        let (true, Some(content_name)) = (status["readyToUse"] == true, content_name) else {
            return Ok(SnapshotProgress::Waiting(error));
        };
        let ar = resource(SNAPSHOT_GROUP, "v1", "VolumeSnapshotContent");
        let Some(content) = self.cluster_dynamic(&ar).get_opt(content_name).await? else {
            return Ok(SnapshotProgress::Waiting(error));
        };
        let driver = content.data["spec"]["driver"].as_str();
        let handle = content.data["status"]["snapshotHandle"].as_str();
        let (Some(driver), Some(handle)) = (driver, handle) else {
            return Ok(SnapshotProgress::Waiting(error));
        };
        Ok(SnapshotProgress::Ready(SnapshotContent {
            content_name: content_name.to_string(),
            driver: driver.to_string(),
            snapshot_handle: handle.to_string(),
            source_volume_mode: content.data["spec"]["sourceVolumeMode"]
                .as_str()
                .map(str::to_string),
        }))
    }

    /// Set a recovery point's snapshot content to `Retain`, so that deleting the source namespace
    /// does not delete the storage snapshot.
    pub async fn retain_snapshot_content(
        &self,
        content_name: &str,
        recovery_point_id: &str,
    ) -> Result<(), K8sError> {
        let ar = resource(SNAPSHOT_GROUP, "v1", "VolumeSnapshotContent");
        let patch = json!({
            "metadata": { "labels": { RECOVERY_POINT_LABEL: recovery_point_id } },
            "spec": { "deletionPolicy": "Retain" }
        });
        self.cluster_dynamic(&ar)
            .patch(content_name, &PatchParams::default(), &Patch::Merge(&patch))
            .await?;
        Ok(())
    }

    /// Create the namespace a restore goes into. `false` when it already exists, in which case
    /// nothing was changed.
    pub async fn create_restore_namespace(
        &self,
        name: &str,
        labels: &BTreeMap<String, String>,
        recovery_point_id: &str,
    ) -> Result<bool, K8sError> {
        let ar = resource("", "v1", "Namespace");
        let mut obj = DynamicObject::new(name, &ar);
        let mut labels = labels.clone();
        labels.insert(RECOVERY_POINT_LABEL.into(), recovery_point_id.into());
        obj.metadata.labels = Some(labels);
        obj.data = json!({});
        match self
            .cluster_dynamic(&ar)
            .create(&PostParams::default(), &obj)
            .await
        {
            Ok(_) => Ok(true),
            Err(kube::Error::Api(e)) if e.code == 409 => Ok(false),
            Err(e) => Err(e.into()),
        }
    }

    /// Make a retained storage snapshot usable from `ns`: a pre-provisioned content and the
    /// VolumeSnapshot bound to it, both called `name`. The content is `Retain`, so deleting the
    /// restored namespace leaves the recovery point intact.
    pub async fn import_snapshot(
        &self,
        ns: &str,
        name: &str,
        source: &SnapshotContent,
        recovery_point_id: &str,
    ) -> Result<(), K8sError> {
        let labels = BTreeMap::from([(
            RECOVERY_POINT_LABEL.to_string(),
            recovery_point_id.to_string(),
        )]);
        let ar = resource(SNAPSHOT_GROUP, "v1", "VolumeSnapshotContent");
        let mut content = DynamicObject::new(name, &ar);
        content.metadata.labels = Some(labels.clone());
        let mut spec = json!({
            "deletionPolicy": "Retain",
            "driver": source.driver,
            "source": { "snapshotHandle": source.snapshot_handle },
            "volumeSnapshotRef": { "name": name, "namespace": ns }
        });
        if let Some(mode) = &source.source_volume_mode {
            spec["sourceVolumeMode"] = json!(mode);
        }
        content.data = json!({ "spec": spec });
        self.cluster_dynamic(&ar)
            .create(&PostParams::default(), &content)
            .await?;

        let ar = resource(SNAPSHOT_GROUP, "v1", "VolumeSnapshot");
        let mut snapshot = DynamicObject::new(name, &ar);
        snapshot.metadata.namespace = Some(ns.to_string());
        snapshot.metadata.labels = Some(labels);
        snapshot.data = json!({ "spec": { "source": { "volumeSnapshotContentName": name } } });
        self.namespaced_dynamic(&ar, ns)
            .create(&PostParams::default(), &snapshot)
            .await?;
        Ok(())
    }

    /// Create one captured manifest in `ns`. With `data_snapshot` (PVCs) the claim is filled from
    /// that VolumeSnapshot. Fails if the object exists.
    pub async fn restore_manifest(
        &self,
        ns: &str,
        manifest: &Value,
        data_snapshot: Option<&str>,
        start_workloads: bool,
        recovery_point_id: &str,
    ) -> Result<(), K8sError> {
        let kind = manifest["kind"].as_str().unwrap_or_default();
        let (group, version, kind) = KINDS
            .iter()
            .chain(&[("", "v1", "PersistentVolumeClaim")])
            .find(|(_, _, k)| *k == kind)
            .ok_or_else(|| K8sError::Init(format!("kind {kind:?} is not restorable")))?;
        let mut manifest = manifest.clone();
        manifest["metadata"]["namespace"] = json!(ns);
        manifest["metadata"]["labels"][RECOVERY_POINT_LABEL] = json!(recovery_point_id);
        if let Some(snapshot) = data_snapshot {
            manifest["spec"]["dataSource"] = json!({
                "apiGroup": SNAPSHOT_GROUP, "kind": "VolumeSnapshot", "name": snapshot
            });
        }
        if !start_workloads {
            scale_to_zero(&mut manifest);
        }
        let obj: DynamicObject = serde_json::from_value(manifest)
            .map_err(|e| K8sError::Init(format!("stored {kind} manifest: {e}")))?;
        self.namespaced_dynamic(&resource(group, version, kind), ns)
            .create(&PostParams::default(), &obj)
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_not_a_captured_kind() {
        assert!(KINDS.iter().all(|(_, _, k)| *k != "Secret"));
    }

    #[test]
    fn cleaning_drops_identity_and_allocations() {
        let svc = clean(
            "v1",
            "Service",
            json!({
                "metadata": { "name": "web", "uid": "u", "resourceVersion": "1", "namespace": "a" },
                "spec": { "clusterIP": "10.0.0.1", "externalIPs": ["1.2.3.4"],
                          "ports": [{ "port": 80, "nodePort": 30000 }] },
                "status": {}
            }),
        )
        .unwrap();
        assert_eq!(svc["metadata"], json!({ "name": "web" }));
        assert_eq!(svc["spec"], json!({ "ports": [{ "port": 80 }] }));
        assert!(svc.get("status").is_none());
    }

    #[test]
    fn managed_and_built_in_objects_are_skipped() {
        let owned = json!({ "metadata": { "name": "x", "ownerReferences": [{ "kind": "Foo" }] } });
        assert!(clean("v1", "ConfigMap", owned).is_none());
        let root_ca = json!({ "metadata": { "name": "kube-root-ca.crt" } });
        assert!(clean("v1", "ConfigMap", root_ca).is_none());
    }

    #[test]
    fn pvc_takes_the_provisioned_size_and_loses_its_binding() {
        let pvc = clean_pvc(json!({
            "metadata": { "name": "data", "annotations": { "pv.kubernetes.io/bind-completed": "yes" } },
            "spec": { "volumeName": "pv-1", "resources": { "requests": { "storage": "1Gi" } } },
            "status": { "phase": "Bound", "capacity": { "storage": "2Gi" } }
        }))
        .unwrap();
        assert!(pvc.bound);
        assert!(pvc.manifest["spec"].get("volumeName").is_none());
        assert_eq!(
            pvc.manifest["spec"]["resources"]["requests"]["storage"],
            "2Gi"
        );
        assert!(pvc.manifest["metadata"].get("annotations").is_none());
    }

    #[test]
    fn workloads_restore_scaled_to_zero() {
        let mut d = json!({ "kind": "Deployment", "metadata": {}, "spec": { "replicas": 3 } });
        scale_to_zero(&mut d);
        assert_eq!(d["spec"]["replicas"], 0);
        assert_eq!(
            d["metadata"]["annotations"][ORIGINAL_REPLICAS_ANNOTATION],
            "3"
        );
    }
}
