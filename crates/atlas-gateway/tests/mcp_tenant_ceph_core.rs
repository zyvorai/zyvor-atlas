// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! MCP core Ceph tools under tenant-bound tokens: the cluster-wide tools are platform-only and
//! `list_pools` is confined to the clusters holding the token's volumes.
#![cfg(feature = "mcp")]

use std::net::SocketAddr;

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};

mod common;

async fn spawn(auth_required: bool, secret: &str) -> (SocketAddr, sqlx::AnyPool) {
    spawn_with(auth_required, secret, None).await
}

/// `public_url` sets `AppState::public_url` (what `ATLAS_PUBLIC_URL` does at startup).
async fn spawn_with(
    auth_required: bool,
    secret: &str,
    public_url: Option<&str>,
) -> (SocketAddr, sqlx::AnyPool) {
    let database_url = common::fresh_database_url("mcp-tenant-ceph-core").await;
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

async fn ok_to_stop(
    c: &rmcp::service::RunningService<rmcp::RoleClient, ()>,
) -> Result<rmcp::model::CallToolResult, rmcp::ServiceError> {
    use rmcp::model::CallToolRequestParams;
    let args = serde_json::json!({ "ids": [0] });
    c.call_tool(
        CallToolRequestParams::new("osd_ok_to_stop")
            .with_arguments(args.as_object().unwrap().clone()),
    )
    .await
}

fn refused<E>(r: Result<rmcp::model::CallToolResult, E>) -> bool {
    match r {
        Err(_) => true,
        Ok(r) => r.is_error == Some(true),
    }
}

/// The cluster-wide Ceph tools answer a platform operator and are refused to a tenant-bound
/// operator (and `list_pools` is confined, not refused); a resource-scoped token cannot enumerate
/// pools.
#[tokio::test]
async fn mcp_core_ceph_tools_are_platform_only() {
    use rmcp::model::CallToolRequestParams;

    let secret = "mcp-test-secret-at-least-32-bytes!!";
    let (addr, pool) = spawn(true, secret).await;

    let cluster = atlas_inventory::list_clusters(&pool).await.unwrap()[0].clone();
    let v = atlas_api_types::StorageVolume {
        id: "vol_cc_acme".into(),
        cluster_id: Some(cluster.id.clone()),
        pool_id: None,
        name: "vol_cc_acme".into(),
        kind: atlas_api_types::VolumeKind::Block,
        backend_native_id: Some("rbd:pool/vol_cc_acme".into()),
        size_bytes: 1073741824,
        used_bytes: None,
        state: "bound".into(),
        health: atlas_api_types::Health::Ok,
        kubernetes_namespace: None,
        pvc_name: None,
        storage_class_name: None,
    };
    atlas_inventory::upsert_volume(&pool, &cluster.backend_id, "acme", &v, None)
        .await
        .unwrap();

    let platform = connect_as(addr, secret, "operator", "global").await;
    let tenant = connect_as(addr, secret, "operator", "acme").await;
    for n in [
        "ceph_status",
        "ceph_df",
        "ceph_osd_tree",
        "ceph_health_rollup",
        "list_osds",
    ] {
        let r = platform
            .call_tool(CallToolRequestParams::new(n))
            .await
            .unwrap();
        assert_eq!(r.is_error, Some(false), "{n} as platform: {}", text_of(&r));
        assert!(
            refused(tenant.call_tool(CallToolRequestParams::new(n)).await),
            "{n} must be refused to a tenant-bound token"
        );
    }
    assert!(
        refused(ok_to_stop(&tenant).await),
        "osd_ok_to_stop must be refused to a tenant-bound token"
    );
    let r = ok_to_stop(&platform).await;
    assert!(
        !matches!(&r, Ok(r) if text_of(r).contains("may not")),
        "osd_ok_to_stop must reach the driver for the platform: {r:?}"
    );

    // list_pools: confined, never refused.
    let pools = |role: &'static str, tenant: &'static str| async move {
        let c = connect_as(addr, secret, role, tenant).await;
        let r = c
            .call_tool(CallToolRequestParams::new("list_pools"))
            .await
            .unwrap();
        assert_eq!(r.is_error, Some(false), "{}", text_of(&r));
        serde_json::from_str::<serde_json::Value>(&text_of(&r)).unwrap()
    };
    let all = pools("operator", "global").await;
    assert!(!all.as_array().unwrap().is_empty(), "{all}");
    let acme = pools("viewer", "acme").await;
    assert!(
        acme.as_array()
            .unwrap()
            .iter()
            .all(|p| p["cluster_id"] == cluster.id.as_str()),
        "{acme}"
    );
    assert!(!acme.as_array().unwrap().is_empty(), "{acme}");
    let globex = pools("operator", "globex").await;
    assert!(globex.as_array().unwrap().is_empty(), "{globex}");
}
