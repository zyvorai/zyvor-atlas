// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Install checks on `/doctor`: the fake Ceph driver plus a stand-in Kubernetes API, and who may
//! see the results.

use std::net::SocketAddr;
use std::sync::Arc;

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_driver_k8s::K8sDriver;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};
use axum::{extract::Request, http::StatusCode, Json, Router};
use serde_json::{json, Value};

mod common;

const SECRET: &str = "doctor-test-secret-key-at-least-32-bytes";

fn config(database_url: String, auth_required: bool) -> Config {
    Config {
        bind_addr: "127.0.0.1:0".into(),
        grpc_addr: "127.0.0.1:0".into(),
        database_url,
        ceph_driver_mode: CephDriverMode::Fake,
        kubeconfig_path: None,
        jwt_secret: SECRET.into(),
        jwt_secret_previous: None,
        auth_required,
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
    }
}

async fn serve(app: Router) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    addr
}

/// A cluster with the RBD block class only: no object store, no file or snapshot class.
async fn fake_kube(req: Request) -> (StatusCode, Json<Value>) {
    let path = req.uri().path();
    let items = if path.ends_with("/storageclasses") {
        json!([{ "metadata": { "name": "zyvor-rbd-prod" },
                 "provisioner": "rook-ceph.rbd.csi.ceph.com" }])
    } else {
        json!([])
    };
    (
        StatusCode::OK,
        Json(json!({ "apiVersion": "v1", "kind": "List", "metadata": {}, "items": items })),
    )
}

async fn spawn(auth_required: bool) -> SocketAddr {
    let database_url = common::fresh_database_url("doctor").await;
    let mut state = build_state(
        config(database_url, auth_required),
        BuildOptions {
            enable_k8s: false,
            initial_discovery: false,
            enable_monitor: false,
        },
    )
    .await
    .unwrap();
    let kube = serve(Router::new().fallback(fake_kube)).await;
    state.k8s = Some(Arc::new(
        K8sDriver::for_url(&format!("http://{kube}")).unwrap(),
    ));
    serve(routes::router(state)).await
}

fn status<'a>(doc: &'a Value, id: &str) -> &'a str {
    doc["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["id"] == id)
        .unwrap()["status"]
        .as_str()
        .unwrap()
}

#[tokio::test]
async fn doctor_reports_what_the_install_is_missing() {
    let addr = spawn(false).await;
    let doc: Value = reqwest::get(format!("http://{addr}/doctor"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status(&doc, "default_rbd_pool"), "ok");
    assert_eq!(status(&doc, "rbd_mirroring"), "ok");
    assert_eq!(status(&doc, "object_store"), "fail");
    assert_eq!(status(&doc, "storage_classes"), "warn");
    assert_eq!(status(&doc, "volume_snapshot_classes"), "fail");
    // The production rules are opt-in (ATLAS_DEPLOYMENT_PROFILE).
    assert_eq!(status(&doc, "production_settings"), "skip");
    assert_eq!(doc["checks_summary"]["fail"], 2);
}

#[tokio::test]
async fn check_results_are_for_platform_operators_only() {
    let addr = spawn(true).await;
    let c = reqwest::Client::new();

    let public: Value = c
        .get(format!("http://{addr}/doctor"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(public.get("checks").is_none());
    assert!(public["checks_hint"].is_string());

    let url = format!("http://{addr}/api/atlas/v1/doctor");
    assert_eq!(c.get(&url).send().await.unwrap().status(), 401);
    for (role, tenant, expected) in [
        ("viewer", "global", 403),
        ("operator", "tenant-a", 403),
        ("operator", "global", 200),
    ] {
        let (token, _, _) =
            atlas_gateway::auth::mint_token(SECRET, "svc", role, tenant, 600).unwrap();
        let r = c.get(&url).bearer_auth(token).send().await.unwrap();
        assert_eq!(r.status(), expected, "{role}/{tenant}");
    }
}
