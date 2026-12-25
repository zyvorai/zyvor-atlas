// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Kubernetes side of application snapshot hooks: find the workload's pods, run a command in one,
//! tell when a snapshot has been cut, and delete a recovery point's snapshots.

use k8s_openapi::api::core::v1::Pod;
use kube::api::{AttachParams, DeleteParams, ListParams, Patch, PatchParams};
use kube::core::{ApiResource, DynamicObject, GroupVersionKind};
use kube::Api;
use serde_json::{json, Value};

use crate::{K8sDriver, K8sError};

const SNAPSHOT_GROUP: &str = "snapshot.storage.k8s.io";

#[derive(Debug, thiserror::Error)]
pub enum ExecError {
    #[error("the pod no longer exists")]
    PodGone,
    /// The command ran and reported failure.
    #[error("{0}")]
    Failed(String),
    /// No exit status was seen, so the command may still be running in the pod.
    #[error("{0}")]
    Unknown(String),
}

fn snapshot_resource(kind: &str) -> ApiResource {
    ApiResource::from_gvk(&GroupVersionKind::gvk(SNAPSHOT_GROUP, "v1", kind))
}

fn ignore_missing<T>(result: Result<T, kube::Error>) -> Result<(), K8sError> {
    match result {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(e)) if e.code == 404 => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// A snapshot is cut once the driver has recorded its creation time, which can be long before an
/// upload-based driver reports it ready to use.
fn is_cut(status: &Value) -> bool {
    status["readyToUse"] == true || status["creationTime"].is_string()
}

impl K8sDriver {
    /// Names of the running pods of `ns` that match `selector` and have `container`.
    pub async fn running_pods(
        &self,
        ns: &str,
        selector: &str,
        container: &str,
    ) -> Result<Vec<String>, K8sError> {
        let api: Api<Pod> = Api::namespaced(self.client.clone(), ns);
        let pods = api.list(&ListParams::default().labels(selector)).await?;
        Ok(pods
            .items
            .into_iter()
            .filter(|p| {
                p.metadata.deletion_timestamp.is_none()
                    && p.status.as_ref().and_then(|s| s.phase.as_deref()) == Some("Running")
                    && p.spec
                        .as_ref()
                        .is_some_and(|s| s.containers.iter().any(|c| c.name == container))
            })
            .filter_map(|p| p.metadata.name)
            .collect())
    }

    /// Run `argv` (no shell) in a container and wait for it to exit. Output is discarded, since it
    /// can carry credentials. The caller bounds the time; dropping this future does not stop the
    /// process in the pod.
    pub async fn exec_in_pod(
        &self,
        ns: &str,
        pod: &str,
        container: &str,
        argv: &[String],
    ) -> Result<(), ExecError> {
        let api: Api<Pod> = Api::namespaced(self.client.clone(), ns);
        let params = AttachParams::default()
            .container(container)
            .stdin(false)
            .stdout(false)
            .stderr(true);
        let mut process = api
            .exec(pod, argv.to_vec(), &params)
            .await
            .map_err(|e| match e {
                kube::Error::Api(e) if e.code == 404 => ExecError::PodGone,
                e => ExecError::Unknown(format!("exec: {e}")),
            })?;
        let status = process
            .take_status()
            .ok_or_else(|| ExecError::Unknown("exec has no status channel".into()))?;
        let stderr = process.stderr();
        // The command blocks if nothing reads its stderr.
        let drain = async {
            if let Some(mut stderr) = stderr {
                let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
            }
        };
        let (status, ()) = tokio::join!(status, drain);
        process
            .join()
            .await
            .map_err(|e| ExecError::Unknown(format!("exec: {e}")))?;
        match status {
            Some(s) if s.status.as_deref() == Some("Success") => Ok(()),
            Some(s) => Err(ExecError::Failed(
                s.message.unwrap_or_else(|| "command failed".into()),
            )),
            None => Err(ExecError::Unknown(
                "exec ended without an exit status".into(),
            )),
        }
    }

    /// Whether the storage snapshot behind a VolumeSnapshot has been taken.
    pub async fn snapshot_cut(&self, ns: &str, name: &str) -> Result<bool, K8sError> {
        let api: Api<DynamicObject> = Api::namespaced_with(
            self.client.clone(),
            ns,
            &snapshot_resource("VolumeSnapshot"),
        );
        let snapshot = api
            .get_opt(name)
            .await?
            .ok_or_else(|| K8sError::NotFound(format!("VolumeSnapshot {name}")))?;
        Ok(is_cut(&snapshot.data["status"]))
    }

    /// Delete one snapshot of a recovery point, including the storage snapshot. `content` is the
    /// recorded VolumeSnapshotContent, which was set to `Retain` and may have outlived its
    /// namespace. What is already gone is not an error.
    pub async fn delete_point_snapshot(
        &self,
        ns: &str,
        name: &str,
        content: Option<&str>,
    ) -> Result<(), K8sError> {
        let snapshots: Api<DynamicObject> = Api::namespaced_with(
            self.client.clone(),
            ns,
            &snapshot_resource("VolumeSnapshot"),
        );
        let bound = snapshots.get_opt(name).await?.and_then(|s| {
            s.data["status"]["boundVolumeSnapshotContentName"]
                .as_str()
                .map(str::to_string)
        });
        let contents: Api<DynamicObject> = Api::all_with(
            self.client.clone(),
            &snapshot_resource("VolumeSnapshotContent"),
        );
        let target = content.map(str::to_string).or_else(|| bound.clone());
        if let Some(target) = &target {
            let patch = json!({ "spec": { "deletionPolicy": "Delete" } });
            ignore_missing(
                contents
                    .patch(target, &PatchParams::default(), &Patch::Merge(&patch))
                    .await,
            )?;
        }
        ignore_missing(snapshots.delete(name, &DeleteParams::default()).await)?;
        // With no VolumeSnapshot bound to it, nothing else deletes the content.
        if let Some(target) = target.filter(|t| bound.as_ref() != Some(t)) {
            ignore_missing(contents.delete(&target, &DeleteParams::default()).await)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cut_needs_a_creation_time_or_readiness() {
        assert!(!is_cut(
            &json!({ "boundVolumeSnapshotContentName": "c", "readyToUse": false })
        ));
        assert!(is_cut(&json!({ "creationTime": "2026-01-01T00:00:00Z" })));
        assert!(is_cut(&json!({ "readyToUse": true })));
    }
}
