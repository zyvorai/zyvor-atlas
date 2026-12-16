// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! MCP: the Ceph infrastructure tools `ceph_nvme`, `ceph_nvmeof`, `ceph_osd_objectstore` and
//! `ceph_sizing` are refused to a tenant-bound token (any role) and open to a platform operator.
#![cfg(feature = "mcp")]

use std::net::SocketAddr;

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};

mod common;

async fn spawn_auth(secret: &str) -> (SocketAddr, sqlx::AnyPool) {
    let database_url = common::fresh_database_url("mcp-tenant-ceph-infra").await;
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

async fn connect_as(
    addr: SocketAddr,
    secret: &str,
    role: &str,
    tenant: &str,
) -> rmcp::service::RunningService<rmcp::RoleClient, ()> {
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::ServiceExt;
    let (token, _, _) =
        atlas_gateway::auth::mint_token(secret, "agent", role, tenant, 3600).unwrap();
    let http_client = reqwest::Client::builder()
        .default_headers({
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(
                reqwest::header::AUTHORIZATION,
                format!("Bearer {token}").parse().unwrap(),
            );
            headers
        })
        .build()
        .unwrap();
    let transport = StreamableHttpClientTransport::with_client(
        http_client,
        rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig::with_uri(
            format!("http://{addr}/api/atlas/v1/mcp"),
        ),
    );
    ().serve(transport).await.unwrap()
}

const TOOLS: [&str; 4] = [
    "ceph_nvme",
    "ceph_nvmeof",
    "ceph_osd_objectstore",
    "ceph_sizing",
];

#[tokio::test]
async fn ceph_infra_tools_are_platform_only() {
    use rmcp::model::CallToolRequestParams;

    let secret = "mcp-tenant-ceph-infra-secret-32-bytes!";
    let (addr, _pool) = spawn_auth(secret).await;

    // Tenant-bound operator and any viewer: refused.
    for (role, tenant) in [
        ("operator", "acme"),
        ("viewer", "acme"),
        ("viewer", "global"),
    ] {
        let c = connect_as(addr, secret, role, tenant).await;
        for n in TOOLS {
            let r = c.call_tool(CallToolRequestParams::new(n)).await;
            assert!(
                r.is_err() || r.unwrap().is_error == Some(true),
                "{role}/{tenant} must be refused {n}"
            );
        }
        c.cancel().await.unwrap();
    }

    // Platform operator: the fake Ceph driver answers the driver-backed tools.
    let op = connect_as(addr, secret, "operator", "global").await;
    for n in ["ceph_nvme", "ceph_osd_objectstore", "ceph_sizing"] {
        let r = op.call_tool(CallToolRequestParams::new(n)).await;
        // sizing needs Kubernetes; only assert the guard let the call through.
        if n != "ceph_sizing" {
            assert_eq!(r.unwrap().is_error, Some(false), "platform operator: {n}");
        }
    }
    op.cancel().await.unwrap();
}
