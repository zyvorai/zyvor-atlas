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
const EVENTS: &str = "events";
const KINDS: [&str; 6] = [PVC, SNAP, OBC, CONFIGMAP, SECRET, EVENTS];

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
        // The typed clients check these two.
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

    fn annotate_bound(&self, kind: &str, ns: &str, name: &str) {
        if let Some(o) = self.0.lock().unwrap().get_mut(&key(kind, ns, name)) {
            o["metadata"]["annotations"] = json!({ "bound": "true" });
        }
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
    // Anything outside the API is the object store: every object reads as a backup manifest.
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
            // A claim named `waiting…` stays Pending until a test says otherwise.
            let waiting = o["metadata"]["name"]
                .as_str()
                .is_some_and(|n| n.starts_with("waiting"));
            let bound = o["metadata"]["annotations"]["bound"] == "true";
            let phase = if waiting && !bound {
                "Pending"
            } else {
                "Bound"
            };
            o["status"] = json!({ "phase": phase });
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
    if kind == EVENTS {
        return (
            StatusCode::OK,
            Json(
                json!({ "apiVersion": "v1", "kind": "EventList", "metadata": {}, "items": [
                { "metadata": { "name": "e1" }, "involvedObject": {}, "type": "Warning",
                  "reason": "ProvisioningFailed", "message": "pool is full" }
            ] }),
            ),
        );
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
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let pool = atlas_inventory::connect(&url).await.unwrap();
    atlas_inventory::migrate(&pool, &url).await.unwrap();
    atlas_inventory::upsert_backend(
        &pool,
        &StorageBackend {
            id: BACKEND.into(),
            name: "ceph".into(),
            backend_type: BackendType::Ceph,
            mode: BackendMode::External,
            status: "active".into(),
            capabilities: Capabilities::default(),
            connection_ref: None,
            cordoned: false,
        },
    )
    .await
    .unwrap();

    let cluster = Cluster::default();
    let app = axum::Router::new()
        .fallback(serve)
        .with_state(cluster.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let url = format!("http://{addr}");
    let k8s = K8sDriver::for_url(&url).unwrap();
    let jobs = JobEngine::start_with(
        pool.clone(),
        Some(Arc::new(k8s)),
        JobEngineOptions {
            poll_secs: 0,
            stale_secs: 0,
            ..Default::default()
        },
    );
    Rig {
        url,
        pool,
        jobs,
        cluster,
    }
}

impl Rig {
    /// Run a job to its end and return `(state, error)`.
    async fn run(&self, tenant: &str, spec: JobSpec) -> (String, String) {
        let id = atlas_common::ids::job_id();
        self.jobs
            .enqueue(&id, tenant, "test", spec, None)
            .await
            .unwrap();
        for _ in 0..400 {
            let job = atlas_inventory::jobs::get_job(&self.pool, &id)
                .await
                .unwrap()
                .unwrap();
            if job.state == "succeeded" || job.state == "failed" {
                return (job.state, job.error.unwrap_or_default());
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        panic!("job did not finish");
    }

    async fn volume(&self, id: &str) -> Option<StorageVolume> {
        atlas_inventory::get_volume(&self.pool, id).await.unwrap()
    }

    async fn tenant_of(&self, volume_id: &str) -> String {
        atlas_inventory::volume_tenant(&self.pool, volume_id)
            .await
            .unwrap()
    }

    async fn ready_snapshot(&self, id: &str, tenant: &str, volume_id: &str, name: &str) {
        atlas_inventory::snapshots::insert_snapshot(
            &self.pool, id, tenant, volume_id, name, None, "crash", "ready",
        )
        .await
        .unwrap();
    }
}

fn create(volume_id: &str, name: &str, owner: Option<OwnerRef>) -> JobSpec {
    JobSpec::VolumeCreate {
        volume_id: volume_id.into(),
        backend_id: BACKEND.into(),
        name: name.into(),
        namespace: "ns".into(),
        storage_class: "sc".into(),
        access_mode: "ReadWriteOnce".into(),
        volume_mode: "Filesystem".into(),
        size_bytes: 1 << 30,
        kind: "block".into(),
        policy: None,
        owner,
    }
}

fn delete(volume_id: &str, pvc_name: &str) -> JobSpec {
    JobSpec::VolumeDelete {
        volume_id: volume_id.into(),
        namespace: "ns".into(),
        pvc_name: pvc_name.into(),
    }
}

fn snapshot(snapshot_id: &str, volume_id: &str, name: &str) -> JobSpec {
    JobSpec::SnapshotCreate {
        snapshot_id: snapshot_id.into(),
        volume_id: volume_id.into(),
        name: name.into(),
        namespace: "ns".into(),
        pvc_name: "data".into(),
        snapshot_class: "class".into(),
    }
}

#[tokio::test]
async fn a_create_never_takes_over_an_existing_pvc() {
    let r = rig().await;
    let (state, error) = r.run("ten-a", create("vol_a", "data", None)).await;
    assert_eq!(state, "succeeded", "{error}");
    r.cluster.put(PVC, "ns", "unlabelled", json!({}));

    for name in ["data", "unlabelled"] {
        let (state, error) = r.run("ten-b", create("vol_b", name, None)).await;
        assert_eq!(state, "failed", "{name}");
        assert!(error.contains("already exists"), "{error}");
        assert!(r.volume("vol_b").await.is_none());
        assert!(r.cluster.get(PVC, "ns", name).is_some(), "{name} kept");
    }
    assert_eq!(r.tenant_of("vol_a").await, "ten-a");

    // A re-run of the request that made the PVC reuses it.
    let (state, error) = r.run("ten-a", create("vol_a", "data", None)).await;
    assert_eq!(state, "succeeded", "{error}");
}

#[tokio::test]
async fn a_clone_never_takes_over_an_existing_pvc() {
    let r = rig().await;
    r.run("ten-a", create("vol_a", "data", None)).await;
    r.run("ten-b", create("vol_b", "source", None)).await;
    r.ready_snapshot("snap_b", "ten-b", "vol_b", "s").await;
    let (state, error) = r
        .run(
            "ten-b",
            JobSpec::SnapshotClone {
                mode: "clone".into(),
                new_volume_id: "vol_copy".into(),
                backend_id: BACKEND.into(),
                snapshot_id: "snap_b".into(),
                snapshot_k8s_name: "s".into(),
                new_name: "data".into(),
                namespace: "ns".into(),
                storage_class: "sc".into(),
                size_bytes: 1 << 30,
                access_mode: "ReadWriteOnce".into(),
                volume_mode: "Filesystem".into(),
                owner: None,
            },
        )
        .await;
    assert_eq!(state, "failed", "{error}");
    assert!(r.volume("vol_copy").await.is_none());
    assert_eq!(r.tenant_of("vol_a").await, "ten-a");
}

#[tokio::test]
async fn a_snapshot_never_takes_over_or_deletes_another_volume_snapshot() {
    let r = rig().await;
    r.run("ten-a", create("vol_a", "data", None)).await;
    r.cluster.put(
        SNAP,
        "ns",
        "theirs",
        json!({ "zyvor.dev/snapshot-id": "snap_other" }),
    );
    let (state, error) = r.run("ten-a", snapshot("snap_a", "vol_a", "theirs")).await;
    assert_eq!(state, "failed", "{error}");
    assert!(atlas_inventory::snapshots::get_snapshot(&r.pool, "snap_a")
        .await
        .unwrap()
        .is_none());

    let (state, error) = r.run("ten-a", snapshot("snap_mine", "vol_a", "mine")).await;
    assert_eq!(state, "succeeded", "{error}");
    let made = r.cluster.get(SNAP, "ns", "mine").unwrap();
    assert_eq!(
        made["metadata"]["labels"]["zyvor.dev/snapshot-id"],
        "snap_mine"
    );

    // A stale record naming someone else's object is removed without deleting that object.
    r.ready_snapshot("snap_stale", "ten-a", "vol_a", "theirs")
        .await;
    let (state, error) = r
        .run(
            "ten-a",
            JobSpec::SnapshotDelete {
                snapshot_id: "snap_stale".into(),
                namespace: "ns".into(),
                name: "theirs".into(),
            },
        )
        .await;
    assert_eq!(state, "succeeded", "{error}");
    assert!(r.cluster.get(SNAP, "ns", "theirs").is_some());
}

#[tokio::test]
async fn a_refused_delete_fails_and_keeps_the_volume() {
    let r = rig().await;
    r.run("ten-a", create("vol_s", "stuck", None)).await;
    let (state, error) = r.run("ten-a", delete("vol_s", "stuck")).await;
    assert_eq!(state, "failed", "{error}");
    let kept = r.volume("vol_s").await.expect("volume row kept");
    assert_eq!(kept.state, "bound");

    // A PVC that is already gone counts as deleted.
    r.run("ten-a", create("vol_g", "gone", None)).await;
    r.cluster.remove(PVC, "ns", "gone");
    let (state, error) = r.run("ten-a", delete("vol_g", "gone")).await;
    assert_eq!(state, "succeeded", "{error}");
    assert!(r.volume("vol_g").await.is_none());
}

#[tokio::test]
async fn a_create_that_cannot_be_recorded_leaves_no_pvc() {
    let r = rig().await;
    // The id of the binding this create would write is already taken.
    atlas_inventory::insert_binding(
        &r.pool,
        "bind_vol_o",
        "ten-a",
        "other",
        "vm",
        "9",
        "volume",
        "vol_x",
        "data_disk",
    )
    .await
    .unwrap();
    let owner = OwnerRef {
        product: "p".into(),
        resource_type: "vm".into(),
        resource_id: "1".into(),
        role: "root_disk".into(),
    };
    let (state, error) = r.run("ten-a", create("vol_o", "orphan", Some(owner))).await;
    assert_eq!(state, "failed", "{error}");
    assert!(
        r.cluster.get(PVC, "ns", "orphan").is_none(),
        "PVC left behind"
    );
    assert!(r.volume("vol_o").await.is_none());
}

fn bucket(bucket_id: &str, obc_name: &str) -> JobSpec {
    JobSpec::BucketCreate {
        bucket_id: bucket_id.into(),
        backend_id: BACKEND.into(),
        namespace: "ns".into(),
        obc_name: obc_name.into(),
        storage_class: "sc".into(),
        max_objects: None,
        max_size: None,
        object_lock: false,
    }
}

#[tokio::test]
async fn a_bucket_create_never_takes_over_another_claim_or_secret() {
    let r = rig().await;
    r.cluster.put(
        OBC,
        "ns",
        "theirs",
        json!({ "zyvor.dev/bucket-id": "bkt_other" }),
    );
    r.cluster.put(SECRET, "ns", "creds", json!({}));
    for name in ["theirs", "creds"] {
        let (state, error) = r.run("ten-b", bucket("bkt_b", name)).await;
        assert_eq!(state, "failed", "{name}");
        assert!(error.contains("already exists"), "{error}");
    }
    assert!(r.cluster.get(OBC, "ns", "creds").is_none());
    assert!(atlas_inventory::buckets::get_bucket(&r.pool, "bkt_b")
        .await
        .unwrap()
        .is_none());

    // A re-run of the request that made the claim finishes it, for the requesting tenant.
    r.cluster
        .put(OBC, "ns", "mine", json!({ "zyvor.dev/bucket-id": "bkt_a" }));
    r.cluster.put_data(
        CONFIGMAP,
        "ns",
        "mine",
        json!({}),
        json!({ "BUCKET_NAME": "mine-1", "BUCKET_HOST": "rgw" }),
    );
    let (state, error) = r.run("ten-a", bucket("bkt_a", "mine")).await;
    assert_eq!(state, "succeeded", "{error}");
    let made = atlas_inventory::buckets::get_bucket(&r.pool, "bkt_a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(made.tenant_id, "ten-a");

    // A refused delete fails and keeps the record.
    r.cluster.put(OBC, "ns", "stuck", json!({}));
    let delete = |name: &str| JobSpec::BucketDelete {
        bucket_id: "bkt_a".into(),
        namespace: "ns".into(),
        obc_name: name.into(),
    };
    let (state, error) = r.run("ten-a", delete("stuck")).await;
    assert_eq!(state, "failed", "{error}");
    assert!(atlas_inventory::buckets::get_bucket(&r.pool, "bkt_a")
        .await
        .unwrap()
        .is_some());
    let (state, error) = r.run("ten-a", delete("gone")).await;
    assert_eq!(state, "succeeded", "{error}");
}

#[tokio::test]
async fn a_data_restore_never_writes_into_an_existing_pvc() {
    let r = rig().await;
    r.run("ten-a", create("vol_a", "data", None)).await;
    r.cluster.put_data(
        SECRET,
        "ns",
        "creds",
        json!({}),
        json!({ "AWS_ACCESS_KEY_ID": "YQ==", "AWS_SECRET_ACCESS_KEY": "Yg==" }),
    );
    let (state, error) = r
        .run(
            "ten-b",
            JobSpec::RestoreBackup {
                backup_id: "bkp_b".into(),
                new_volume_id: "vol_restored".into(),
                backend_id: BACKEND.into(),
                snapshot_id: "snap_b".into(),
                snapshot_k8s_name: "s".into(),
                new_name: "data".into(),
                namespace: "ns".into(),
                storage_class: "sc".into(),
                size_bytes: 1 << 30,
                object_key: "backups/manifest".into(),
                expected_checksum: String::new(),
                bucket_namespace: "ns".into(),
                bucket_secret_ref: "creds".into(),
                bucket_endpoint: r.url.clone(),
                bucket_name: "bkt".into(),
                bucket_region: "us-east-1".into(),
                mode: "data".into(),
            },
        )
        .await;
    assert_eq!(state, "failed", "{error}");
    assert!(error.contains("already exists"), "{error}");
    assert!(r.volume("vol_restored").await.is_none());
    assert_eq!(r.tenant_of("vol_a").await, "ten-a");
}

#[tokio::test]
async fn a_claim_that_stays_pending_is_listed_as_creating_until_it_binds() {
    let r = rig().await;
    let id = atlas_common::ids::job_id();
    r.jobs
        .enqueue(&id, "ten-a", "test", create("vol_w", "waiting", None), None)
        .await
        .unwrap();
    // Listed while the job is still waiting for the bind.
    let mut listed = None;
    for _ in 0..200 {
        listed = r.volume("vol_w").await;
        if listed.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    assert_eq!(listed.expect("listed before the bind").state, "creating");

    let k8s = K8sDriver::for_url(&r.url).unwrap();
    atlas_jobs::reconcile_pending_volumes(&r.pool, &k8s)
        .await
        .unwrap();
    assert_eq!(r.volume("vol_w").await.unwrap().state, "creating");
    let reason = atlas_inventory::volume_status_reason(&r.pool, "vol_w")
        .await
        .unwrap();
    assert_eq!(reason.as_deref(), Some("ProvisioningFailed: pool is full"));
    assert_eq!(r.tenant_of("vol_w").await, "ten-a");

    r.cluster.put(
        PVC,
        "ns",
        "waiting",
        json!({ "zyvor.dev/volume-id": "vol_w" }),
    );
    r.cluster.annotate_bound(PVC, "ns", "waiting");
    atlas_jobs::reconcile_pending_volumes(&r.pool, &k8s)
        .await
        .unwrap();
    assert_eq!(r.volume("vol_w").await.unwrap().state, "bound");
    assert!(atlas_inventory::volume_status_reason(&r.pool, "vol_w")
        .await
        .unwrap()
        .is_none());
}
