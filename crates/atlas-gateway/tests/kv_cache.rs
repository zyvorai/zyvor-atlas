// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! KV-cache location registration, tenant scoping and policy over HTTP. Listing and eviction need
//! a bucket Secret from Kubernetes, so they are unit tested in `routes/kv_cache.rs` instead.

use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};
use serde_json::{json, Value};

mod common;

async fn spawn() -> (String, sqlx::AnyPool) {
    let mut config = Config::from_env();
    config.database_url = common::fresh_database_url("kv-cache").await;
    config.auth_required = false;
    config.kubeconfig_path = None;
    let state = build_state(
        config,
        BuildOptions {
            enable_k8s: false,
            initial_discovery: false,
            enable_monitor: false,
        },
    )
    .await
    .unwrap();
    let pool = state.pool.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/api/atlas/v1", listener.local_addr().unwrap());
    let app = routes::router(state);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, pool)
}

#[tokio::test]
async fn register_validate_and_unregister() {
    let (base, pool) = spawn().await;
    atlas_inventory::buckets::insert_bucket(
        &pool,
        "bkt_kv",
        "global",
        "kv",
        "bkd_ceph_lab",
        "rook-ceph",
        "kv",
        "zyvor-rgw-bucket",
    )
    .await
    .unwrap();
    atlas_inventory::buckets::set_bound(&pool, "bkt_kv", "kv-1", "http://rgw:80", "", "kv")
        .await
        .unwrap();
    let http = reqwest::Client::new();
    let create = |name: &str, prefix: &str| {
        http.post(format!("{base}/kv-cache"))
            .json(&json!({ "name": name, "bucket_id": "bkt_kv", "prefix": prefix }))
            .send()
    };
    for bad in ["", "/", "../", "a/../b/"] {
        assert_eq!(create("bad", bad).await.unwrap().status(), 400, "{bad:?}");
    }
    let made = create("one", "lmcache/").await.unwrap();
    assert_eq!(made.status(), 201);
    let made: Value = made.json().await.unwrap();
    let id = made["id"].as_str().unwrap();
    // Same name, same prefix, a parent and a child of it.
    for (name, prefix) in [
        ("one", "other/"),
        ("two", "lmcache/"),
        ("three", "lmcache/model/"),
    ] {
        assert_eq!(create(name, prefix).await.unwrap().status(), 409);
    }

    let url = format!("{base}/kv-cache/{id}");
    let cleanup = || {
        http.post(format!("{url}/cleanup"))
            .json(&json!({ "apply": true }))
            .send()
    };
    // No limits, nothing to clean by.
    assert_eq!(cleanup().await.unwrap().status(), 400);
    let updated: Value = http
        .put(&url)
        .json(&json!({ "max_age_secs": 60 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated["max_age_secs"], 60);
    assert_eq!(updated["max_bytes"], 0);
    // Scheduled cleanup is off until asked for, needs a limit and a sane interval.
    assert_eq!(made["auto_cleanup"], false);
    assert_eq!(updated["auto_cleanup"], false);
    let put = |body: Value| http.put(&url).json(&body).send();
    for bad in [
        json!({ "auto_cleanup": true, "max_age_secs": 0 }),
        json!({ "cleanup_interval_secs": 10 }),
    ] {
        assert_eq!(put(bad).await.unwrap().status(), 400);
    }
    let on: Value = put(json!({ "auto_cleanup": true }))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(on["auto_cleanup"], true);
    assert_eq!(on["cleanup_interval_secs"], 3600);
    assert!(on["schedule_anchor_at"].is_string());
    // No RGW behind the fake driver: nothing is enforced and none can be set.
    let limit: Value = http
        .get(format!("{url}/hard-limit"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(limit["enforced"], false);
    let set = http
        .put(format!("{url}/hard-limit"))
        .json(&json!({ "max_bytes": 1048576 }))
        .send()
        .await
        .unwrap();
    assert_eq!(set.status(), 409);
    // Without a cluster there are no bucket credentials: an error, not an empty success.
    assert!(cleanup().await.unwrap().status().is_server_error());

    let rate: Value = http
        .get(format!("{url}/hit-rate"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(rate["available"], false);

    assert_eq!(http.delete(&url).send().await.unwrap().status(), 200);
    assert_eq!(http.get(&url).send().await.unwrap().status(), 404);
}
