// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! `atlasctl volumes|snapshots|jobs --limit/--offset/--state`: the built binary against a stand-in
//! gateway that echoes the query it received and answers `X-Total-Count: 7`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::process::Command;
use std::sync::OnceLock;

use axum::{extract::Query, response::IntoResponse, routing::get, Json, Router};
use serde_json::{json, Value};

async fn echo(Query(q): Query<HashMap<String, String>>) -> impl IntoResponse {
    ([("x-total-count", "7")], Json(json!([{ "q": q }])))
}

fn gateway() -> &'static str {
    static BASE: OnceLock<String> = OnceLock::new();
    BASE.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<SocketAddr>();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let app = Router::new()
                        .route("/api/atlas/v1/volumes", get(echo))
                        .route("/api/atlas/v1/snapshots", get(echo))
                        .route("/api/atlas/v1/jobs", get(echo));
                    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    tx.send(l.local_addr().unwrap()).unwrap();
                    axum::serve(l, app).await.unwrap();
                });
        });
        format!("http://{}", rx.recv().unwrap())
    })
}

fn ctl(args: &[&str]) -> (i32, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_atlasctl"))
        .args(["--base-url", gateway()])
        .args(args)
        .output()
        .unwrap();
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

#[test]
fn paging_flags_become_query_params_and_the_footer_shows_the_total() {
    let (code, out, err) = ctl(&["volumes", "--limit", "5", "--offset", "10"]);
    assert_eq!(code, 0, "{out}{err}");
    let j: Value = serde_json::from_str(&out).expect("stdout stays plain JSON");
    assert_eq!(j[0]["q"], json!({ "limit": "5", "offset": "10" }));
    assert!(err.contains("showing 1 of 7"), "{err}");

    let (_, out, err) = ctl(&["snapshots", "--limit", "2"]);
    let j: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(j[0]["q"], json!({ "limit": "2" }));
    assert!(err.contains("showing 1 of 7"), "{err}");

    let (_, out, _) = ctl(&[
        "jobs", "--state", "failed", "--limit", "50", "--offset", "100",
    ]);
    let j: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        j[0]["q"],
        json!({ "state": "failed", "limit": "50", "offset": "100" })
    );
}

#[test]
fn no_flags_send_no_params() {
    let (_, out, _) = ctl(&["volumes"]);
    let j: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(j[0]["q"], json!({}));
}

#[test]
fn out_of_range_limit_is_refused_before_any_request() {
    for l in ["0", "1001"] {
        let (code, _, err) = ctl(&["jobs", "--limit", l]);
        assert_ne!(code, 0);
        assert!(err.contains("limit"), "{err}");
    }
}
