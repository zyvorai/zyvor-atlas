// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Destructive `atlasctl` commands send `confirm` only when given `--yes`.

use std::net::SocketAddr;
use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::{
    extract::RawQuery,
    routing::{delete, post},
    Json, Router,
};
use serde_json::{json, Value};

#[test]
fn delete_volume_confirms_only_with_yes() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let (tx, rx) = std::sync::mpsc::channel::<SocketAddr>();
    let record = seen.clone();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let app = Router::new().route(
                    "/api/atlas/v1/volumes/{id}",
                    delete(move |RawQuery(q): RawQuery| {
                        let record = record.clone();
                        async move {
                            record.lock().unwrap().push(q.unwrap_or_default());
                            Json(json!({}))
                        }
                    }),
                );
                let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                tx.send(l.local_addr().unwrap()).unwrap();
                axum::serve(l, app).await.unwrap();
            });
    });
    let base = format!("http://{}", rx.recv().unwrap());
    for extra in [&[][..], &["--yes"][..]] {
        let status = Command::new(env!("CARGO_BIN_EXE_atlasctl"))
            .args(["--base-url", &base, "delete-volume", "vol_a"])
            .args(extra)
            .status()
            .unwrap();
        assert!(status.success());
    }
    assert_eq!(*seen.lock().unwrap(), ["confirm=false", "confirm=true"]);
}

#[test]
fn failover_and_group_rollback_confirm_only_with_yes() {
    let seen: Arc<Mutex<Vec<Value>>> = Arc::default();
    let (tx, rx) = std::sync::mpsc::channel::<SocketAddr>();
    let record = seen.clone();
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let handler = post(move |Json(body): Json<Value>| {
                    let record = record.clone();
                    async move {
                        record.lock().unwrap().push(body["confirm"].clone());
                        Json(json!({}))
                    }
                });
                let app = Router::new()
                    .route("/api/atlas/v1/dr/failover", handler.clone())
                    .route(
                        "/api/atlas/v1/volume-groups/{id}/snapshots/{name}/rollback",
                        handler,
                    );
                let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                tx.send(l.local_addr().unwrap()).unwrap();
                axum::serve(l, app).await.unwrap();
            });
    });
    let base = format!("http://{}", rx.recv().unwrap());
    let commands: [&[&str]; 2] = [
        &["dr-failover", "mir_a"],
        &["volume-group-rollback", "grp_a", "snap_a"],
    ];
    for command in commands {
        for extra in [&[][..], &["--yes"][..]] {
            let status = Command::new(env!("CARGO_BIN_EXE_atlasctl"))
                .args(["--base-url", &base])
                .args(command)
                .args(extra)
                .status()
                .unwrap();
            assert!(status.success());
        }
    }
    assert_eq!(*seen.lock().unwrap(), [false, true, false, true]);
}
