// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! MCP tools over fleet metrics, host I/O analysis, anomaly detection, upgrade pre-flight and native
//! health honour tenant confinement: a tenant-bound token gets its own counts (`metrics_summary`) or
//! is refused, and a resource-scoped token is refused the enumerating ones.
#![cfg(feature = "mcp")]

use std::net::SocketAddr;

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};

mod common;

async fn spawn_with(
    auth_required: bool,
    secret: &str,
    public_url: Option<&str>,
) -> (SocketAddr, sqlx::AnyPool) {
    let database_url = common::fresh_database_url("mcp-tenant-metrics").await;
    let config = Config {
        bind_addr: "127.0.0.1:0".into(),
        grpc_addr: "127.0.0.1:0".into(),
        database_url,
        ceph_driver_mode: CephDriverMode::Fake,
        kubeconfig_path: None,
        jwt_secret: secret.into(),
        jwt_secret_previous: None,
        auth_required,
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
    .unwrap();
    let mut state = state;
    state.public_url = public_url.map(str::to_owned);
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

fn text_of(r: &rmcp::model::CallToolResult) -> String {
    r.content
        .first()
        .and_then(|c| c.as_text())
        .map(|t| t.text.clone())
        .unwrap_or_default()
}

#[tokio::test]
async fn mcp_metrics_and_infrastructure_tools_are_confined() {
    use rmcp::model::CallToolRequestParams;

    let secret = "mcp-test-secret-at-least-32-bytes!!";
    let (addr, pool) = spawn_with(true, secret, None).await;
    for (id, tenant) in [("vol_mm_a", "acme"), ("vol_mm_b", "other")] {
        let v = atlas_api_types::StorageVolume {
            id: id.into(),
            cluster_id: None,
            pool_id: None,
            name: id.into(),
            kind: atlas_api_types::VolumeKind::Block,
            backend_native_id: Some(format!("rbd:pool/{id}")),
            size_bytes: 1,
            used_bytes: None,
            state: "bound".into(),
            health: atlas_api_types::Health::Ok,
            kubernetes_namespace: None,
            pvc_name: None,
            storage_class_name: None,
        };
        atlas_inventory::upsert_volume(&pool, "bkd_ceph_lab", tenant, &v, None)
            .await
            .unwrap();
    }

    // A tenant-bound token gets only its own counts from metrics_summary.
    let tenant = connect_as(addr, secret, "viewer", "acme").await;
    let r = tenant
        .call_tool(CallToolRequestParams::new("metrics_summary"))
        .await
        .unwrap();
    assert_eq!(r.is_error, Some(false), "{}", text_of(&r));
    let v: serde_json::Value = serde_json::from_str(&text_of(&r)).unwrap();
    assert_eq!(v["volumes"], 1, "{v}");
    assert_eq!(v["raw_capacity_bytes"], 0, "{v}");
    tenant.cancel().await.unwrap();

    // The platform sees every volume.
    let platform = connect_as(addr, secret, "viewer", "global").await;
    let r = platform
        .call_tool(CallToolRequestParams::new("metrics_summary"))
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&text_of(&r)).unwrap();
    // Initial discovery adds the fake driver's own volumes, so only the lower bound is stable.
    assert!(v["volumes"].as_i64().unwrap() >= 2, "{v}");
    assert!(v["raw_capacity_bytes"].as_i64().unwrap() > 0, "{v}");
    platform.cancel().await.unwrap();

    // Infrastructure tools refuse a tenant-bound operator and answer a platform operator.
    let tenant_op = connect_as(addr, secret, "operator", "acme").await;
    let platform_op = connect_as(addr, secret, "operator", "global").await;
    for tool in [
        "io_risk",
        "io_ai",
        "io_gpu",
        "detect_anomalies",
        "upgrade_preflight",
    ] {
        let denied = tenant_op.call_tool(CallToolRequestParams::new(tool)).await;
        assert!(
            denied.is_err() || denied.unwrap().is_error == Some(true),
            "{tool} must refuse a tenant-bound token"
        );
        let ok = platform_op
            .call_tool(CallToolRequestParams::new(tool))
            .await
            .unwrap();
        assert_eq!(ok.is_error, Some(false), "{tool}: {}", text_of(&ok));
    }
    // metrics_forecast answers a tenant-bound token with the no-data shape, never the fleet's.
    let r = tenant_op
        .call_tool(CallToolRequestParams::new("metrics_forecast"))
        .await
        .unwrap();
    let v: serde_json::Value = serde_json::from_str(&text_of(&r)).unwrap();
    assert_eq!(v["raw_capacity_bytes"], 0, "{v}");
    assert_eq!(v["samples"], 0, "{v}");
    tenant_op.cancel().await.unwrap();
    platform_op.cancel().await.unwrap();
}
