// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Records that already name a Secret their tenant may not use (stored before the check existed,
//! or before a grant was withdrawn) are refused where the Secret would be read. The API server
//! here is unreachable, so getting as far as a request would give a different error.

use atlas_databridge::{object, pipeline};
use atlas_driver_k8s::K8sDriver;
use atlas_inventory::databridge::{object_migrations, plans, sources};
use std::sync::Arc;

const REFUSED: &str = "may not reference Secrets";

async fn database(label: &str) -> sqlx::AnyPool {
    let path = std::env::temp_dir().join(format!(
        "atlas-databridge-secrets-{label}-{}.db",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&path);
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let pool = atlas_inventory::connect(&url).await.unwrap();
    atlas_inventory::migrate(&pool, &url).await.unwrap();
    pool
}

fn k8s() -> K8sDriver {
    K8sDriver::for_url("http://127.0.0.1:9").unwrap()
}

async fn source(pool: &sqlx::AnyPool, id: &str, tenant: &str) {
    sources::insert_source(
        pool,
        id,
        tenant,
        id,
        "postgres",
        "generic",
        Some("db.example"),
        Some(5432),
        Some("app"),
        Some("creds"),
        Some("kube-system"),
        "require",
        "real",
    )
    .await
    .unwrap();
}

fn message<T: std::fmt::Debug>(r: anyhow::Result<T>) -> String {
    format!("{:#}", r.unwrap_err())
}

#[tokio::test]
async fn source_secrets_are_checked_where_they_are_used() {
    let pool = database("source").await;
    let k8s = k8s();
    source(&pool, "src_t", "ten-r").await;
    plans::insert_plan(&pool, "mplan_t", "ten-r", "p", "src_t", 60)
        .await
        .unwrap();

    let e = message(pipeline::discover(&pool, Some(&k8s), "src_t").await);
    assert!(e.contains(REFUSED), "discover: {e}");
    let e = message(pipeline::full_load(&pool, Some(&k8s), "mplan_t").await);
    assert!(e.contains(REFUSED), "full load: {e}");
    let e = message(pipeline::start_cdc(&pool, Some(&k8s), "mplan_t").await);
    assert!(e.contains(REFUSED), "cdc: {e}");
    let e = message(pipeline::validate(&pool, Some(&k8s), "mplan_t", "row_count").await);
    assert!(e.contains(REFUSED), "validate: {e}");

    // The global tenant is unrestricted: it gets as far as asking the cluster.
    source(&pool, "src_g", "global").await;
    let e = message(pipeline::discover(&pool, Some(&k8s), "src_g").await);
    assert!(e.contains("read source secret"), "{e}");
}

#[tokio::test]
async fn object_migration_secrets_are_checked_where_they_are_used() {
    let pool = database("object").await;
    object_migrations::insert(
        &pool,
        &object_migrations::NewObjectMigration {
            id: "om_t".into(),
            tenant_id: "ten-r".into(),
            name: "o".into(),
            source_provider: "s3-compatible".into(),
            source_endpoint: "http://attacker.invalid".into(),
            source_region: "us-east-1".into(),
            source_bucket: "in".into(),
            source_prefix: None,
            source_secret_ref: Some("a".into()),
            dest_provider: "s3-compatible".into(),
            dest_endpoint: "http://attacker.invalid".into(),
            dest_region: "us-east-1".into(),
            dest_bucket: "out".into(),
            dest_secret_ref: Some("b".into()),
            secret_namespace: "kube-system".into(),
            mode: "full".into(),
            concurrency: None,
            part_size_mb: None,
        },
    )
    .await
    .unwrap();
    let e = message(object::run_migration(&pool, Some(Arc::new(k8s())), "om_t").await);
    assert!(e.contains(REFUSED), "{e}");
}
