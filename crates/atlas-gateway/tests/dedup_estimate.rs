// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! `GET /pools/{id}/dedup-estimate` through the gateway against the fake Ceph and ZFS drivers.

use std::net::SocketAddr;

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};
use serde_json::Value;

mod common;

async fn spawn() -> SocketAddr {
    spawn_with(
        atlas_common::config::DriverMode::Fake,
        atlas_common::config::DriverMode::Fake,
    )
    .await
}

async fn spawn_with(
    nfs_driver_mode: atlas_common::config::DriverMode,
    zfs_driver_mode: atlas_common::config::DriverMode,
) -> SocketAddr {
    let database_url = common::fresh_database_url("dedup_estimate").await;
    let config = Config {
        bind_addr: "127.0.0.1:0".into(),
        grpc_addr: "127.0.0.1:0".into(),
        database_url,
        ceph_driver_mode: CephDriverMode::Fake,
        kubeconfig_path: None,
        jwt_secret: "dedup-test-secret-at-least-32-bytes!".into(),
        jwt_secret_previous: None,
        auth_required: false,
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
        nfs_driver_mode,
        zfs_enable: true,
        zfs_host: Some("zfs01.example.test".into()),
        zfs_pools: Vec::new(),
        zfs_driver_mode,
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
    .expect("build_state");
    let app = routes::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

async fn pool_id(c: &reqwest::Client, base: &str, kind: &str) -> String {
    let pools: Value = c
        .get(format!("{base}/pools"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    pools
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["kind"] == kind)
        .unwrap_or_else(|| panic!("no {kind} pool in {pools}"))["id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test]
async fn estimates_dedup_on_an_rbd_pool() {
    let base = format!("http://{}/api/atlas/v1", spawn().await);
    let c = reqwest::Client::new();
    let id = pool_id(&c, &base, "rbd").await;
    let r = c
        .get(format!(
            "{base}/pools/{id}/dedup-estimate?max_bytes=1048576"
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let e: Value = r.json().await.unwrap();
    assert_eq!(e["method"], "block_hash_scan");
    assert!(e["dedup_ratio"].as_f64().unwrap() > 2.0, "{e}");
    assert_eq!(e["lower_bound"], false);
}

#[tokio::test]
async fn estimates_dedup_on_a_zfs_pool_with_the_simulated_ddt() {
    let base = format!("http://{}/api/atlas/v1", spawn().await);
    let c = reqwest::Client::new();
    let pools: Value = c
        .get(format!("{base}/pools"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let zfs = pools
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["id"].as_str().unwrap().starts_with("pool_zfs"))
        .unwrap_or_else(|| panic!("no zfs pool in {pools}"));
    let id = zfs["id"].as_str().unwrap();
    let e: Value = c
        .get(format!("{base}/pools/{id}/dedup-estimate"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(e["method"], "zdb_simulated_ddt");
    assert_eq!(e["dedup_ratio"], 1.33);
}

#[tokio::test]
async fn unsupported_pool_kinds_and_unknown_pools_are_refused() {
    let base = format!("http://{}/api/atlas/v1", spawn().await);
    let c = reqwest::Client::new();
    let rgw = pool_id(&c, &base, "rgw").await;
    // The Ceph driver only estimates RBD pools.
    assert_eq!(
        c.get(format!("{base}/pools/{rgw}/dedup-estimate"))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        c.get(format!("{base}/pools/pool_nope/dedup-estimate"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
}

/// Poll `GET /jobs/{id}` until the job leaves `queued`/`running`.
async fn finished(c: &reqwest::Client, base: &str, job_id: &str) -> Value {
    for _ in 0..100 {
        let j: Value = c
            .get(format!("{base}/jobs/{job_id}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if !matches!(j["state"].as_str(), Some("queued" | "running" | "pending")) {
            return j;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("job {job_id} did not finish");
}

#[tokio::test]
async fn a_background_estimate_runs_as_a_job_and_keeps_its_result() {
    let base = format!("http://{}/api/atlas/v1", spawn().await);
    let c = reqwest::Client::new();
    let id = pool_id(&c, &base, "rbd").await;
    let r = c
        .post(format!("{base}/pools/{id}/dedup-estimate"))
        .json(&serde_json::json!({ "max_bytes": 1048576 }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    let accepted: Value = r.json().await.unwrap();
    let job_id = accepted["job_id"].as_str().unwrap();
    assert_eq!(accepted["resource"]["pool_id"], id.as_str());

    let job = finished(&c, &base, job_id).await;
    assert_eq!(job["job_type"], "dedup.estimate", "{job}");
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["result"]["method"], "block_hash_scan");
    assert_eq!(job["result"]["pool_id"], id.as_str());
    assert!(
        job["result"]["dedup_ratio"].as_f64().unwrap() > 2.0,
        "{job}"
    );
}

#[tokio::test]
async fn a_background_estimate_works_for_zfs_with_no_body() {
    let base = format!("http://{}/api/atlas/v1", spawn().await);
    let c = reqwest::Client::new();
    let pools: Value = c
        .get(format!("{base}/pools"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let zfs = pools
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["kind"] == "zpool")
        .expect("a zpool");
    let id = zfs["id"].as_str().unwrap();
    let r = c
        .post(format!("{base}/pools/{id}/dedup-estimate"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 202);
    let job_id = r.json::<Value>().await.unwrap()["job_id"]
        .as_str()
        .unwrap()
        .to_string();
    let job = finished(&c, &base, &job_id).await;
    assert_eq!(job["state"], "succeeded", "{job}");
    assert_eq!(job["result"]["method"], "zdb_simulated_ddt");
}

#[tokio::test]
async fn an_unsupported_pool_is_refused_before_it_is_queued() {
    let base = format!("http://{}/api/atlas/v1", spawn().await);
    let c = reqwest::Client::new();
    let rgw = pool_id(&c, &base, "rgw").await;
    assert_eq!(
        c.post(format!("{base}/pools/{rgw}/dedup-estimate"))
            .send()
            .await
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        c.post(format!("{base}/pools/pool_nope/dedup-estimate"))
            .send()
            .await
            .unwrap()
            .status(),
        404
    );
    let jobs: Value = c
        .get(format!("{base}/jobs"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !jobs.to_string().contains("dedup.estimate"),
        "a refused request must not leave a job behind: {jobs}"
    );
}

/// The block ransomware route over the fake Ceph driver (`docs/WORM.md`).
#[tokio::test]
async fn assesses_the_changes_between_two_rbd_snapshots() {
    let base = format!("http://{}/api/atlas/v1", spawn().await);
    let c = reqwest::Client::new();
    let vols: Value = c
        .get(format!("{base}/volumes"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = vols
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "billing-db-01-root")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    for (to, verdict) in [("b-encrypted", "suspicious"), ("b", "normal")] {
        let r = c
            .get(format!(
                "{base}/volumes/{id}/ransomware/block?from=a&to={to}"
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let a: Value = r.json().await.unwrap();
        assert_eq!(a["verdict"], verdict, "{a}");
        assert_eq!(a["status"], "complete");
        assert_eq!(a["can_execute"], false);
    }
    let r = c
        .get(format!("{base}/volumes/{id}/ransomware/block?from=a&to=a"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
}

/// The changed-blocks route over the fake Ceph driver (`docs/CHANGED_BLOCKS.md`).
#[tokio::test]
async fn pages_the_changed_blocks_between_two_rbd_snapshots() {
    let base = format!("http://{}/api/atlas/v1", spawn().await);
    let c = reqwest::Client::new();
    let vols: Value = c
        .get(format!("{base}/volumes"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = vols
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["name"] == "billing-db-01-root")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let url = format!("{base}/volumes/{id}/changed-blocks");

    let mut extents = Vec::new();
    let mut start = 0u64;
    loop {
        let page: Value = c
            .get(format!(
                "{url}?from=a&to=b&max_results=2&start_offset={start}"
            ))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(page["volume_size_bytes"], 64u64 << 22, "{page}");
        extents.extend(page["extents"].as_array().unwrap().clone());
        match page["next_offset"].as_u64() {
            Some(n) => start = n,
            None => break,
        }
    }
    assert_eq!(extents.len(), 3);
    assert_eq!(extents[1]["zeroed"], true);

    let full: Value = c
        .get(format!("{url}?to=b&whole_object=true"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(full["from"].is_null());
    assert_eq!(full["extents"][1]["length"], 4u64 << 20);

    for bad in ["from=a&to=a", "from=a&to=-b", "from=a"] {
        let r = c.get(format!("{url}?{bad}")).send().await.unwrap();
        assert_eq!(r.status(), 400, "{bad}");
    }
}
