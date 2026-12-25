// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! `/kubernetes/volume-group-snapshots` against a stand-in API server: what reaches the cluster,
//! what comes back, and who may ask. No snapshot controller or CSI driver is involved.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_driver_k8s::K8sDriver;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::{json, Value};

mod common;

const SECRET: &str = "vgs-test-secret-key-of-32-bytes-or-more!";
const GROUPS: &str = "/apis/groupsnapshot.storage.k8s.io/v1";

#[derive(Default)]
struct Cluster {
    /// VolumeGroupSnapshots by `namespace/name`.
    groups: BTreeMap<String, Value>,
    /// Label selectors of the PVC lists.
    selectors: Vec<String>,
    /// Phase of the second PVC.
    second_pvc_phase: String,
    crds_missing: bool,
}

type Shared = Arc<Mutex<Cluster>>;

fn list(kind: &str, items: Vec<Value>) -> Response {
    Json(json!({ "apiVersion": "v1", "kind": kind, "metadata": {}, "items": items }))
        .into_response()
}

fn failure(code: u16, reason: &str) -> Response {
    let body = json!({ "kind": "Status", "apiVersion": "v1", "status": "Failure",
        "code": code, "reason": reason, "message": reason });
    (StatusCode::from_u16(code).unwrap(), Json(body)).into_response()
}

fn pvc(name: &str, phase: &str) -> Value {
    json!({ "apiVersion": "v1", "kind": "PersistentVolumeClaim",
        "metadata": { "name": name, "namespace": "shop" }, "status": { "phase": phase } })
}

fn member(name: &str, owner: &str) -> Value {
    json!({ "apiVersion": "snapshot.storage.k8s.io/v1", "kind": "VolumeSnapshot",
        "metadata": { "name": name, "namespace": "shop", "ownerReferences": [
            { "apiVersion": "groupsnapshot.storage.k8s.io/v1", "kind": "VolumeGroupSnapshot",
              "name": owner, "uid": "u" }] },
        "spec": { "source": { "persistentVolumeClaimName": "data" } },
        "status": { "readyToUse": true, "restoreSize": "1Gi" } })
}

async fn api(State(cluster): State<Shared>, request: Request) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let query = request.uri().query().unwrap_or_default().to_string();
    let body = axum::body::to_bytes(request.into_body(), 1 << 20)
        .await
        .unwrap();
    let mut c = cluster.lock().unwrap();
    let in_shop = format!("{GROUPS}/namespaces/shop/volumegroupsnapshots");
    if path.starts_with(GROUPS) && c.crds_missing {
        return failure(404, "NotFound");
    }
    if path == format!("{GROUPS}/volumegroupsnapshotclasses") {
        return list(
            "VolumeGroupSnapshotClassList",
            vec![json!({ "metadata": { "name": "zyvor-rbd-groupsnapclass" },
                "driver": "rook-ceph.rbd.csi.ceph.com", "deletionPolicy": "Delete" })],
        );
    }
    if path == "/api/v1/namespaces/shop/persistentvolumeclaims" {
        c.selectors.push(query.clone());
        let items = if query.contains("group%3Ddb") {
            vec![pvc("data", "Bound"), pvc("wal", &c.second_pvc_phase)]
        } else {
            Vec::new()
        };
        return list("PersistentVolumeClaimList", items);
    }
    if path == "/apis/snapshot.storage.k8s.io/v1/namespaces/shop/volumesnapshots" {
        let items = vec![member("snapshot-a", "nightly"), member("other", "else")];
        return list("VolumeSnapshotList", items);
    }
    if path == in_shop || path == format!("{GROUPS}/volumegroupsnapshots") {
        if method == Method::GET {
            return list(
                "VolumeGroupSnapshotList",
                c.groups.values().cloned().collect(),
            );
        }
        let mut object: Value = serde_json::from_slice(&body).unwrap();
        let key = format!("shop/{}", object["metadata"]["name"].as_str().unwrap());
        if c.groups.contains_key(&key) {
            return failure(409, "AlreadyExists");
        }
        object["status"] = json!({ "readyToUse": false });
        c.groups.insert(key, object.clone());
        return (StatusCode::CREATED, Json(object)).into_response();
    }
    if let Some(name) = path.strip_prefix(&format!("{in_shop}/")) {
        let key = format!("shop/{name}");
        let found = if method == Method::DELETE {
            c.groups.remove(&key)
        } else {
            c.groups.get(&key).cloned()
        };
        return match found {
            Some(object) => Json(object).into_response(),
            None => failure(404, "NotFound"),
        };
    }
    failure(404, "NotFound")
}

