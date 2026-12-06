// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! `atlasctl` writes that the gateway only queues: the built binary follows the job and its exit
//! code says whether the write failed. Also `atlasctl --version`.

use std::net::SocketAddr;
use std::process::Command;
use std::sync::OnceLock;

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};
use axum::{
    extract::Path,
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};

fn serve<F, Fut>(slot: &'static OnceLock<String>, app: F) -> &'static str
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Router>,
{
    slot.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<SocketAddr>();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async move {
                    let app = app().await;
                    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    tx.send(l.local_addr().unwrap()).unwrap();
                    axum::serve(l, app).await.unwrap();
                });
        });
        format!("http://{}", rx.recv().unwrap())
    })
}

/// The real gateway as the README quickstart runs it without a cluster: fake Ceph driver, no
/// Kubernetes.
fn fake_gateway() -> &'static str {
    static BASE: OnceLock<String> = OnceLock::new();
    serve(&BASE, || async {
        let db = std::env::temp_dir().join(format!("atlasctl-wait-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        let config = Config {
            bind_addr: "127.0.0.1:0".into(),
            grpc_addr: "127.0.0.1:0".into(),
            database_url: format!("sqlite://{}?mode=rwc", db.display()),
            ceph_driver_mode: CephDriverMode::Fake,
            kubeconfig_path: None,
            jwt_secret: "native-test-secret-at-least-32-bytes!!".into(),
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
        .expect("build_state");
        routes::router(state)
    })
}

/// A stand-in whose `POST /buckets` queues the job named like the bucket, which then stays in the
/// state that name gives.
fn stand_in() -> &'static str {
    static BASE: OnceLock<String> = OnceLock::new();
    serve(&BASE, || async {
        Router::new()
            .route(
                "/api/atlas/v1/buckets",
                post(|Json(body): Json<Value>| async move {
                    (
                        StatusCode::ACCEPTED,
                        Json(json!({ "job_id": body["name"], "state": "queued" })),
                    )
                }),
            )
            .route(
                "/api/atlas/v1/jobs/{id}",
                get(|Path(id): Path<String>| async move {
                    if id == "forbidden" {
                        return (StatusCode::FORBIDDEN, Json(json!({})));
                    }
                    (
                        StatusCode::OK,
                        Json(json!({ "id": id, "state": id, "error": "boom" })),
                    )
                }),
            )
    })
}

fn ctl(base: &str, args: &[&str]) -> (i32, String, String) {
    let o = Command::new(env!("CARGO_BIN_EXE_atlasctl"))
        .env_remove("ATLAS_TOKEN")
        .env_remove("ATLAS_WAIT_SECS")
        .args(["--base-url", base])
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
fn writes_that_need_kubernetes_fail_when_none_is_attached() {
    let base = fake_gateway();
    for args in [
        &["create-volume", "wait-vol"][..],
        &["create-bucket", "wait-bucket"][..],
    ] {
        let (code, out, err) = ctl(base, args);
        assert_eq!(code, 1, "{args:?}: {out}{err}");
        assert!(err.contains("cannot run the write path"), "{args:?}: {err}");
        let reply: Value = serde_json::from_str(&out).expect("stdout stays the gateway's reply");
        assert!(reply["job_id"].is_string(), "{out}");
    }
}

#[test]
fn the_exit_code_follows_the_job() {
    let base = stand_in();

    let (code, _, err) = ctl(base, &["create-bucket", "succeeded"]);
    assert_eq!(code, 0, "{err}");
    assert!(err.contains("job succeeded succeeded"), "{err}");

    for state in ["failed", "cancelled"] {
        let (code, _, err) = ctl(base, &["create-bucket", state]);
        assert_eq!(code, 1, "{err}");
        assert!(err.contains(&format!("job {state} {state}: boom")), "{err}");
    }

    // Unfinished or unreadable is not a failure, but must not pass for success.
    for (job, why) in [("running", "still running"), ("forbidden", "HTTP 403")] {
        let (code, _, err) = ctl(base, &["--wait-secs", "1", "create-bucket", job]);
        assert_eq!(code, 0, "{err}");
        assert!(err.contains("NOT been confirmed finished"), "{err}");
        assert!(err.contains(why), "{err}");
    }

    // 0 turns following off; the flag is accepted after the subcommand too.
    let (code, out, err) = ctl(base, &["create-bucket", "failed", "--wait-secs", "0"]);
    assert_eq!(code, 0, "{out}{err}");
    assert!(err.is_empty(), "{err}");
}

#[test]
fn version_flag_prints_the_cli_version() {
    let (code, out, err) = ctl("http://127.0.0.1:9", &["--version"]);
    assert_eq!(code, 0, "{err}");
    assert_eq!(
        out.trim(),
        format!("atlasctl {}", env!("CARGO_PKG_VERSION"))
    );
}

/// The install instructions that a customer following them tripped over.
#[test]
fn install_docs_cover_sudo_tokens_and_arm_hosts() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let read = |p: &str| std::fs::read_to_string(root.join(p)).unwrap();
    for doc in [
        "docs/GETTING_STARTED.md",
        "website/docs/getting-started/build-and-run.md",
    ] {
        // `sudo` resets the environment, so `-e ATLAS_TOKEN` alone then passes nothing on.
        assert!(
            read(doc).contains("sudo --preserve-env=ATLAS_TOKEN docker exec -e ATLAS_TOKEN"),
            "{doc}"
        );
    }
    let readme = read("README.md");
    assert!(readme.contains("exec format error"), "ARM Linux hosts");
    assert!(
        readme.contains("no Kubernetes cluster is attached"),
        "which writes the clusterless quickstart cannot do"
    );
}
