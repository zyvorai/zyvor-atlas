// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! A volume group snapshot schedule against a stand-in API server: what a tick creates and what
//! retention deletes. No snapshot controller or CSI driver is involved.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use atlas_driver_k8s::K8sDriver;
use atlas_inventory::group_schedules::{self, NewSchedule};
use atlas_jobs::{run_schedules_once, JobEngine};
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use serde_json::{json, Value};

const IN_SHOP: &str = "/apis/groupsnapshot.storage.k8s.io/v1/namespaces/shop/volumegroupsnapshots";

type Groups = Arc<Mutex<BTreeMap<String, Value>>>;

async fn api(State(groups): State<Groups>, request: Request) -> Response {
    let method = request.method().clone();
    let path = request.uri().path().to_string();
    let body = axum::body::to_bytes(request.into_body(), 1 << 20)
        .await
        .unwrap();
    let list = |kind: &str, items: Vec<Value>| {
        Json(json!({ "apiVersion": "v1", "kind": kind, "metadata": {}, "items": items }))
            .into_response()
    };
    let missing = || {
        let status = json!({ "kind": "Status", "apiVersion": "v1", "status": "Failure",
            "code": 404, "reason": "NotFound", "message": "NotFound" });
        (StatusCode::NOT_FOUND, Json(status)).into_response()
    };
    let mut groups = groups.lock().unwrap();
    if path == "/api/v1/namespaces/shop/persistentvolumeclaims" {
        let pvc = json!({ "apiVersion": "v1", "kind": "PersistentVolumeClaim",
            "metadata": { "name": "data", "namespace": "shop" }, "status": { "phase": "Bound" } });
        return list("PersistentVolumeClaimList", vec![pvc]);
    }
    if path == IN_SHOP && method == Method::GET {
        return list(
            "VolumeGroupSnapshotList",
            groups.values().cloned().collect(),
        );
    }
    if path == IN_SHOP {
        let mut object: Value = serde_json::from_slice(&body).unwrap();
        object["metadata"]["creationTimestamp"] = json!("2026-02-01T00:00:00Z");
        let name = object["metadata"]["name"].as_str().unwrap().to_string();
        groups.insert(name, object.clone());
        return (StatusCode::CREATED, Json(object)).into_response();
    }
    if let Some(name) = path.strip_prefix(&format!("{IN_SHOP}/")) {
        let found = if method == Method::DELETE {
            groups.remove(name)
        } else {
            groups.get(name).cloned()
        };
        return found.map_or_else(missing, |o| Json(o).into_response());
    }
    missing()
}

fn existing(name: &str, day: u8, labels: Value) -> Value {
    json!({ "apiVersion": "groupsnapshot.storage.k8s.io/v1", "kind": "VolumeGroupSnapshot",
        "metadata": { "name": name, "namespace": "shop", "labels": labels,
            "creationTimestamp": format!("2026-01-0{day}T00:00:00Z") },
        "spec": {}, "status": { "readyToUse": true } })
}

async fn until(what: &str, done: impl Fn() -> bool) {
    for _ in 0..500 {
        if done() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test]
async fn a_due_schedule_snapshots_and_retention_keeps_others() {
    let groups = Groups::default();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().fallback(api).with_state(groups.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let path = std::env::temp_dir().join(format!("atlas-vgs-sched-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let pool = atlas_inventory::connect(&url).await.unwrap();
    atlas_inventory::migrate(&pool, &url).await.unwrap();

    let labels = BTreeMap::from([("group".to_string(), "db".to_string())]);
    group_schedules::insert(
        &pool,
        &NewSchedule {
            id: "sched_a",
            tenant_id: "global",
            namespace: "shop",
            name: "nightly",
            class: "zyvor-rbd-groupsnapclass",
            match_labels: &labels,
            interval_secs: 3600,
            keep: 1,
        },
    )
    .await
    .unwrap();

    let atlas = json!({ "zyvor.dev/managed-by-atlas": "true" });
    let mine = json!({ "zyvor.dev/managed-by-atlas": "true", "zyvor.dev/schedule": "sched_a" });
    {
        let mut g = groups.lock().unwrap();
        g.insert("old".into(), existing("old", 1, mine.clone()));
        g.insert("new".into(), existing("new", 2, mine));
        g.insert("manual".into(), existing("manual", 1, atlas));
        g.insert("theirs".into(), existing("theirs", 1, json!({})));
    }
    let k8s = Arc::new(K8sDriver::for_url(&format!("http://{addr}")).unwrap());
    let jobs = JobEngine::start(pool.clone(), Some(k8s));

    // Not due yet: retention only.
    run_schedules_once(&pool, &jobs).await;
    until("retention", || !groups.lock().unwrap().contains_key("old")).await;
    {
        let g = groups.lock().unwrap();
        assert_eq!(
            g.keys().collect::<Vec<_>>(),
            ["manual", "new", "theirs"],
            "only the schedule's older snapshot goes"
        );
    }

    sqlx::query("UPDATE group_snapshot_schedules SET next_run_at = '2000-01-01T00:00:00.000Z'")
        .execute(&pool)
        .await
        .unwrap();
    run_schedules_once(&pool, &jobs).await;
    until("the scheduled snapshot", || {
        groups.lock().unwrap().len() == 4
    })
    .await;
    {
        let g = groups.lock().unwrap();
        let (name, made) = g.iter().find(|(n, _)| n.starts_with("nightly-")).unwrap();
        assert_eq!(made["metadata"]["labels"]["zyvor.dev/schedule"], "sched_a");
        assert_eq!(
            made["spec"]["source"]["selector"]["matchLabels"],
            json!({ "group": "db" }),
            "{name}"
        );
        assert!(g.contains_key("new"), "kept until the next one is ready");
    }
    let after = group_schedules::get(&pool, "sched_a")
        .await
        .unwrap()
        .unwrap();
    assert!(after.last_run_at.is_some());
    let _ = std::fs::remove_file(path);
}