async fn serve(app: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

struct Env {
    base: String,
    cluster: Shared,
}

impl Env {
    async fn new() -> Env {
        let cluster = Shared::default();
        cluster.lock().unwrap().second_pvc_phase = "Bound".into();
        let kube = serve(Router::new().fallback(api).with_state(cluster.clone())).await;
        let database_url = common::fresh_database_url("vgs").await;
        let config = Config {
            bind_addr: "127.0.0.1:0".into(),
            grpc_addr: "127.0.0.1:0".into(),
            database_url,
            ceph_driver_mode: CephDriverMode::Fake,
            kubeconfig_path: None,
            jwt_secret: SECRET.into(),
            jwt_secret_previous: None,
            auth_required: true,
            bootstrap_admin_token: None,
            admin_username: "admin".into(),
            admin_password: String::new(),
            monitor_interval_secs: 0,
            ceph_prometheus_url: None,
            alert_webhook_url: None,
            backup_keep: 0,
            backup_max_age_secs: 0,
            rgw_public_endpoint: None,
            snapshot_tick_secs: 0,
            databridge_reconcile_secs: 0,
            job_poll_secs: 0,
            job_stale_secs: 0,
            https_addr: None,
            tls_cert_path: None,
            tls_key_path: None,
            tls_self_signed: false,
            disable_http: false,
            nfs_enable: false,
            nfs_server: None,
            nfs_exports: Vec::new(),
            nfs_driver_mode: atlas_common::config::DriverMode::Fake,
            zfs_enable: false,
            zfs_host: None,
            zfs_pools: Vec::new(),
            zfs_driver_mode: atlas_common::config::DriverMode::Fake,
            san_enable: false,
            san_server: None,
            san_targets: Vec::new(),
            san_driver_mode: atlas_common::config::DriverMode::Fake,
            cloudblock_enable: false,
            cloudblock_server: None,
            cloudblock_targets: Vec::new(),
            cloudblock_driver_mode: atlas_common::config::DriverMode::Fake,
            oidc: None,
            rook_namespace: "rook-ceph".into(),
            rook_cluster_name: "rook-ceph".into(),
            dr_dataplane_verified: false,
        };
        let mut state = build_state(
            config,
            BuildOptions {
                enable_k8s: false,
                initial_discovery: false,
                enable_monitor: false,
            },
        )
        .await
        .unwrap();
        state.k8s = Some(Arc::new(
            K8sDriver::for_url(&format!("http://{kube}")).unwrap(),
        ));
        let gateway = serve(routes::router(state)).await;
        Env {
            base: format!("http://{gateway}/api/atlas/v1/kubernetes"),
            cluster,
        }
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        role: &str,
        tenant: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let (token, _, _) =
            atlas_gateway::auth::mint_token(SECRET, "svc", role, tenant, 600).unwrap();
        let mut request = reqwest::Client::new()
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }

    async fn create(&self, body: Value) -> (u16, Value) {
        self.send(
            Method::POST,
            "/volume-group-snapshots",
            "operator",
            "global",
            Some(body),
        )
        .await
    }
}

fn request(name: &str) -> Value {
    json!({ "namespace": "shop", "name": name, "match_labels": { "group": "db" } })
}

#[tokio::test]
async fn create_read_and_delete_a_group_snapshot() {
    let e = Env::new().await;
    let (status, classes) = e
        .send(
            Method::GET,
            "/volume-group-snapshot-classes",
            "operator",
            "global",
            None,
        )
        .await;
    assert_eq!(status, 200, "{classes}");
    assert_eq!(classes[0]["driver"], "rook-ceph.rbd.csi.ceph.com");

    let (status, made) = e.create(request("nightly")).await;
    assert_eq!(status, 202, "{made}");
    assert_eq!(made["selected_pvcs"], json!(["data", "wal"]));
    {
        let c = e.cluster.lock().unwrap();
        let object = &c.groups["shop/nightly"];
        assert_eq!(object["apiVersion"], "groupsnapshot.storage.k8s.io/v1");
        assert_eq!(object["kind"], "VolumeGroupSnapshot");
        assert_eq!(
            object["spec"],
            json!({ "volumeGroupSnapshotClassName": "zyvor-rbd-groupsnapclass",
                "source": { "selector": { "matchLabels": { "group": "db" } } } })
        );
    }
    assert_eq!(e.create(request("nightly")).await.0, 409);

    let (status, got) = e
        .send(
            Method::GET,
            "/volume-group-snapshots/shop/nightly",
            "operator",
            "global",
            None,
        )
        .await;
    assert_eq!(status, 200, "{got}");
    assert_eq!(got["group_snapshot"]["ready"], false);
    assert_eq!(
        got["members"],
        json!([{ "snapshot": "snapshot-a", "pvc": "data", "ready": true, "restore_size": "1Gi" }])
    );

    let (status, listed) = e
        .send(
            Method::GET,
            "/volume-group-snapshots",
            "operator",
            "global",
            None,
        )
        .await;
    assert_eq!(status, 200, "{listed}");
    assert_eq!(listed[0]["match_labels"], json!({ "group": "db" }));

    let url = "/volume-group-snapshots/shop/nightly";
    let delete = |role| e.send(Method::DELETE, url, role, "global", None);
    assert_eq!(delete("operator").await.0, 403);
    assert_eq!(delete("admin").await.0, 204);
    assert_eq!(delete("admin").await.0, 404);
}

#[tokio::test]
async fn a_group_snapshot_made_outside_atlas_is_not_deleted() {
    let e = Env::new().await;
    e.cluster.lock().unwrap().groups.insert(
        "shop/theirs".into(),
        json!({ "apiVersion": "groupsnapshot.storage.k8s.io/v1", "kind": "VolumeGroupSnapshot",
            "metadata": { "name": "theirs", "namespace": "shop" }, "spec": {} }),
    );
    let (status, body) = e
        .send(
            Method::DELETE,
            "/volume-group-snapshots/shop/theirs",
            "admin",
            "global",
            None,
        )
        .await;
    assert_eq!(status, 409, "{body}");
    assert!(e.cluster.lock().unwrap().groups.contains_key("shop/theirs"));
}

#[tokio::test]
async fn refuses_what_the_controller_would_fail_on() {
    let e = Env::new().await;
    let mut no_match = request("a");
    no_match["match_labels"] = json!({ "group": "none" });
    assert_eq!(e.create(no_match).await.0, 400);
    let mut no_class = request("a");
    no_class["class"] = json!("missing");
    assert_eq!(e.create(no_class).await.0, 400);
    let mut empty = request("a");
    empty["match_labels"] = json!({});
    assert_eq!(e.create(empty).await.0, 400);
    let mut injected = request("a");
    injected["match_labels"] = json!({ "group": "db,other!=x" });
    assert_eq!(e.create(injected).await.0, 400);

    e.cluster.lock().unwrap().second_pvc_phase = "Pending".into();
    let (status, body) = e.create(request("a")).await;
    assert_eq!(status, 409, "{body}");

    e.cluster.lock().unwrap().crds_missing = true;
    assert_eq!(e.create(request("a")).await.0, 503);
    assert!(e.cluster.lock().unwrap().groups.is_empty());
}

#[tokio::test]
async fn a_tenant_needs_a_grant_for_the_namespace() {
    let e = Env::new().await;
    let (status, _) = e
        .send(
            Method::POST,
            "/volume-group-snapshots",
            "operator",
            "tenant-a",
            Some(request("a")),
        )
        .await;
    assert_eq!(status, 403);
    for (path, expected) in [
        ("/volume-group-snapshots", 400),
        ("/volume-group-snapshots?namespace=shop", 403),
        ("/volume-group-snapshots/shop/a", 403),
    ] {
        let (status, _) = e
            .send(Method::GET, path, "operator", "tenant-a", None)
            .await;
        assert_eq!(status, expected, "{path}");
    }
    // The platform's own namespace is closed to everyone.
    let mut rook = request("a");
    rook["namespace"] = json!("rook-ceph");
    assert_eq!(e.create(rook).await.0, 403);
    let c = e.cluster.lock().unwrap();
    assert!(c.groups.is_empty() && c.selectors.is_empty());
}

#[tokio::test]
async fn schedules_are_validated_listed_and_deleted_per_tenant() {
    let e = Env::new().await;
    let url = "/volume-group-snapshot-schedules";
    let mut body = request("nightly");
    body["interval_secs"] = json!(3600);
    body["keep"] = json!(7);
    let post = |tenant, body: Value| e.send(Method::POST, url, "operator", tenant, Some(body));

    assert_eq!(post("tenant-a", body.clone()).await.0, 403);
    let mut often = body.clone();
    often["interval_secs"] = json!(1);
    assert_eq!(post("global", often).await.0, 400);
    let mut nothing = body.clone();
    nothing["match_labels"] = json!({ "group": "none" });
    assert_eq!(post("global", nothing).await.0, 400);

    let (status, made) = post("global", body).await;
    assert_eq!(status, 201, "{made}");
    assert_eq!(made["keep"], 7);
    assert_eq!(made["class"], "zyvor-rbd-groupsnapclass");
    // Creating a schedule takes no snapshot.
    assert!(e.cluster.lock().unwrap().groups.is_empty());

    let get = |tenant| e.send(Method::GET, url, "operator", tenant, None);
    assert_eq!(get("global").await.1[0]["id"], made["id"]);
    assert_eq!(get("tenant-a").await.1, json!([]));
    let one = format!("{url}/{}", made["id"].as_str().unwrap());
    let delete = |tenant| e.send(Method::DELETE, &one, "operator", tenant, None);
    assert_eq!(delete("tenant-a").await.0, 404);
    assert_eq!(delete("global").await.0, 204);
    assert_eq!(delete("global").await.0, 404);
}
