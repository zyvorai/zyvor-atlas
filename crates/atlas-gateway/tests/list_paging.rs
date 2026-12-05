// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! List paging: `?limit=&offset=` and `X-Total-Count` on /volumes, /snapshots and /jobs.

mod common;

use std::collections::HashSet;
use std::net::SocketAddr;

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};
use serde_json::Value;

async fn spawn() -> (SocketAddr, sqlx::AnyPool) {
    let database_url = common::fresh_database_url("paging").await;
    let config = Config {
        bind_addr: "127.0.0.1:0".into(),
        grpc_addr: "127.0.0.1:0".into(),
        database_url,
        ceph_driver_mode: CephDriverMode::Fake,
        kubeconfig_path: None,
        jwt_secret: "lifecycle-test-secret-at-least-32-bytes".into(),
        jwt_secret_previous: None,
        auth_required: false,
        bootstrap_admin_token: None,
        admin_username: "admin".into(),
        admin_password: "Admin@321".into(),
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
            initial_discovery: false,
            enable_monitor: false,
        },
    )
    .await
    .expect("build_state");
    let pool = state.pool.clone();
    let app = routes::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, pool)
}

async fn total(r: &reqwest::Response) -> usize {
    r.headers()["x-total-count"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn volumes_page_with_total_count() {
    let (addr, pool) = spawn().await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = reqwest::Client::new();
    for i in 0..5 {
        sqlx::query(
            "INSERT INTO storage_volumes (id, tenant_id, backend_id, name, kind, size_bytes, state)
             VALUES ($1, 't', 'bkd_ceph_lab', $2, 'block', 1073741824, 'bound')",
        )
        .bind(format!("pv{i}"))
        .bind(format!("pv{i}"))
        .execute(&pool)
        .await
        .unwrap();
    }
    let r = c.get(format!("{base}/volumes")).send().await.unwrap();
    assert_eq!(total(&r).await, 5);
    assert_eq!(r.json::<Vec<Value>>().await.unwrap().len(), 5);

    let r = c
        .get(format!("{base}/volumes?limit=2&offset=1"))
        .send()
        .await
        .unwrap();
    assert_eq!(total(&r).await, 5);
    assert_eq!(r.json::<Vec<Value>>().await.unwrap().len(), 2);

    let r = c
        .get(format!("{base}/volumes?limit=0"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    let r = c
        .get(format!("{base}/volumes?offset=-1"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
}

#[tokio::test]
async fn snapshots_and_jobs_accept_paging() {
    let (addr, _pool) = spawn().await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = reqwest::Client::new();
    let r = c
        .get(format!("{base}/snapshots?limit=1"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(total(&r).await, 0);
    let r = c
        .get(format!("{base}/jobs?limit=5&state=succeeded"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert!(r.headers().contains_key("x-total-count"));
    let r = c
        .get(format!("{base}/jobs?limit=5000"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
}

async fn ids(r: reqwest::Response) -> Vec<String> {
    r.json::<Vec<Value>>()
        .await
        .unwrap()
        .iter()
        .map(|v| v["id"].as_str().unwrap().to_string())
        .collect()
}

/// Walk `path` page by page and return every id in order.
async fn walk(c: &reqwest::Client, path: &str, size: usize) -> Vec<String> {
    let mut all = Vec::new();
    let sep = if path.contains('?') { '&' } else { '?' };
    for page in 0.. {
        let r = c
            .get(format!("{path}{sep}limit={size}&offset={}", page * size))
            .send()
            .await
            .unwrap();
        let got = ids(r).await;
        let n = got.len();
        all.extend(got);
        if n < size {
            break;
        }
    }
    all
}

fn assert_exact(walked: &[String], expect: usize, what: &str) {
    let uniq: HashSet<&String> = walked.iter().collect();
    assert_eq!(
        walked.len(),
        expect,
        "{what}: a row was skipped or repeated"
    );
    assert_eq!(uniq.len(), expect, "{what}: duplicate across pages");
}

/// Rows that share one `created_at` / one `name` page without a duplicate or a skip: the order
/// has a unique `id` tiebreak.
#[tokio::test]
async fn identical_created_at_and_name_page_without_duplicates_or_skips() {
    let (addr, pool) = spawn().await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = reqwest::Client::new();
    let ts = "2026-01-01T00:00:00.000Z";
    for i in 0..11 {
        // Volumes: the same name (names are not unique) on every row.
        sqlx::query(
            "INSERT INTO storage_volumes (id, tenant_id, backend_id, name, kind, size_bytes, state)
             VALUES ($1, 't', 'bkd_ceph_lab', 'same-name', 'block', 1073741824, 'bound')",
        )
        .bind(format!("v{i:02}"))
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO storage_snapshots (id, tenant_id, volume_id, name, state, created_at)
             VALUES ($1, 't', 'v00', 'same', 'ready', $2)",
        )
        .bind(format!("s{i:02}"))
        .bind(ts)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO storage_jobs (id, tenant_id, job_type, state, requested_by, created_at)
             VALUES ($1, 't', 'volume.create', 'succeeded', 'u', $2)",
        )
        .bind(format!("j{i:02}"))
        .bind(ts)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO storage_buckets (id, tenant_id, name, created_at) VALUES ($1, 't', 'b', $2)",
        )
        .bind(format!("b{i:02}"))
        .bind(ts)
        .execute(&pool)
        .await
        .unwrap();
    }
    for size in [1, 3, 4, 11] {
        assert_exact(
            &walk(&c, &format!("{base}/volumes"), size).await,
            11,
            "volumes",
        );
        assert_exact(
            &walk(&c, &format!("{base}/snapshots"), size).await,
            11,
            "snapshots",
        );
        assert_exact(&walk(&c, &format!("{base}/jobs"), size).await, 11, "jobs");
        assert_exact(
            &walk(&c, &format!("{base}/jobs?state=succeeded"), size).await,
            11,
            "jobs?state",
        );
    }
    // The same order every time, and the SQL page agrees with the unpaged inventory list.
    let whole = atlas_inventory::list_volumes(&pool).await.unwrap();
    let want: Vec<String> = whole.into_iter().map(|v| v.id).collect();
    assert_eq!(walk(&c, &format!("{base}/volumes"), 4).await, want);

    // Buckets (inventory level; the REST list is unpaged).
    let mut seen = Vec::new();
    for page in 0..4 {
        let (rows, total) =
            atlas_inventory::buckets::list_buckets_page(&pool, Some("t"), Some(3), page * 3)
                .await
                .unwrap();
        assert_eq!(total, 11);
        seen.extend(rows.into_iter().map(|b| b.id));
    }
    assert_exact(&seen, 11, "buckets");
}

/// `X-Total-Count` on /jobs is the true total for the filter, not `min(total, offset + limit)`.
#[tokio::test]
async fn jobs_total_is_the_true_total_and_respects_the_state_filter() {
    let (addr, pool) = spawn().await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = reqwest::Client::new();
    for i in 0..7 {
        sqlx::query(
            "INSERT INTO storage_jobs (id, tenant_id, job_type, state, requested_by)
             VALUES ($1, 't', 'volume.create', $2, 'u')",
        )
        .bind(format!("j{i}"))
        .bind(if i < 5 { "succeeded" } else { "failed" })
        .execute(&pool)
        .await
        .unwrap();
    }
    let r = c.get(format!("{base}/jobs?limit=2")).send().await.unwrap();
    assert_eq!(total(&r).await, 7);
    assert_eq!(ids(r).await.len(), 2);
    let r = c
        .get(format!("{base}/jobs?limit=2&offset=1"))
        .send()
        .await
        .unwrap();
    assert_eq!(total(&r).await, 7);
    let r = c
        .get(format!("{base}/jobs?state=succeeded&limit=1"))
        .send()
        .await
        .unwrap();
    assert_eq!(total(&r).await, 5);
    let r = c
        .get(format!("{base}/jobs?state=failed&offset=100"))
        .send()
        .await
        .unwrap();
    assert_eq!(total(&r).await, 2);
    assert!(ids(r).await.is_empty());
    // Volumes with a filter: total counts only matching rows.
    let r = c
        .get(format!("{base}/volumes?state=nope&limit=2"))
        .send()
        .await
        .unwrap();
    assert_eq!(total(&r).await, 0);
}

/// An oversized offset is a 400 (no overflow, no unbounded scan), on every paged list.
#[tokio::test]
async fn oversized_offset_is_a_400() {
    let (addr, _pool) = spawn().await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = reqwest::Client::new();
    for path in ["volumes", "snapshots", "jobs"] {
        for off in ["1000001", "9223372036854775807"] {
            let r = c
                .get(format!("{base}/{path}?offset={off}"))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 400, "{path} offset={off}");
            let r = c
                .get(format!("{base}/{path}?limit=1000&offset={off}"))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 400, "{path} limit+offset={off}");
        }
        let r = c
            .get(format!("{base}/{path}?offset=1000000"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "{path} offset at the cap");
    }
}
