// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Console sign-in: a session ends when its account changes, and failed attempts are throttled
//! and audited. Auth on. Runs on SQLite, or on Postgres with `ATLAS_TEST_DATABASE_URL`.

use std::net::SocketAddr;

use atlas_common::Config;
use atlas_gateway::proto::atlas_storage_client::AtlasStorageClient;
use atlas_gateway::proto::HealthRequest;
use atlas_gateway::startup::{build_state, BuildOptions};
use atlas_gateway::{routes, AppState};
use serde_json::{json, Value};

mod common;

const SECRET: &str = "session-test-secret-at-least-32-bytes!!";

/// A password made up at run time, so none is written into the source.
fn new_password() -> String {
    format!("{:032x}", rand::random::<u128>())
}

fn config(database_url: &str, admin_password: &str) -> Config {
    Config {
        database_url: database_url.into(),
        auth_required: true,
        jwt_secret: SECRET.into(),
        admin_password: admin_password.into(),
        ..Config::default()
    }
}

struct Gateway {
    base: String,
    state: AppState,
    http: reqwest::Client,
}

async fn spawn(database_url: &str, admin_password: &str) -> Gateway {
    spawn_limited(database_url, admin_password, 0).await
}

/// [`spawn`] with an API request limit of `rpm` a minute (0 = off).
async fn spawn_limited(database_url: &str, admin_password: &str, rpm: u32) -> Gateway {
    serve(config(database_url, admin_password), rpm).await
}

async fn serve(config: Config, rpm: u32) -> Gateway {
    let mut state = build_state(
        config,
        BuildOptions {
            enable_k8s: false,
            initial_discovery: false,
            enable_monitor: false,
        },
    )
    .await
    .unwrap();
    // Set here rather than through the environment, which the other tests in this file share.
    state.rate = atlas_gateway::state::RateLimiter::new(rpm);
    let app = routes::router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    Gateway {
        base: format!("http://{addr}/api/atlas/v1"),
        state,
        http: reqwest::Client::new(),
    }
}

