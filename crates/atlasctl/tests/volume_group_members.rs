// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! `volume-group-add-member` and `volume-group-remove-member` call the member routes.

use std::net::SocketAddr;
use std::process::Command;
use std::sync::{Arc, Mutex};

use axum::{
    body::Bytes,
    extract::Path,
    routing::{delete, post},
    Json, Router,
};
use serde_json::{json, Value};

#[test]
fn add_and_remove_member_hit_the_member_routes() {
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let (tx, rx) = std::sync::mpsc::channel::<SocketAddr>();
    let (add, remove) = (seen.clone(), seen.clone());
    std::thread::spawn(move || {
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async move {
                let app = Router::new()
                    .route(
                        "/api/atlas/v1/volume-groups/{id}/members",
                        post(move |Path(id): Path<String>, body: Bytes| {
                            let add = add.clone();
                            async move {
                                let v: Value = serde_json::from_slice(&body).unwrap();
                                add.lock()
                                    .unwrap()
                                    .push(format!("POST {id} {}", v["volume_id"]));
                                Json(json!({}))
                            }
                        }),
                    )
                    .route(
                        "/api/atlas/v1/volume-groups/{id}/members/{volume_id}",
                        delete(move |Path((id, vol)): Path<(String, String)>| {
                            let remove = remove.clone();
                            async move {
                                remove.lock().unwrap().push(format!("DELETE {id} {vol}"));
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
    for args in [
        ["volume-group-add-member", "vg_1", "vol_a"],
        ["volume-group-remove-member", "vg_1", "vol_a"],
    ] {
        let status = Command::new(env!("CARGO_BIN_EXE_atlasctl"))
            .args(["--base-url", &base])
            .args(args)
            .status()
            .unwrap();
        assert!(status.success(), "{args:?}");
    }
    assert_eq!(
        *seen.lock().unwrap(),
        ["POST vg_1 \"vol_a\"", "DELETE vg_1 vol_a"]
    );
}
