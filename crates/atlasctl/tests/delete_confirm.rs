// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! `atlasctl delete-volume` confirms a protected deletion only when asked to.

use std::net::SocketAddr;
use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::{extract::RawQuery, routing::delete, Json, Router};
use serde_json::json;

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