impl Gateway {
    async fn login(&self, username: &str, password: &str) -> (u16, Value) {
        let r = self
            .http
            .post(format!("{}/auth/login", self.base))
            .json(&json!({ "username": username, "password": password }))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.json().await.unwrap())
    }

    async fn session(&self, username: &str, password: &str) -> String {
        let (status, body) = self.login(username, password).await;
        assert_eq!(status, 200, "{body}");
        body["token"].as_str().unwrap().to_string()
    }

    async fn get(&self, token: &str) -> u16 {
        self.http
            .get(format!("{}/alerts", self.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn admin(&self, method: reqwest::Method, path: &str, body: Value) -> u16 {
        let (admin, _, _) =
            atlas_gateway::auth::mint_token(SECRET, "root", "admin", "global", 600).unwrap();
        self.http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(admin)
            .json(&body)
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn create_user(&self, name: &str, password: &str, role: &str) {
        let body = json!({ "username": name, "password": password, "role": role });
        assert_eq!(
            self.admin(reqwest::Method::POST, "/auth/users", body).await,
            201
        );
    }

    async fn update_user(&self, name: &str, body: Value) {
        let path = format!("/auth/users/{name}");
        assert_eq!(self.admin(reqwest::Method::PUT, &path, body).await, 200);
    }
}

async fn grpc_health(state: AppState, token: &str) -> Result<(), tonic::Code> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(atlas_gateway::grpc::service(state))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
    let mut client = AtlasStorageClient::connect(format!("http://{addr}"))
        .await
        .unwrap();
    let mut req = tonic::Request::new(HealthRequest::default());
    req.metadata_mut()
        .insert("authorization", format!("Bearer {token}").parse().unwrap());
    client.health(req).await.map(|_| ()).map_err(|s| s.code())
}

#[tokio::test]
async fn a_session_ends_when_its_account_changes() {
    let db = common::fresh_database_url("sessions").await;
    let gw = spawn(&db, &new_password()).await;
    let (first, second) = (new_password(), new_password());
    gw.create_user("dana", &first, "operator").await;
    // A service token that merely shares the user's name is not a console session.
    let (service, _, _) =
        atlas_gateway::auth::mint_token(SECRET, "dana", "viewer", "global", 600).unwrap();

    // Demotion.
    let t = gw.session("dana", &first).await;
    assert_eq!(gw.get(&t).await, 200);
    // An update that changes nothing leaves the session alone.
    gw.update_user("dana", json!({ "role": "operator", "disabled": false }))
        .await;
    assert_eq!(gw.get(&t).await, 200);
    assert_eq!(grpc_health(gw.state.clone(), &t).await, Ok(()));
    gw.update_user("dana", json!({ "role": "viewer" })).await;
    assert_eq!(gw.get(&t).await, 401, "demoted");
    assert_eq!(
        grpc_health(gw.state.clone(), &t).await,
        Err(tonic::Code::Unauthenticated)
    );

    // Password change.
    let t = gw.session("DANA", &first).await;
    assert_eq!(gw.get(&t).await, 200);
    gw.update_user("dana", json!({ "password": &second })).await;
    assert_eq!(gw.get(&t).await, 401, "password changed");

    // Disable, and enabling again does not bring the old session back.
    let t = gw.session("dana", &second).await;
    gw.update_user("dana", json!({ "disabled": true })).await;
    assert_eq!(gw.get(&t).await, 401, "disabled");
    gw.update_user("dana", json!({ "disabled": false })).await;
    assert_eq!(gw.get(&t).await, 401, "re-enabled");

    // Delete, and a new user of the same name does not inherit the session.
    let t = gw.session("dana", &second).await;
    assert_eq!(
        gw.admin(reqwest::Method::DELETE, "/auth/users/dana", json!({}))
            .await,
        200
    );
    assert_eq!(gw.get(&t).await, 401, "deleted");
    gw.create_user("dana", &second, "viewer").await;
    assert_eq!(gw.get(&t).await, 401, "recreated");

    assert_eq!(gw.get(&service).await, 200);
}

/// Mint a service token as the holder of `token`.
async fn issue(gw: &Gateway, token: &str, role: &str) -> (u16, Value) {
    let r = gw
        .http
        .post(format!("{}/auth/tokens", gw.base))
        .bearer_auth(token)
        .json(&json!({ "subject": "veyron", "role": role, "ttl_secs": 600 }))
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.json().await.unwrap())
}

async fn issued(gw: &Gateway, token: &str, role: &str) -> String {
    let (status, body) = issue(gw, token, role).await;
    assert_eq!(status, 201, "{body}");
    body["token"].as_str().unwrap().to_string()
}

#[tokio::test]
async fn tokens_a_console_admin_minted_end_with_the_admin_grant() {
    let db = common::fresh_database_url("sessions-issuer").await;
    let admin_pw = new_password();
    let gw = spawn(&db, &admin_pw).await;
    let (first, second) = (new_password(), new_password());
    // Another admin stays, so that dana is never the last one.
    gw.create_user("other", &new_password(), "admin").await;
    gw.create_user("dana", &first, "admin").await;

    let session = gw.session("Dana", &first).await;
    let service = issued(&gw, &session, "operator").await;
    // A token minted with a minted token stays tied to dana.
    let admin_service = issued(&gw, &session, "admin").await;
    let child = issued(&gw, &admin_service, "viewer").await;
    // The bootstrap admin cannot be demoted: its tokens are not tied to anyone.
    let boot = gw.session("admin", &admin_pw).await;
    let (_, body) = issue(&gw, &boot, "viewer").await;
    assert!(body["bound_to"].is_null(), "{body}");
    let unbound = body["token"].as_str().unwrap().to_string();
    let all = [&service, &admin_service, &child];

    // A password change ends the session but leaves the integrations running.
    gw.update_user("dana", json!({ "password": &second })).await;
    assert_eq!(gw.get(&session).await, 401);
    for t in all {
        assert_eq!(gw.get(t).await, 200);
        assert_eq!(grpc_health(gw.state.clone(), t).await, Ok(()));
    }

    // Demotion ends them, and promoting again does not bring them back.
    gw.update_user("dana", json!({ "role": "operator" })).await;
    for t in all {
        assert_eq!(gw.get(t).await, 401, "demoted");
        assert_eq!(
            grpc_health(gw.state.clone(), t).await,
            Err(tonic::Code::Unauthenticated)
        );
    }
    gw.update_user("dana", json!({ "role": "admin" })).await;
    for t in all {
        assert_eq!(gw.get(t).await, 401, "promoted again");
    }

    // Disabling.
    let t = issued(&gw, &gw.session("dana", &second).await, "viewer").await;
    assert_eq!(gw.get(&t).await, 200);
    gw.update_user("dana", json!({ "disabled": true })).await;
    assert_eq!(gw.get(&t).await, 401, "disabled");
    gw.update_user("dana", json!({ "disabled": false })).await;
    assert_eq!(gw.get(&t).await, 401, "enabled again");

    // Deletion, including a new admin of the same name.
    let t = issued(&gw, &gw.session("dana", &second).await, "viewer").await;
    assert_eq!(gw.get(&t).await, 200);
    assert_eq!(
        gw.admin(reqwest::Method::DELETE, "/auth/users/dana", json!({}))
            .await,
        200
    );
    assert_eq!(gw.get(&t).await, 401, "deleted");
    gw.create_user("dana", &second, "admin").await;
    assert_eq!(gw.get(&t).await, 401, "recreated");

    assert_eq!(gw.get(&unbound).await, 200);
}

#[tokio::test]
async fn a_service_token_does_not_spend_the_budget_of_a_user_of_the_same_name() {
    let db = common::fresh_database_url("sessions-budget").await;
    let admin_pw = new_password();
    let gw = spawn_limited(&db, &admin_pw, 5).await;
    let session = gw.session("admin", &admin_pw).await;
    let (service, _, _) =
        atlas_gateway::auth::mint_token(SECRET, "admin", "viewer", "global", 600).unwrap();
    common::within_one_minute(std::time::Duration::from_secs(10)).await;
    for _ in 0..5 {
        assert_eq!(gw.get(&service).await, 200);
    }
    assert_eq!(gw.get(&service).await, 429);
    assert_eq!(gw.get(&session).await, 200);
}

#[tokio::test]
async fn upgrading_a_legacy_hash_signs_the_user_in() {
    use sha2::{Digest, Sha256};
    let db = common::fresh_database_url("sessions-legacy").await;
    let gw = spawn(&db, &new_password()).await;
    let old = new_password();
    let digest: String = Sha256::digest(format!("salt:{old}").as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    atlas_inventory::users::create(
        &gw.state.pool,
        "lee",
        &format!("sha256$salt${digest}"),
        "viewer",
        "global",
        "test",
    )
    .await
    .unwrap();
    let one = gw.session("lee", &old).await;
    let two = gw.session("lee", &old).await;
    assert_eq!(gw.get(&one).await, 200);
    assert_eq!(gw.get(&two).await, 200);
}

#[tokio::test]
async fn bootstrap_sessions_end_with_the_admin_password() {
    let db = common::fresh_database_url("sessions-boot").await;
    let admin_pw = new_password();
    let before = spawn(&db, &admin_pw).await;
    let t = before.session("admin", &admin_pw).await;
    assert_eq!(before.get(&t).await, 200);
    // A restart with the same password keeps it; one with a new password does not.
    assert_eq!(spawn(&db, &admin_pw).await.get(&t).await, 200);
    let after = spawn(&db, &new_password()).await;
    assert_eq!(after.get(&t).await, 401);
}

#[tokio::test]
async fn failed_sign_ins_are_throttled_and_audited() {
    let db = common::fresh_database_url("sessions-throttle").await;
    let admin_pw = new_password();
    let gw = spawn(&db, &admin_pw).await;
    let (right, wrong) = (new_password(), new_password());
    gw.create_user("kim", &right, "viewer").await;
    common::within_one_minute(std::time::Duration::from_secs(30)).await;

    // Successful sign-ins do not use up the budget.
    for _ in 0..12 {
        gw.session("kim", &right).await;
    }
    let mut statuses = Vec::new();
    for _ in 0..14 {
        statuses.push(gw.login("kim", &wrong).await.0);
    }
    assert_eq!(statuses[..10], [401; 10]);
    assert_eq!(statuses[10..], [429; 4]);
    // Over the limit even the right password waits; another account does not.
    assert_eq!(gw.login("kim", &right).await.0, 429);
    assert_eq!(gw.login("admin", &admin_pw).await.0, 200);
    // Guessing across usernames runs into the per-address limit.
    let mut last = 0;
    for i in 0..60 {
        last = gw.login(&format!("ghost{i}"), &wrong).await.0;
    }
    assert_eq!(last, 429);

    let rows = atlas_inventory::audit::list(&gw.state.pool, None, None, None, None, 500)
        .await
        .unwrap();
    let rows = serde_json::to_value(rows).unwrap();
    let denied: Vec<&Value> = rows
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["action"] == "auth.login" && r["status"] == "denied")
        .collect();
    assert_eq!(
        denied.iter().filter(|r| r["resource_id"] == "kim").count(),
        // Ten wrong passwords, and one row for the refusals from this address.
        11,
        "{denied:?}"
    );
    // Bounded: a flood of refused attempts does not grow the log.
    assert!(denied.len() <= 51, "{} rows", denied.len());
    let text = rows.to_string();
    assert!(text.contains("127.0.0.1"));
    assert!(!text.contains(&wrong) && !text.contains(&right));
}

/// A gateway with authentication off, as a local `make run` has it.
async fn spawn_open(database_url: &str, admin_password: &str) -> Gateway {
    let mut open = config(database_url, admin_password);
    open.auth_required = false;
    serve(open, 0).await
}

#[tokio::test]
async fn an_unset_admin_password_signs_nobody_in_when_auth_is_on() {
    let db = common::fresh_database_url("sessions-nopassword").await;
    let gw = spawn(&db, "").await;
    assert_eq!(gw.login("admin", &new_password()).await.0, 401);
    // No console account is seeded either: the bootstrap admin exists only in the configuration.
    assert!(atlas_inventory::users::list(&gw.state.pool)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn without_auth_or_a_password_the_console_signs_the_admin_in() {
    let db = common::fresh_database_url("sessions-open").await;
    let gw = spawn_open(&db, "").await;
    assert_eq!(gw.login("admin", &new_password()).await.0, 200);
    assert_eq!(gw.login("someone", &new_password()).await.0, 401);
    // A password that is set is still checked.
    let admin_pw = new_password();
    let gw = spawn_open(&db, &admin_pw).await;
    assert_eq!(gw.login("admin", &new_password()).await.0, 401);
    assert_eq!(gw.login("admin", &admin_pw).await.0, 200);
}

#[tokio::test]
async fn accounts_created_without_auth_are_reported() {
    let db = common::fresh_database_url("sessions-leftover").await;
    let open = spawn_open(&db, "").await;
    let r = open
        .http
        .post(format!("{}/auth/users", open.base))
        .json(&json!({ "username": "stranger", "password": new_password(), "role": "admin" }))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 201);

    let closed = spawn(&db, &new_password()).await;
    closed.create_user("kim", &new_password(), "viewer").await;
    assert_eq!(
        atlas_gateway::startup::accounts_created_without_auth(&closed.state.pool)
            .await
            .unwrap(),
        ["stranger (admin)"]
    );
}
