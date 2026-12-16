// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Tenant isolation for gRPC `ListPools` / `GetMetricsSummary` and for the Ops Advisor and incident
//! views (`POST /ai/advisor`, `GET /ai/incidents`): a tenant-confined caller sees only the pools of
//! clusters holding its volumes, its own counts, and findings about its own resources.

use atlas_api_types::{StorageVolume, VolumeKind};
use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::proto::atlas_storage_client::AtlasStorageClient;
use atlas_gateway::proto::Empty;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};
use serde_json::{json, Value};
use tonic::Request;

mod common;

const SECRET: &str = "grpc-advisor-secret";

fn vol(id: &str) -> StorageVolume {
    StorageVolume {
        id: id.into(),
        cluster_id: None,
        pool_id: None,
        name: id.into(),
        kind: VolumeKind::Block,
        backend_native_id: None,
        size_bytes: 1 << 30,
        used_bytes: None,
        state: "available".into(),
        health: Default::default(),
        kubernetes_namespace: Some("default".into()),
        pvc_name: Some(id.into()),
        storage_class_name: None,
    }
}

fn with_token<T>(msg: T, token: &str) -> Request<T> {
    let mut r = Request::new(msg);
    r.metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    r
}

fn token(role: &str, tenant: &str) -> String {
    atlas_gateway::auth::mint_token(SECRET, "tester", role, tenant, 3600)
        .unwrap()
        .0
}

async fn rest(client: &reqwest::Client, base: &str, tok: &str, post: bool, path: &str) -> Value {
    let url = format!("{base}/api/atlas/v1{path}");
    let req = if post {
        client
            .post(url)
            .json(&json!({ "question": "how are we doing?", "mode": "local" }))
    } else {
        client.get(url)
    };
    let resp = req.bearer_auth(tok).send().await.unwrap();
    assert!(resp.status().is_success(), "{path}: {}", resp.status());
    resp.json().await.unwrap()
}

