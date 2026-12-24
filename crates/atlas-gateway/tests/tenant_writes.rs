// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Cross-tenant writes and reads, and the safety of the volume write path: quota under concurrency,
//! oversized requests, idempotent creates, and volumes that must stay deleted or not be left behind.

use std::sync::Arc;

use async_trait::async_trait;
use atlas_api_types::{
    CreateVolumeRequest, CreateVolumeResult, DiscoveryResult, MetricSample, StorageHealth,
    StoragePool, StorageVolume, VolumeKind,
};
use atlas_common::config::CephDriverMode;
use atlas_common::Config;
use atlas_driver_core::{DriverError, StorageDriver};
use atlas_driver_native::FakeNativeDriver;
use atlas_gateway::routes;
use atlas_gateway::startup::{attach_native_driver, build_state, BuildOptions, NATIVE_BACKEND_ID};
use atlas_gateway::state::AppState;
use reqwest::Method;
use serde_json::{json, Value};

mod common;

const SECRET: &str = "tenant-writes-test-secret-32-bytes!!";

struct Gateway {
    base: String,
    state: AppState,
    native: Arc<FakeNativeDriver>,
    a: String,
    b: String,
    admin: String,
}

fn token(subject: &str, role: &str, tenant: &str) -> String {
    atlas_gateway::auth::mint_token(SECRET, subject, role, tenant, 3600)
        .unwrap()
        .0
}

