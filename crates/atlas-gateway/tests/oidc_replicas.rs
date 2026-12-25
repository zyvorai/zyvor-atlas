// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! An SSO login started on one gateway can be finished on another that shares its database, once.
//! Runs on SQLite, or on Postgres with `ATLAS_TEST_DATABASE_URL`. The identity provider is a
//! stand-in that serves discovery and refuses every code, so reaching its token endpoint shows that
//! the callback found the login.

use atlas_common::config::OidcConfig;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};
use axum::{routing::get, routing::post, Json, Router};
use serde_json::json;

mod common;

async fn listen(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn identity_provider() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", listener.local_addr().unwrap());
    let metadata = json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/auth"),
        "token_endpoint": format!("{issuer}/token"),
        "jwks_uri": format!("{issuer}/keys"),
        "response_types_supported": ["code"],
        "subject_types_supported": ["public"],
        "id_token_signing_alg_values_supported": ["RS256"],
    });
    let app = Router::new()
        .route(
            "/.well-known/openid-configuration",
            get(move || async move { Json(metadata) }),
        )
        .route("/keys", get(|| async { Json(json!({ "keys": [] })) }))
        .route(
            "/token",
            post(|| async {
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "invalid_grant" })),
                )
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    issuer
}

async fn gateway(database_url: &str, issuer: &str) -> String {
    let state = build_state(
        Config {
            database_url: database_url.into(),
            oidc: Some(OidcConfig {
                issuer_url: issuer.into(),
                client_id: "atlas".into(),
                client_secret: "secret".into(),
                redirect_url: "http://127.0.0.1/api/atlas/v1/auth/oidc/callback".into(),
                admin_groups: vec![],
                operator_groups: vec![],
                tenant_claim: None,
            }),
            ..Config::default()
        },
        BuildOptions {
            enable_k8s: false,
            initial_discovery: false,
            enable_monitor: false,
        },
    )
    .await
    .unwrap();
    assert!(state.oidc.is_some(), "discovery against the stand-in");
    format!(
        "{}/api/atlas/v1/auth/oidc",
        listen(routes::router(state)).await
    )
}

#[tokio::test]
async fn a_login_started_on_one_replica_finishes_on_another_once() {
    let database = common::fresh_database_url("oidc-replicas").await;
    let issuer = identity_provider().await;
    let first = gateway(&database, &issuer).await;
    let second = gateway(&database, &issuer).await;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();

    let login = client.get(format!("{first}/login")).send().await.unwrap();
    assert!(login.status().is_redirection(), "{}", login.status());
    let location = login.headers()["location"].to_str().unwrap().to_owned();
    let state = location
        .split(['?', '&'])
        .find_map(|p| p.strip_prefix("state="))
        .expect("a state parameter")
        .to_owned();

    let callback = |base: String| {
        let request = client.get(format!("{base}/callback?code=c&state={state}"));
        async move { request.send().await.unwrap().text().await.unwrap() }
    };
    let body = callback(second.clone()).await;
    assert!(body.contains("token exchange failed"), "{body}");
    let again = callback(first.clone()).await;
    assert!(
        again.contains("unknown or expired login attempt"),
        "{again}"
    );
}
