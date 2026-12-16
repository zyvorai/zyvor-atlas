// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Tenant exposure of Ceph infrastructure reads: `/ceph/devices`, `/ceph/nvme`, `/ceph/nvmeof`
//! (including its `namespace` override), `/ceph/osd-objectstore`, `/ceph/sizing` and the Rook
//! listings `/ceph/pools`, `/ceph/filesystems`, `/ceph/object-stores`, `/ceph/nodes/{node}/devices`.
//! They are pure infrastructure data: operator role and a platform (non tenant-confined) token.

use std::net::SocketAddr;

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};

mod common;

/// Spawn a gateway with auth enabled; returns its base URL and a handle to the inventory pool for
/// seeding fixtures directly.
async fn spawn_auth(secret: &str) -> (SocketAddr, sqlx::AnyPool) {
    let database_url = common::fresh_database_url("tenant-ceph-infra").await;
    let config = Config {
        bind_addr: "127.0.0.1:0".into(),
        grpc_addr: "127.0.0.1:0".into(),
        database_url,
        ceph_driver_mode: CephDriverMode::Fake,
        kubeconfig_path: None,
        jwt_secret: secret.into(),
        jwt_secret_previous: None,
        auth_required: true,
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
            initial_discovery: false,
            enable_monitor: false,
        },
    )
    .await
    .unwrap();
    let pool = state.pool.clone();
    let app = routes::router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, pool)
}

const PATHS: &[&str] = &[
    "/ceph/devices",
    "/ceph/nvme",
    "/ceph/nvmeof",
    "/ceph/nvmeof?namespace=kube-system",
    "/ceph/osd-objectstore",
    "/ceph/sizing",
    "/ceph/pools",
    "/ceph/filesystems",
    "/ceph/object-stores",
    "/ceph/nodes/node-1/devices",
    "/ceph/nodes/node-1/devices?namespace=other",
];

#[tokio::test]
async fn ceph_infra_reads_refuse_tenant_and_viewer_tokens() {
    let secret = "tenant-ceph-infra-secret-key-32-bytes!";
    let (addr, _pool) = spawn_auth(secret).await;
    let base = format!("http://{addr}/api/atlas/v1");
    let c = reqwest::Client::new();
    let token = |user: &str, role: &str, tenant: &str| {
        atlas_gateway::auth::mint_token(secret, user, role, tenant, 3600)
            .unwrap()
            .0
    };
    let status = |path: &'static str, t: String| {
        let c = c.clone();
        let url = format!("{base}{path}");
        async move {
            c.get(url)
                .bearer_auth(t)
                .send()
                .await
                .unwrap()
                .status()
                .as_u16()
        }
    };

    for path in PATHS {
        // Tenant-confined callers of every role, and platform viewers, are refused.
        for (user, role, tenant) in [
            ("tv", "viewer", "tenant-a"),
            ("to", "operator", "tenant-a"),
            ("gv", "viewer", "global"),
        ] {
            assert_eq!(
                status(path, token(user, role, tenant)).await,
                403,
                "{role}/{tenant} must be refused {path}"
            );
        }
        // Platform operators and admins pass the guard; the backend may still be absent
        // (no Kubernetes in the test gateway), so only assert it is not an auth refusal.
        for role in ["operator", "admin"] {
            let s = status(path, token("p", role, "global")).await;
            assert!(
                s != 401 && s != 403,
                "platform {role} must not be refused {path}, got {s}"
            );
        }
        // No token at all.
        let s = c
            .get(format!("{base}{path}"))
            .send()
            .await
            .unwrap()
            .status();
        assert_eq!(s.as_u16(), 401, "{path} needs a token");
    }
}