#[tokio::test]
async fn grpc_pools_metrics_and_advisor_are_tenant_confined() {
    let database_url = common::fresh_database_url("grpc-advisor").await;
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
    let state = build_state(
        config,
        BuildOptions {
            enable_k8s: false,
            initial_discovery: true,
            enable_monitor: false,
        },
    )
    .await
    .unwrap();
    let pool = state.pool.clone();
    atlas_inventory::upsert_volume(&pool, "bkd_ceph_lab", "acme", &vol("vol_acme"), None)
        .await
        .unwrap();
    atlas_inventory::upsert_volume(&pool, "bkd_ceph_lab", "globex", &vol("vol_globex"), None)
        .await
        .unwrap();
    // A shared-infrastructure alert and one on acme's volume.
    atlas_inventory::alerts::upsert_open(
        &pool,
        "alert_cluster_down",
        "critical",
        "monitor",
        "cluster",
        "clu_lab",
        "cluster ceph-lab-secret is down",
        "d",
        &json!({}),
    )
    .await
    .unwrap();
    atlas_inventory::alerts::upsert_open(
        &pool,
        "alert_vol_acme",
        "warning",
        "monitor",
        "volume",
        "vol_acme",
        "acme volume is slow",
        "d",
        &json!({}),
    )
    .await
    .unwrap();
    // One failed job for acme and one for globex.
    for (id, tenant) in [("job_acme_f", "acme"), ("job_globex_f", "globex")] {
        atlas_inventory::jobs::insert_job(
            &pool,
            id,
            tenant,
            "volume.create",
            "t",
            &json!({}),
            None,
        )
        .await
        .unwrap();
        atlas_inventory::jobs::mark_failed(&pool, id, "boom")
            .await
            .unwrap();
    }

    let grpc_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let grpc_addr = grpc_listener.local_addr().unwrap();
    let grpc_state = state.clone();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(atlas_gateway::grpc::service(grpc_state))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(
                grpc_listener,
            ))
            .await
            .unwrap();
    });
    let app = routes::router(state);
    let http_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(http_listener, app).await.unwrap();
    });

    let mut grpc = AtlasStorageClient::connect(format!("http://{grpc_addr}"))
        .await
        .unwrap();
    let acme = token("operator", "acme");
    let nobody = token("operator", "nobody");
    let platform = token("operator", "global");
    let admin = token("admin", "global");

    // ListPools: the platform and an admin see every pool; a tenant only those of its clusters.
    let all = grpc
        .list_pools(with_token(Empty {}, &admin))
        .await
        .unwrap()
        .into_inner()
        .pools;
    assert!(!all.is_empty());
    let plat = grpc
        .list_pools(with_token(Empty {}, &platform))
        .await
        .unwrap()
        .into_inner()
        .pools;
    assert_eq!(plat.len(), all.len());
    let mine = grpc
        .list_pools(with_token(Empty {}, &acme))
        .await
        .unwrap()
        .into_inner()
        .pools;
    assert!(!mine.is_empty() && mine.iter().all(|p| all.iter().any(|a| a.id == p.id)));
    let none = grpc
        .list_pools(with_token(Empty {}, &nobody))
        .await
        .unwrap()
        .into_inner()
        .pools;
    assert!(none.is_empty(), "a tenant with no volumes sees no pools");

    // GetMetricsSummary: own counts with the infrastructure figures zeroed; platform unchanged.
    let m = grpc
        .get_metrics_summary(with_token(Empty {}, &acme))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(m.volumes, 1);
    assert_eq!(m.raw_capacity_bytes, 0);
    assert_eq!(m.pools, 0);
    let m = grpc
        .get_metrics_summary(with_token(Empty {}, &nobody))
        .await
        .unwrap()
        .into_inner();
    assert_eq!((m.volumes, m.clusters), (0, 0));
    for tok in [&platform, &admin] {
        let m = grpc
            .get_metrics_summary(with_token(Empty {}, tok))
            .await
            .unwrap()
            .into_inner();
        assert!(m.raw_capacity_bytes > 0 && m.volumes >= 2 && m.pools > 0);
    }

    // Ops Advisor: a tenant sees its own alert and failed job, nothing about the platform.
    let base = format!("http://{http_addr}");
    let http = reqwest::Client::new();
    let a = rest(&http, &base, &acme, true, "/ai/advisor").await;
    let e = &a["evidence"];
    assert_eq!(e["open_alerts"], 1, "{a}");
    assert_eq!(e["critical_alerts"], 0, "{a}");
    assert_eq!(e["failed_jobs_15m"], 1, "{a}");
    assert_eq!(e["capacity_used_percent"].as_f64(), Some(0.0), "{a}");
    assert_eq!(e["alert_titles"], json!(["acme volume is slow"]), "{a}");
    assert!(!a.to_string().contains("ceph-lab-secret"), "{a}");
    let a = rest(&http, &base, &nobody, true, "/ai/advisor").await;
    assert_eq!(a["evidence"]["open_alerts"], 0, "{a}");
    assert_eq!(a["evidence"]["failed_jobs_15m"], 0, "{a}");
    assert!(a["evidence"]["nvme_attention"]
        .as_array()
        .unwrap()
        .is_empty());
    let a = rest(&http, &base, &platform, true, "/ai/advisor").await;
    assert!(a["evidence"]["open_alerts"].as_i64().unwrap() >= 2, "{a}");
    assert!(
        a["evidence"]["failed_jobs_15m"].as_i64().unwrap() >= 2,
        "{a}"
    );

    // Incidents: same confinement.
    let i = rest(&http, &base, &acme, false, "/ai/incidents").await;
    assert!(!i.to_string().contains("ceph-lab-secret"), "{i}");
    assert!(i.to_string().contains("acme volume is slow"), "{i}");
    let i = rest(&http, &base, &nobody, false, "/ai/incidents").await;
    assert_eq!(i["count"], 0, "{i}");
    let i = rest(&http, &base, &platform, false, "/ai/incidents").await;
    assert!(i.to_string().contains("ceph-lab-secret"), "{i}");
}