/// A gateway with auth on, no Kubernetes, and the in-memory atlas-native driver.
async fn spawn() -> Gateway {
    let database_url = common::fresh_database_url("tenant-writes").await;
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
    let native = Arc::new(FakeNativeDriver::new(NATIVE_BACKEND_ID));
    attach_native_driver(&state.pool, &state.drivers, native.clone())
        .await
        .unwrap();
    let app = routes::router(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Gateway {
        base: format!("http://{addr}/api/atlas/v1"),
        state,
        native,
        a: token("alice", "operator", "ten-a"),
        b: token("bob", "operator", "ten-b"),
        admin: token("root", "admin", "global"),
    }
}

impl Gateway {
    async fn call(&self, token: &str, method: Method, path: &str, body: Value) -> (u16, Value) {
        let mut r = reqwest::Client::new()
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(token);
        if !body.is_null() {
            r = r.json(&body);
        }
        let r = r.send().await.unwrap();
        let status = r.status().as_u16();
        (status, r.json().await.unwrap_or(Value::Null))
    }

    async fn get(&self, token: &str, path: &str) -> (u16, Value) {
        self.call(token, Method::GET, path, Value::Null).await
    }

    async fn post(&self, token: &str, path: &str, body: Value) -> (u16, Value) {
        self.call(token, Method::POST, path, body).await
    }

    async fn delete(&self, token: &str, path: &str) -> (u16, Value) {
        self.call(token, Method::DELETE, path, Value::Null).await
    }

    async fn seed_volume(&self, id: &str, tenant: &str) {
        atlas_inventory::upsert_volume(&self.state.pool, "bkd_ceph_lab", tenant, &volume(id), None)
            .await
            .unwrap();
    }

    async fn wait_job(&self, id: &str) -> String {
        for _ in 0..200 {
            let job = atlas_inventory::jobs::get_job(&self.state.pool, id)
                .await
                .unwrap()
                .unwrap();
            if job.state == "succeeded" || job.state == "failed" {
                return job.state;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("job {id} did not finish");
    }

    /// A create on the native backend (synchronous).
    async fn native_create(
        &self,
        token: &str,
        tenant: &str,
        name: &str,
        size: i64,
    ) -> (u16, Value) {
        self.post(
            token,
            "/volumes",
            json!({ "tenant_id": tenant, "name": name, "size_bytes": size,
                    "kubernetes": { "backend_id": NATIVE_BACKEND_ID } }),
        )
        .await
    }

    async fn quota(&self, tenant: &str, max_bytes: i64, max_volumes: i64) {
        let (status, body) = self
            .call(
                &self.admin,
                Method::PUT,
                &format!("/tenants/{tenant}/quota"),
                json!({ "max_bytes": max_bytes, "max_volumes": max_volumes }),
            )
            .await;
        assert_eq!(status, 200, "{body}");
    }
}

fn volume(id: &str) -> StorageVolume {
    StorageVolume {
        id: id.into(),
        cluster_id: None,
        pool_id: None,
        name: id.into(),
        kind: VolumeKind::Block,
        backend_native_id: Some(format!("rbd:pool/{id}")),
        size_bytes: 1 << 30,
        used_bytes: None,
        state: "bound".into(),
        health: atlas_api_types::Health::Ok,
        kubernetes_namespace: Some("ns-a".into()),
        pvc_name: Some(id.into()),
        storage_class_name: Some("zyvor-rbd-dev".into()),
    }
}

fn names(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap_or_else(|| panic!("not a list: {v}"))
        .iter()
        .map(|r| r["tenant_id"].as_str().unwrap_or_default().to_string())
        .collect()
}

#[tokio::test]
async fn volume_labels_schedules_and_tenant_records_are_private() {
    let g = spawn().await;
    g.seed_volume("vol_a", "ten-a").await;
    g.seed_volume("vol_b", "ten-b").await;

    let (status, _) = g
        .call(
            &g.b,
            Method::PUT,
            "/volumes/vol_a/labels",
            json!({ "x": "y" }),
        )
        .await;
    assert_eq!(status, 404, "label another tenant's volume");
    assert_eq!(g.get(&g.b, "/volumes/vol_a/labels").await.0, 404);
    assert_eq!(g.get(&g.b, "/volumes/vol_a/bindings").await.0, 404);
    let (status, _) = g
        .post(
            &g.b,
            "/volumes/vol_a/schedule",
            json!({ "interval_secs": 3600 }),
        )
        .await;
    assert_eq!(status, 404, "schedule another tenant's volume");

    let (status, sched) = g
        .post(
            &g.a,
            "/volumes/vol_a/schedule",
            json!({ "interval_secs": 3600 }),
        )
        .await;
    assert_eq!(status, 201, "{sched}");
    let sid = sched["id"].as_str().unwrap();
    assert_eq!(g.delete(&g.b, &format!("/schedules/{sid}")).await.0, 404);
    assert!(names(&g.get(&g.b, "/schedules").await.1).is_empty());
    assert_eq!(names(&g.get(&g.a, "/schedules").await.1), ["ten-a"]);
    assert_eq!(g.delete(&g.a, &format!("/schedules/{sid}")).await.0, 200);

    atlas_inventory::snapshots::insert_snapshot(
        &g.state.pool,
        "snap_a",
        "ten-a",
        "vol_a",
        "s",
        None,
        "crash",
        "ready",
    )
    .await
    .unwrap();
    assert!(names(&g.get(&g.b, "/snapshots").await.1).is_empty());
    assert_eq!(names(&g.get(&g.a, "/snapshots").await.1), ["ten-a"]);
    assert_eq!(names(&g.get(&g.admin, "/snapshots").await.1), ["ten-a"]);

    assert_eq!(names(&g.get(&g.b, "/tenants").await.1), ["ten-b"]);
    assert_eq!(
        names(&g.get(&g.admin, "/tenants").await.1),
        ["ten-a", "ten-b"]
    );
    assert_eq!(g.get(&g.b, "/tenants/ten-a/quota").await.0, 404);
    assert_eq!(g.get(&g.b, "/tenants/ten-a/policies").await.0, 404);
    assert_eq!(g.get(&g.a, "/tenants/ten-a/quota").await.0, 200);
}

#[tokio::test]
async fn databridge_records_belong_to_their_tenant() {
    let g = spawn().await;
    let (status, source) = g
        .post(
            &g.a,
            "/databridge/sources",
            json!({ "name": "src", "kind": "postgres" }),
        )
        .await;
    assert_eq!(status, 201, "{source}");
    assert_eq!(source["tenant_id"], "ten-a");
    let sid = source["id"].as_str().unwrap().to_string();
    let (status, plan) = g
        .post(
            &g.a,
            "/databridge/plans",
            json!({ "name": "p", "source_id": sid }),
        )
        .await;
    assert_eq!(status, 201, "{plan}");
    assert_eq!(plan["tenant_id"], "ten-a");
    let pid = plan["id"].as_str().unwrap().to_string();
    let object = json!({ "name": "o", "source_endpoint": "http://s", "source_bucket": "in",
                         "dest_endpoint": "http://d", "dest_bucket": "out" });
    let (status, migration) = g.post(&g.a, "/databridge/object", object.clone()).await;
    assert_eq!(status, 201, "{migration}");
    assert_eq!(migration["tenant_id"], "ten-a");
    let oid = migration["id"].as_str().unwrap().to_string();

    for list in ["sources", "plans", "object"] {
        let path = format!("/databridge/{list}");
        assert!(names(&g.get(&g.b, &path).await.1).is_empty(), "{path}");
        assert_eq!(names(&g.get(&g.a, &path).await.1), ["ten-a"], "{path}");
    }
    for path in [
        format!("/databridge/sources/{sid}"),
        format!("/databridge/plans/{pid}"),
        format!("/databridge/plans/{pid}/rollback-drill"),
        format!("/databridge/object/{oid}"),
    ] {
        assert_eq!(g.get(&g.b, &path).await.0, 404, "GET {path}");
    }
    for path in [
        format!("/databridge/sources/{sid}/discover"),
        format!("/databridge/plans/{pid}/assess"),
        format!("/databridge/plans/{pid}/provision"),
        format!("/databridge/plans/{pid}/full-load"),
        format!("/databridge/plans/{pid}/cdc/stop"),
        format!("/databridge/object/{oid}/start"),
    ] {
        assert_eq!(g.post(&g.b, &path, Value::Null).await.0, 404, "POST {path}");
    }
    let (status, _) = g
        .post(
            &g.b,
            "/databridge/plans",
            json!({ "name": "p2", "source_id": sid }),
        )
        .await;
    assert_eq!(status, 404, "plan against another tenant's source");
    let mut spoofed = object;
    spoofed["tenant_id"] = json!("ten-a");
    assert_eq!(g.post(&g.b, "/databridge/object", spoofed).await.0, 403);
    for path in [
        format!("/databridge/plans/{pid}"),
        format!("/databridge/sources/{sid}"),
        format!("/databridge/object/{oid}"),
    ] {
        assert_eq!(g.delete(&g.b, &path).await.0, 404, "DELETE {path}");
        assert_eq!(g.get(&g.a, &path).await.0, 200, "{path} survived");
    }

    // The owner's jobs carry its tenant.
    let (status, job) = g
        .post(
            &g.a,
            &format!("/databridge/sources/{sid}/discover"),
            Value::Null,
        )
        .await;
    assert_eq!(status, 202, "{job}");
    let job = job["job_id"].as_str().unwrap();
    assert_eq!(
        g.get(&g.a, &format!("/jobs/{job}")).await.1["tenant_id"],
        "ten-a"
    );
}

#[tokio::test]
async fn jobs_are_recorded_for_and_visible_to_the_owning_tenant() {
    let g = spawn().await;
    g.seed_volume("vol_a", "ten-a").await;
    g.state.jobs.set_paused(true, "test").await.unwrap();

    let mut jobs = Vec::new();
    for (token, method, path, body) in [
        (
            &g.a,
            Method::POST,
            "/volumes/vol_a/snapshots",
            json!({ "name": "s" }),
        ),
        (
            &g.a,
            Method::POST,
            "/volumes/vol_a/expand",
            json!({ "new_size_bytes": 2_u64 << 30 }),
        ),
        (
            &g.admin,
            Method::DELETE,
            "/volumes/vol_a?confirm=true",
            Value::Null,
        ),
    ] {
        let (status, reply) = g.call(token, method, path, body).await;
        assert_eq!(status, 202, "{path}: {reply}");
        jobs.push(reply["job_id"].as_str().unwrap().to_string());
    }
    for id in &jobs {
        let (status, job) = g.get(&g.a, &format!("/jobs/{id}")).await;
        assert_eq!((status, &job["tenant_id"]), (200, &json!("ten-a")), "{job}");
        assert_eq!(g.get(&g.b, &format!("/jobs/{id}")).await.0, 404);
    }
    assert!(names(&g.get(&g.b, "/jobs").await.1).is_empty());
    assert_eq!(names(&g.get(&g.a, "/jobs").await.1).len(), 3);
    let watched = reqwest::Client::new()
        .get(format!("{}/jobs/{}/watch", g.base, jobs[0]))
        .bearer_auth(&g.b)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        watched.contains("not found") && !watched.contains("ten-a"),
        "{watched}"
    );
}

#[tokio::test]
async fn tenants_cannot_provision_into_platform_or_foreign_namespaces() {
    let g = spawn().await;
    let create = |namespace: &str| {
        json!({ "tenant_id": "ten-a", "name": "v", "size_bytes": 1024,
                "kubernetes": { "namespace": namespace } })
    };
    for ns in ["kube-system", "rook-ceph"] {
        let (status, body) = g.post(&g.a, "/volumes", create(ns)).await;
        assert_eq!(status, 403, "{ns}: {body}");
    }
    assert_eq!(
        g.post(&g.a, "/volumes", create("Not/A/Namespace")).await.0,
        400
    );
    assert_eq!(g.post(&g.a, "/volumes", create("ten-a")).await.0, 202);

    // A PVC clone cannot leave its source's namespace, where its snapshot lives.
    g.seed_volume("vol_a", "ten-a").await;
    atlas_inventory::snapshots::insert_snapshot(
        &g.state.pool,
        "snap_a",
        "ten-a",
        "vol_a",
        "s",
        None,
        "crash",
        "ready",
    )
    .await
    .unwrap();
    for verb in ["clone", "restore"] {
        let (status, body) = g
            .post(
                &g.a,
                &format!("/snapshots/snap_a/{verb}"),
                json!({ "name": "copy", "namespace": "ns-b" }),
            )
            .await;
        assert_eq!(status, 400, "{verb}: {body}");
    }
    // With no namespace in the request, as the console sends it, the source's is used.
    for verb in ["clone", "restore"] {
        let (status, body) = g
            .post(
                &g.a,
                &format!("/snapshots/snap_a/{verb}"),
                json!({ "name": format!("copy-{verb}") }),
            )
            .await;
        assert_eq!(status, 202, "{verb}: {body}");
        assert_eq!(body["resource"]["namespace"], "ten-a", "{verb}: {body}");
    }
}

#[tokio::test]
async fn parallel_creates_and_expands_stay_within_quota() {
    let g = spawn().await;
    const GIB: i64 = 1 << 30;
    g.quota("ten-a", 100 * GIB, 2).await;
    let creates = (0..12).map(|i| {
        let g = &g;
        async move {
            g.native_create(&g.a, "ten-a", &format!("race{i}"), GIB)
                .await
                .0
        }
    });
    let statuses = futures_util::future::join_all(creates).await;
    assert_eq!(
        statuses.iter().filter(|s| **s == 201).count(),
        2,
        "{statuses:?}"
    );
    assert_eq!(
        statuses.iter().filter(|s| **s == 409).count(),
        10,
        "{statuses:?}"
    );

    g.quota("ten-b", 2 * GIB, 0).await;
    let (status, made) = g.native_create(&g.b, "ten-b", "small", GIB).await;
    assert_eq!(status, 201, "{made}");
    let id = made["volume_id"].as_str().unwrap();
    let expand = |size: i64| json!({ "new_size_bytes": size });
    let (status, body) = g
        .post(&g.b, &format!("/volumes/{id}/expand"), expand(100 * GIB))
        .await;
    assert_eq!(status, 409, "{body}");
    let (status, body) = g
        .post(&g.b, &format!("/volumes/{id}/expand"), expand(2 * GIB))
        .await;
    assert_eq!(status, 200, "{body}");

    // Claims of jobs still queued count too, for expands of PVC volumes as well.
    g.state.jobs.set_paused(true, "test").await.unwrap();
    g.seed_volume("vol_c", "ten-c").await;
    g.seed_volume("vol_d", "ten-c").await;
    g.quota("ten-c", 4 * GIB, 0).await;
    let c = token("carol", "operator", "ten-c");
    assert_eq!(
        g.post(&c, "/volumes/vol_c/expand", expand(3 * GIB)).await.0,
        202
    );
    assert_eq!(
        g.post(&c, "/volumes/vol_d/expand", expand(2 * GIB)).await.0,
        409
    );
    let create = json!({ "tenant_id": "ten-c", "name": "more", "size_bytes": GIB });
    assert_eq!(g.post(&c, "/volumes", create).await.0, 409);
}

#[tokio::test]
async fn oversized_volumes_are_refused_and_never_break_usage() {
    let g = spawn().await;
    let (status, body) = g.native_create(&g.a, "ten-a", "huge", i64::MAX).await;
    assert_eq!(status, 400, "{body}");
    g.seed_volume("vol_a", "ten-a").await;
    let (status, body) = g
        .post(
            &g.a,
            "/volumes/vol_a/expand",
            json!({ "new_size_bytes": i64::MAX }),
        )
        .await;
    assert_eq!(status, 400, "{body}");

    // Rows that large may already be on record: sums must saturate, not fail.
    for id in ["vol_x", "vol_y"] {
        let mut v = volume(id);
        v.size_bytes = i64::MAX;
        atlas_inventory::upsert_volume(&g.state.pool, "bkd_ceph_lab", "ten-a", &v, None)
            .await
            .unwrap();
    }
    g.quota("ten-a", 10 << 30, 0).await;
    let (status, quota) = g.get(&g.a, "/tenants/ten-a/quota").await;
    assert_eq!(status, 200, "{quota}");
    let (status, body) = g.native_create(&g.a, "ten-a", "one-more", 1 << 30).await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(g.get(&g.admin, "/tenants").await.0, 200);
}

#[tokio::test]
async fn a_native_create_that_cannot_be_recorded_leaves_nothing_behind() {
    // The failure is injected with a SQLite trigger.
    if std::env::var("ATLAS_TEST_DATABASE_URL").is_ok_and(|v| !v.trim().is_empty()) {
        return;
    }
    let g = spawn().await;
    sqlx::query(
        "CREATE TRIGGER refuse_bindings BEFORE INSERT ON product_bindings
         BEGIN SELECT RAISE(ABORT, 'refused'); END",
    )
    .execute(&g.state.pool)
    .await
    .unwrap();
    let (status, body) = g
        .post(
            &g.a,
            "/volumes",
            json!({ "tenant_id": "ten-a", "name": "orphan", "size_bytes": 1 << 20,
                    "kubernetes": { "backend_id": NATIVE_BACKEND_ID },
                    "owner": { "product": "p", "resource_type": "vm", "resource_id": "1",
                               "role": "root_disk" } }),
        )
        .await;
    assert_eq!(status, 500, "{body}");
    let left = g.native.discover().await.unwrap().volumes;
    assert!(
        left.iter().all(|v| v.name != "orphan"),
        "left on the cluster"
    );
    let rows = atlas_inventory::list_volumes(&g.state.pool).await.unwrap();
    assert!(rows.iter().all(|v| v.name != "orphan"), "left in inventory");
}

#[tokio::test]
async fn a_repeated_create_follows_the_original_only_while_it_stands() {
    let g = spawn().await;
    g.state.jobs.set_paused(true, "test").await.unwrap();
    let create = |namespace: &str| {
        json!({ "tenant_id": "ten-a", "name": "cycle", "size_bytes": 1024,
                "kubernetes": { "namespace": namespace } })
    };
    let (_, first) = g.post(&g.a, "/volumes", create("one")).await;
    let (status, again) = g.post(&g.a, "/volumes", create("one")).await;
    assert_eq!(status, 202, "{again}");
    assert_eq!(again["job_id"], first["job_id"]);
    assert_eq!(
        again["resource"]["volume_id"], first["resource"]["volume_id"],
        "a repeat names the original volume"
    );
    let (_, elsewhere) = g.post(&g.a, "/volumes", create("two")).await;
    assert_ne!(elsewhere["job_id"], first["job_id"], "another namespace");

    // Without Kubernetes the job fails: the same request then tries again.
    g.state.jobs.set_paused(false, "test").await.unwrap();
    let job = first["job_id"].as_str().unwrap();
    assert_eq!(g.wait_job(job).await, "failed");
    let (_, retry) = g.post(&g.a, "/volumes", create("one")).await;
    assert_ne!(retry["job_id"], first["job_id"], "after a failure");

    // A succeeded create stands while its volume exists.
    let retry_id = retry["job_id"].as_str().unwrap();
    g.wait_job(retry_id).await;
    let volume_id = retry["resource"]["volume_id"].as_str().unwrap();
    atlas_inventory::jobs::mark_succeeded(&g.state.pool, retry_id, &json!({}))
        .await
        .unwrap();
    g.seed_volume(volume_id, "ten-a").await;
    let (_, same) = g.post(&g.a, "/volumes", create("one")).await;
    assert_eq!(same["job_id"], retry["job_id"]);
    atlas_inventory::delete_volume_row(&g.state.pool, volume_id)
        .await
        .unwrap();
    let (_, fresh) = g.post(&g.a, "/volumes", create("one")).await;
    assert_ne!(
        fresh["job_id"], retry["job_id"],
        "after the volume was deleted"
    );
    assert_ne!(
        fresh["resource"]["volume_id"],
        retry["resource"]["volume_id"]
    );
}

/// The fixture driver, with a volume being deleted while a discovery pass is listing it.
struct DeletedDuringListing {
    inner: Arc<FakeNativeDriver>,
    pool: sqlx::AnyPool,
    volume_id: String,
}

#[async_trait]
impl StorageDriver for DeletedDuringListing {
    fn backend_id(&self) -> &str {
        self.inner.backend_id()
    }
    async fn discover(&self) -> Result<DiscoveryResult, DriverError> {
        let listed = self.inner.discover().await?;
        assert!(listed.volumes.iter().any(|v| v.id == self.volume_id));
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        atlas_inventory::delete_volume_row(&self.pool, &self.volume_id)
            .await
            .unwrap();
        Ok(listed)
    }
    async fn health(&self) -> Result<StorageHealth, DriverError> {
        self.inner.health().await
    }
    async fn list_pools(&self) -> Result<Vec<StoragePool>, DriverError> {
        self.inner.list_pools().await
    }
    async fn list_volumes(&self, pool: &str) -> Result<Vec<StorageVolume>, DriverError> {
        self.inner.list_volumes(pool).await
    }
    async fn metrics(&self) -> Result<Vec<MetricSample>, DriverError> {
        self.inner.metrics().await
    }
    async fn create_volume(
        &self,
        req: CreateVolumeRequest,
    ) -> Result<CreateVolumeResult, DriverError> {
        self.inner.create_volume(req).await
    }
}

#[tokio::test]
async fn a_discovery_pass_does_not_bring_back_a_volume_deleted_while_it_ran() {
    let g = spawn().await;
    let (status, made) = g.native_create(&g.a, "ten-a", "gone", 1 << 20).await;
    assert_eq!(status, 201, "{made}");
    let volume_id = made["volume_id"].as_str().unwrap().to_string();
    let driver = Arc::new(DeletedDuringListing {
        inner: g.native.clone(),
        pool: g.state.pool.clone(),
        volume_id: volume_id.clone(),
    });
    atlas_discovery::run_discovery(&g.state.pool, driver, None, None)
        .await
        .unwrap();
    assert!(atlas_inventory::get_volume(&g.state.pool, &volume_id)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn rbd_qos_is_limited_to_the_images_tenant() {
    let g = spawn().await;
    g.seed_volume("vol_a", "ten-a").await;
    g.state.jobs.set_paused(true, "test").await.unwrap();
    let qos = |image: &str| format!("/rbd-images/pool/{image}/qos?iops=5");
    for image in ["vol_a", "unrecorded"] {
        let (status, body) = g.post(&g.b, &qos(image), Value::Null).await;
        assert_eq!(status, 404, "{image}: {body}");
    }
    for token in [&g.a, &g.admin] {
        let (status, reply) = g.post(token, &qos("vol_a"), Value::Null).await;
        assert_eq!(status, 202, "{reply}");
        let id = reply["job_id"].as_str().unwrap();
        let job = g.get(&g.admin, &format!("/jobs/{id}")).await.1;
        assert_eq!(job["tenant_id"], "ten-a", "{job}");
    }
}

/// The only test here that sets `ATLAS_TENANT_NAMESPACES`; it lists no tenant the others use.
#[tokio::test]
async fn tenants_only_name_secrets_in_their_own_namespaces() {
    let g = spawn().await;
    let t = token("sam", "operator", "ten-s");
    let source = |namespace: Option<&str>, secret: &str, endpoint: &str| {
        let mut body = json!({ "name": "s", "kind": "postgres", "secret_ref": secret,
                               "endpoint": endpoint });
        if let Some(ns) = namespace {
            body["secret_namespace"] = json!(ns);
        }
        body
    };
    let object = |namespace: &str| {
        json!({ "name": "o", "source_endpoint": "http://s", "source_bucket": "in",
                "dest_endpoint": "http://d", "dest_bucket": "out",
                "source_secret_ref": "a", "dest_secret_ref": "b", "secret_namespace": namespace })
    };
    // Not listed: no Secret at all, whatever the namespace.
    for ns in [Some("ten-s-ns"), Some("kube-system"), None] {
        let (status, body) = g
            .post(&t, "/databridge/sources", source(ns, "creds", "db"))
            .await;
        assert_eq!(status, 403, "{ns:?}: {body}");
    }
    assert_eq!(
        g.post(&t, "/databridge/object", object("ten-s-ns")).await.0,
        403
    );
    // Admins creating global records are unrestricted.
    let (status, body) = g
        .post(
            &g.admin,
            "/databridge/sources",
            source(Some("kube-system"), "creds", "db"),
        )
        .await;
    assert_eq!(status, 201, "{body}");

    std::env::set_var(
        "ATLAS_TENANT_NAMESPACES",
        "ten-s=ten-s-ns,zyvor-databridge,kube-system",
    );
    for (ns, secret, endpoint, expected) in [
        (Some("ten-s-ns"), "creds", "db", 201),
        (None, "src-creds", "db", 201),
        (None, "edge-1a2b3c4d-app", "db", 403),
        (Some("kube-system"), "creds", "db", 403),
        (Some("other"), "creds", "db", 403),
        (Some("ten-s-ns"), "creds", "${secrets:kube-system/x:y}", 400),
    ] {
        let (status, body) = g
            .post(&t, "/databridge/sources", source(ns, secret, endpoint))
            .await;
        assert_eq!(status, expected, "{ns:?} {endpoint}: {body}");
    }
    assert_eq!(
        g.post(&t, "/databridge/object", object("other")).await.0,
        403
    );
    assert_eq!(
        g.post(&t, "/databridge/object", object("ten-s-ns")).await.0,
        201
    );
}

#[tokio::test]
async fn bucket_claims_and_shared_infrastructure_are_not_open_to_tenants() {
    let g = spawn().await;
    g.state.jobs.set_paused(true, "test").await.unwrap();
    let (status, body) = g
        .post(
            &g.a,
            "/buckets",
            json!({ "name": "claim-a", "namespace": "kube-system" }),
        )
        .await;
    assert_eq!(status, 403, "{body}");

    let (status, body) = g.post(&g.a, "/buckets", json!({ "name": "claim-a" })).await;
    assert_eq!(status, 202, "{body}");
    let id = body["job_id"].as_str().unwrap();
    let job = atlas_inventory::jobs::get_job(&g.state.pool, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(job.tenant_id, "ten-a");

    for path in ["/ceph/pools", "/ceph/filesystems", "/ceph/object-stores"] {
        let (status, body) = g.post(&g.a, path, json!({ "name": "shared" })).await;
        assert_eq!(status, 403, "{path}: {body}");
    }
}

#[tokio::test]
async fn alerts_mirrors_and_events_of_other_tenants_are_hidden() {
    let g = spawn().await;
    g.seed_volume("vol_b", "ten-b").await;
    for (id, kind, resource) in [("al_b", "tenant", "ten-b"), ("al_pool", "pool", "pool_x")] {
        atlas_inventory::alerts::upsert_open(
            &g.state.pool,
            id,
            "warning",
            "test",
            kind,
            resource,
            id,
            "d",
            &json!({}),
        )
        .await
        .unwrap();
    }
    atlas_inventory::dr::upsert_mirror(
        &g.state.pool,
        "mir_b",
        "global",
        Some("vol_b"),
        "pool",
        "vol_b",
        None,
        "snapshot",
        "primary",
        "enabled",
    )
    .await
    .unwrap();

    let ids = |v: &Value| {
        v.as_array()
            .unwrap_or_else(|| panic!("not a list: {v}"))
            .iter()
            .map(|r| r["id"].as_str().unwrap_or_default().to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&g.get(&g.a, "/alerts").await.1), ["al_pool"]);
    assert_eq!(ids(&g.get(&g.b, "/alerts").await.1).len(), 2);
    let events = g.get(&g.a, "/events").await.1;
    assert!(!ids(&events).contains(&"al_b".to_string()), "{events}");
    for action in ["ack", "silence", "resolve"] {
        let (status, body) = g
            .post(&g.a, &format!("/alerts/al_b/{action}"), Value::Null)
            .await;
        assert_eq!(status, 404, "{action}: {body}");
    }
    let (status, body) = g.post(&g.b, "/alerts/al_b/ack", Value::Null).await;
    assert_eq!(status, 200, "{body}");

    assert!(ids(&g.get(&g.a, "/dr/mirrors").await.1).is_empty());
    assert_eq!(ids(&g.get(&g.b, "/dr/mirrors").await.1), ["mir_b"]);
    let (status, body) = g
        .post(&g.a, "/dr/mirrors/mir_b/rpo", json!({ "rpo_seconds": 5 }))
        .await;
    assert_eq!(status, 404, "{body}");
}
