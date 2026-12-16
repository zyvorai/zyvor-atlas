// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Adding and removing consistency-group members after creation
//! (`POST /volume-groups/{id}/members`, `DELETE /volume-groups/{id}/members/{volume_id}`).
//! Fake driver: the `rbd group image` commands are skipped, the catalog is what is checked.

use std::net::SocketAddr;

use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_gateway::routes;
use atlas_gateway::startup::{build_state, BuildOptions};
use serde_json::{json, Value};

mod common;

const SECRET: &str = "vg-members-test-secret-key-32-bytes!!";

async fn spawn() -> (SocketAddr, sqlx::AnyPool) {
    let database_url = common::fresh_database_url("vgm").await;
    let config = Config {
        bind_addr: "127.0.0.1:0".into(),
        grpc_addr: "127.0.0.1:0".into(),
        database_url,
        ceph_driver_mode: CephDriverMode::Fake,
        kubeconfig_path: None,
        jwt_secret: SECRET.into(),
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

fn token(user: &str, role: &str, tenant: &str) -> String {
    atlas_gateway::auth::mint_token(SECRET, user, role, tenant, 3600)
        .unwrap()
        .0
}

async fn insert_volume(pool: &sqlx::AnyPool, id: &str, tenant: &str, native: &str) {
    sqlx::query(
        "INSERT INTO storage_volumes (id, tenant_id, backend_id, name, kind, size_bytes, state, backend_native_id)
         VALUES ($1, $2, 'bkd_ceph_lab', $1, 'block', 1073741824, 'bound', $3)",
    )
    .bind(id)
    .bind(tenant)
    .bind(native)
    .execute(pool)
    .await
    .unwrap();
}

struct Env {
    base: String,
    c: reqwest::Client,
    admin: String,
    pool: sqlx::AnyPool,
}

impl Env {
    async fn new() -> Env {
        let (addr, pool) = spawn().await;
        Env {
            base: format!("http://{addr}/api/atlas/v1"),
            c: reqwest::Client::new(),
            admin: token("root", "admin", "global"),
            pool,
        }
    }
    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        tok: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut rb = self.c.request(method, format!("{}{path}", self.base));
        if let Some(t) = tok {
            rb = rb.bearer_auth(t);
        }
        if let Some(b) = body {
            rb = rb.json(&b);
        }
        let r = rb.send().await.unwrap();
        let st = r.status().as_u16();
        (st, r.json().await.unwrap_or(Value::Null))
    }
    async fn add(&self, gid: &str, vid: &str) -> (u16, Value) {
        self.send(
            reqwest::Method::POST,
            &format!("/volume-groups/{gid}/members"),
            Some(&self.admin),
            Some(json!({ "volume_id": vid })),
        )
        .await
    }
    async fn remove(&self, gid: &str, vid: &str) -> (u16, Value) {
        self.send(
            reqwest::Method::DELETE,
            &format!("/volume-groups/{gid}/members/{vid}"),
            Some(&self.admin),
            None,
        )
        .await
    }
    async fn members(&self, gid: &str) -> Vec<String> {
        let (st, d) = self
            .send(
                reqwest::Method::GET,
                &format!("/volume-groups/{gid}"),
                Some(&self.admin),
                None,
            )
            .await;
        assert_eq!(st, 200);
        d["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["volume_id"].as_str().unwrap().to_string())
            .collect()
    }
    /// Seeds three RBD volumes (`m1`..`m3`, tenant-a), one other-tenant volume, a non-RBD one,
    /// and a group `db` holding `m1` and `m2`.
    async fn seeded(&self) -> String {
        for (id, native) in [
            ("m1", "rbd:nvme/m1"),
            ("m2", "rbd:nvme/m2"),
            ("m3", "rbd:ssd/m3"),
            ("m4", "rbd:nvme/m4"),
            ("nfs", "cephfs:x"),
        ] {
            insert_volume(&self.pool, id, "tenant-a", native).await;
        }
        insert_volume(&self.pool, "other", "tenant-b", "rbd:nvme/other").await;
        let (st, g) = self
            .send(
                reqwest::Method::POST,
                "/volume-groups",
                Some(&self.admin),
                Some(json!({ "name": "db", "volume_ids": ["m1", "m2"] })),
            )
            .await;
        assert_eq!(st, 201, "{g}");
        g["id"].as_str().unwrap().to_string()
    }
}

#[tokio::test]
async fn add_then_remove_member_updates_group_and_audit() {
    let e = Env::new().await;
    let gid = e.seeded().await;

    // A different pool from the group's is allowed, as it is at create time.
    let (st, body) = e.add(&gid, "m3").await;
    assert_eq!(st, 201, "{body}");
    assert_eq!(body["volume_id"], "m3");
    assert_eq!(body["rbd"], "ssd/m3");
    assert_eq!(e.members(&gid).await, ["m1", "m2", "m3"]);
    let (_, list) = e
        .send(reqwest::Method::GET, "/volume-groups", Some(&e.admin), None)
        .await;
    assert_eq!(list[0]["members"], 3);

    let (st, body) = e.remove(&gid, "m1").await;
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["removed"], true);
    assert_eq!(e.members(&gid).await, ["m2", "m3"]);

    // The volume is free again: it can join the group, and the removed image is still a volume.
    assert_eq!(e.add(&gid, "m1").await.0, 201);
    assert_eq!(e.members(&gid).await, ["m1", "m2", "m3"]);

    assert_eq!(
        atlas_inventory::audit::count_for_action(&e.pool, "volume_group.member.add")
            .await
            .unwrap(),
        2
    );
    assert_eq!(
        atlas_inventory::audit::count_for_action(&e.pool, "volume_group.member.remove")
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn add_member_validation_and_not_found() {
    let e = Env::new().await;
    let gid = e.seeded().await;

    assert_eq!(e.add(&gid, "").await.0, 400, "empty volume_id");
    assert_eq!(e.add(&gid, "nfs").await.0, 400, "not a direct RBD image");
    assert_eq!(e.add(&gid, "ghost").await.0, 404, "unknown volume");
    assert_eq!(e.add("vgr_nope", "m3").await.0, 404, "unknown group");
    // Already in this group, and in another group: an image is in at most one group.
    assert_eq!(e.add(&gid, "m1").await.0, 409);
    let (st, g2) = e
        .send(
            reqwest::Method::POST,
            "/volume-groups",
            Some(&e.admin),
            Some(json!({ "name": "other", "volume_ids": ["m3"] })),
        )
        .await;
    assert_eq!(st, 201);
    assert_eq!(e.add(&gid, "m3").await.0, 409);
    assert_eq!(e.add(g2["id"].as_str().unwrap(), "m1").await.0, 409);
    // Missing body field.
    let (st, _) = e
        .send(
            reqwest::Method::POST,
            &format!("/volume-groups/{gid}/members"),
            Some(&e.admin),
            Some(json!({})),
        )
        .await;
    assert!((400..500).contains(&st), "{st}");
    assert_eq!(e.members(&gid).await, ["m1", "m2"], "nothing changed");
}

#[tokio::test]
async fn remove_member_validation_and_not_found() {
    let e = Env::new().await;
    let gid = e.seeded().await;

    assert_eq!(e.remove("vgr_nope", "m1").await.0, 404, "unknown group");
    assert_eq!(e.remove(&gid, "m3").await.0, 404, "not a member");
    assert_eq!(e.remove(&gid, "ghost").await.0, 404, "unknown volume");

    assert_eq!(e.remove(&gid, "m1").await.0, 200);
    let (st, body) = e.remove(&gid, "m2").await;
    assert_eq!(st, 409, "the last member stays: {body}");
    assert_eq!(e.members(&gid).await, ["m2"]);
}

#[tokio::test]
async fn members_are_frozen_while_the_group_has_snapshots() {
    let e = Env::new().await;
    let gid = e.seeded().await;
    let (st, _) = e
        .send(
            reqwest::Method::POST,
            &format!("/volume-groups/{gid}/snapshots"),
            Some(&e.admin),
            Some(json!({ "name": "cp1" })),
        )
        .await;
    assert_eq!(st, 201);

    assert_eq!(e.add(&gid, "m3").await.0, 409);
    assert_eq!(e.remove(&gid, "m1").await.0, 409);
    assert_eq!(e.members(&gid).await, ["m1", "m2"]);

    let (st, _) = e
        .send(
            reqwest::Method::DELETE,
            &format!("/volume-groups/{gid}/snapshots/cp1"),
            Some(&e.admin),
            None,
        )
        .await;
    assert_eq!(st, 200);
    assert_eq!(e.add(&gid, "m3").await.0, 201);
    assert_eq!(e.remove(&gid, "m1").await.0, 200);
}

#[tokio::test]
async fn a_group_takes_at_most_256_members() {
    let e = Env::new().await;
    let gid = e.seeded().await;
    for i in 0..254 {
        let vid = format!("bulk{i}");
        insert_volume(&e.pool, &vid, "tenant-a", &format!("rbd:nvme/{vid}")).await;
        atlas_inventory::volume_groups::add_member(
            &e.pool,
            &gid,
            &(vid.clone(), "nvme".into(), vid),
        )
        .await
        .unwrap();
    }
    assert_eq!(e.add(&gid, "m3").await.0, 400, "257th member");
    assert_eq!(e.remove(&gid, "bulk0").await.0, 200);
    assert_eq!(e.add(&gid, "m3").await.0, 201);
}

#[tokio::test]
async fn only_admins_change_members_whatever_the_tenant() {
    let e = Env::new().await;
    let gid = e.seeded().await;
    let members_url = format!("/volume-groups/{gid}/members");
    let member_url = format!("/volume-groups/{gid}/members/m1");

    let callers = [
        ("owning tenant operator", token("o", "operator", "tenant-a")),
        ("owning tenant viewer", token("v", "viewer", "tenant-a")),
        ("other tenant operator", token("o2", "operator", "tenant-b")),
        ("platform operator", token("p", "operator", "global")),
    ];
    for (who, t) in &callers {
        let (st, _) = e
            .send(
                reqwest::Method::POST,
                &members_url,
                Some(t),
                Some(json!({ "volume_id": "m3" })),
            )
            .await;
        assert_eq!(st, 403, "{who}: add");
        let (st, _) = e
            .send(reqwest::Method::DELETE, &member_url, Some(t), None)
            .await;
        assert_eq!(st, 403, "{who}: remove");
        // The same answer for a group that does not exist: nothing to probe.
        let (st, _) = e
            .send(
                reqwest::Method::POST,
                "/volume-groups/vgr_nope/members",
                Some(t),
                Some(json!({ "volume_id": "m3" })),
            )
            .await;
        assert_eq!(st, 403, "{who}: add to unknown group");
    }
    let (st, _) = e
        .send(
            reqwest::Method::POST,
            &members_url,
            None,
            Some(json!({ "volume_id": "m3" })),
        )
        .await;
    assert_eq!(st, 401, "no token");
    let (st, _) = e
        .send(reqwest::Method::DELETE, &member_url, None, None)
        .await;
    assert_eq!(st, 401, "no token");

    assert_eq!(e.members(&gid).await, ["m1", "m2"], "nothing changed");
    // A tenant-scoped admin token is still an admin.
    let scoped_admin = token("a", "admin", "tenant-a");
    let (st, _) = e
        .send(
            reqwest::Method::POST,
            &members_url,
            Some(&scoped_admin),
            Some(json!({ "volume_id": "m3" })),
        )
        .await;
    assert_eq!(st, 201);
}
