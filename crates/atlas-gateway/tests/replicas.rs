// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Gateways sharing one database: a second one leaves the first one's running jobs alone, and the
//! maintenance pause is stored. Runs on SQLite, or on Postgres with `ATLAS_TEST_DATABASE_URL`.

use std::time::Duration;

use atlas_common::Config;
use atlas_gateway::startup::{build_state, BuildOptions};
use atlas_gateway::{routes, AppState};
use serde_json::{json, Value};

mod common;

async fn boot(database_url: &str) -> AppState {
    build_state(
        Config {
            database_url: database_url.into(),
            ..Config::default()
        },
        BuildOptions {
            enable_k8s: false,
            initial_discovery: false,
            enable_monitor: false,
        },
    )
    .await
    .unwrap()
}

async fn serve(state: AppState) -> String {
    let app = routes::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}/api/atlas/v1")
}

async fn state_of(s: &AppState, id: &str) -> String {
    atlas_inventory::jobs::get_job(&s.pool, id)
        .await
        .unwrap()
        .unwrap()
        .state
}

#[tokio::test]
async fn a_second_replica_leaves_a_running_job_alone() {
    let db = common::fresh_database_url("replica-jobs").await;
    let first = boot(&db).await;
    sqlx::query(
        "INSERT INTO storage_jobs (id, tenant_id, job_type, state, requested_by, request)
         VALUES ('j_theirs', 't', 'volume.create', 'queued', 'tester', '{}')",
    )
    .execute(&first.pool)
    .await
    .unwrap();
    assert!(
        atlas_inventory::jobs::try_claim(&first.pool, "j_theirs", "replica-a")
            .await
            .unwrap()
    );
    tokio::time::sleep(Duration::from_millis(20)).await;

    let second = boot(&db).await;
    for _ in 0..30 {
        assert_eq!(state_of(&second, "j_theirs").await, "running");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn a_job_is_failed_once_its_owner_falls_silent() {
    let db = common::fresh_database_url("replica-orphan").await;
    let url = db.clone();
    let pool = atlas_inventory::connect(&url).await.unwrap();
    atlas_inventory::migrate(&pool, &url).await.unwrap();
    sqlx::query(
        "INSERT INTO storage_jobs (id, tenant_id, job_type, state, requested_by, request)
         VALUES ('j_owned', 't', 'volume.create', 'queued', 'tester', '{}')",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert!(
        atlas_inventory::jobs::try_claim(&pool, "j_owned", "replica-a")
            .await
            .unwrap()
    );

    let lease = Duration::from_secs(2);
    let _other = atlas_jobs::JobEngine::start_with(
        pool.clone(),
        None,
        atlas_jobs::JobEngineOptions {
            poll_secs: 0,
            stale_secs: 0,
            lease,
        },
    );
    let state = || async {
        atlas_inventory::jobs::get_job(&pool, "j_owned")
            .await
            .unwrap()
            .unwrap()
    };
    // Heartbeats keep it for as long as they last, well past the lease.
    for _ in 0..20 {
        assert!(
            atlas_inventory::jobs::heartbeat(&pool, "j_owned", "replica-a")
                .await
                .unwrap()
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(state().await.state, "running");
    // Then they stop.
    for _ in 0..100 {
        if state().await.state == "failed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let job = state().await;
    assert_eq!(job.state, "failed");
    assert!(job.error.unwrap_or_default().contains("interrupted"));
}

#[tokio::test]
async fn the_maintenance_pause_survives_a_restart_and_covers_other_replicas() {
    let db = common::fresh_database_url("replica-pause").await;
    let c = reqwest::Client::new();
    // A replica that was already running when the pause was set.
    let peer = boot(&db).await;
    let peer_url = serve(peer.clone()).await;
    let first = serve(boot(&db).await).await;
    let set = |base: String, paused: bool| {
        let c = c.clone();
        async move {
            let r = c
                .post(format!("{base}/maintenance"))
                .json(&json!({ "paused": paused }))
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), 200);
        }
    };
    set(first, true).await;

    let restarted = serve(boot(&db).await).await;
    for base in [&restarted, &peer_url] {
        let m: Value = c
            .get(format!("{base}/maintenance"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(m["paused"], true);
        let job: Value = c
            .post(format!("{base}/osds/5/out"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let id = job["job_id"].as_str().unwrap().to_string();
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(state_of(&peer, &id).await, "queued", "held while paused");
    }

    set(restarted, false).await;
    for _ in 0..100 {
        let left = atlas_inventory::jobs::list_jobs_filtered(&peer.pool, Some("queued"), 10)
            .await
            .unwrap();
        if left.is_empty() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("held jobs did not drain after resume");
}
