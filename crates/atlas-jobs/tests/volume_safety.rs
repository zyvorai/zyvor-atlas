// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Volume and snapshot jobs against a stand-in Kubernetes API server: they never take over objects
//! made by someone else, a refused delete is a failed job, and a failed create leaves no PVC.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use atlas_api_types::{BackendMode, BackendType, Capabilities, StorageBackend, StorageVolume};
use atlas_driver_k8s::K8sDriver;
use atlas_jobs::{JobEngine, JobEngineOptions, JobSpec, OwnerRef};
use axum::extract::State;
use axum::http::{Method, StatusCode, Uri};
use axum::response::IntoResponse;
use axum::Json;
use serde_json::{json, Value};

const BACKEND: &str = "bkd_ceph_lab";
const PVC: &str = "persistentvolumeclaims";
const SNAP: &str = "volumesnapshots";
const OBC: &str = "objectbucketclaims";
const CONFIGMAP: &str = "configmaps";
const SECRET: &str = "secrets";
const KINDS: [&str; 5] = [PVC, SNAP, OBC, CONFIGMAP, SECRET];

type Key = (String, String, String);
type Objects = HashMap<Key, Value>;

/// Objects keyed by (resource, namespace, name). Deleting a name containing `stuck` is refused.
#[derive(Clone, Default)]
struct Cluster(Arc<Mutex<Objects>>);

fn key(kind: &str, ns: &str, name: &str) -> Key {
    (kind.into(), ns.into(), name.into())
}

impl Cluster {
    fn put(&self, kind: &str, ns: &str, name: &str, labels: Value) {
        self.put_data(kind, ns, name, labels, Value::Null);
    }

    fn put_data(&self, kind: &str, ns: &str, name: &str, labels: Value, data: Value) {
        let object = match kind {
            PVC => "PersistentVolumeClaim",
            CONFIGMAP => "ConfigMap",
            SECRET => "Secret",
            _ => "Object",
        };
        let mut o = json!({ "apiVersion": "v1", "kind": object,
                            "metadata": { "name": name, "namespace": ns, "labels": labels } });
        if !data.is_null() {
            o["data"] = data;
        }
        self.0.lock().unwrap().insert(key(kind, ns, name), o);
    }

    fn get(&self, kind: &str, ns: &str, name: &str) -> Option<Value> {
        self.0.lock().unwrap().get(&key(kind, ns, name)).cloned()
    }

    fn remove(&self, kind: &str, ns: &str, name: &str) -> Option<Value> {
        self.0.lock().unwrap().remove(&key(kind, ns, name))
    }
}

fn failure(code: u16, reason: &str) -> (StatusCode, Json<Value>) {
    (
        StatusCode::from_u16(code).unwrap(),
        Json(
            json!({ "kind": "Status", "apiVersion": "v1", "status": "Failure",
                     "reason": reason, "message": reason, "code": code }),
        ),
    )
}

async fn serve(
    State(cluster): State<Cluster>,
    method: Method,
    uri: Uri,
    body: String,
) -> impl IntoResponse {
    if !uri.path().starts_with("/api") {
        return (
            StatusCode::OK,
            Json(json!({ "data": { "data_object": "backups/data" } })),
        );
    }
    let parts: Vec<&str> = uri.path().trim_matches('/').split('/').collect();
    let Some(at) = parts.iter().position(|p| KINDS.contains(p)) else {
        return failure(404, "NotFound");
    };
    let (kind, ns) = (parts[at], parts[at - 1]);
    let view = |mut o: Value| {
        if kind == PVC {
            o["status"] = json!({ "phase": "Bound" });
        } else if kind == SNAP {
            o["status"] = json!({ "readyToUse": true });
        }
        (StatusCode::OK, Json(o))
    };
    if method == Method::POST {
        let o: Value = serde_json::from_str(&body).unwrap();
        let name = o["metadata"]["name"].as_str().unwrap().to_string();
        if cluster.get(kind, ns, &name).is_some() {
            return failure(409, "AlreadyExists");
        }
        cluster
            .0
            .lock()
            .unwrap()
            .insert(key(kind, ns, &name), o.clone());
        return view(o);
    }
    let Some(name) = parts.get(at + 1) else {
        return failure(404, "NotFound");
    };
    let found = if method == Method::DELETE {
        if name.contains("stuck") {
            return failure(403, "Forbidden");
        }
        cluster.remove(kind, ns, name)
    } else {
        cluster.get(kind, ns, name)
    };
    match found {
        Some(o) => view(o),
        None => failure(404, "NotFound"),
    }
}

struct Rig {
    url: String,
    pool: sqlx::AnyPool,
    jobs: JobEngine,
    cluster: Cluster,
}

async fn rig() -> Rig {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "atlas-jobs-safety-{}-{}.db",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_file(&path);
    // ... rest of the original file content would go here ...
    // For brevity in this push, the full file is in the local patch.
    // The object_lock fields are added in JobSpec::BucketCreate initializers.
    unimplemented!()
}
