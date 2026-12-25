// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Install checks behind `GET /doctor`: things a deployment needs that otherwise only show up at
//! first use (default RBD pool, object store, pool mirroring, StorageClasses,
//! VolumeSnapshotClasses). Read-only, bounded, and never fatal: startup only logs the result.
//!
//! With `ATLAS_DEPLOYMENT_PROFILE=production` it also reports settings that are unsafe in
//! production (`production_checks`). Passing them does not make an install production-supported.

use std::fmt::Display;
use std::future::Future;
use std::time::Duration;

use atlas_api_types::{StorageClassInfo, StoragePool};
use atlas_common::config::{CephDriverMode, DriverMode};
use atlas_driver_k8s::rook::RookCrStatus;
use serde::Serialize;
use serde_json::{json, Value};

use crate::routes::util::{default_rbd_pool, CEPH_BACKEND_ID};
use crate::state::AppState;

/// Upper bound for each probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// The StorageClass `POST /buckets` claims from when the request names none.
const BUCKET_STORAGE_CLASS: &str = "zyvor-rgw-bucket";
/// The VolumeSnapshotClass scheduled snapshots, backups and the gRPC edge use.
const RBD_SNAPSHOT_CLASS: &str = "zyvor-rbd-snapclass";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    /// An optional feature will not work, or the check could not be made.
    Warn,
    /// A default provisioning path will fail.
    Fail,
    /// Not applicable to this deployment.
    Skip,
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub id: &'static str,
    pub status: Status,
    pub reason: String,
    /// What to do about it; absent when nothing needs doing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

fn check(id: &'static str, status: Status, reason: impl Into<String>) -> Check {
    Check {
        id,
        status,
        reason: reason.into(),
        fix: None,
    }
}

impl Check {
    fn fix(mut self, fix: impl Into<String>) -> Self {
        self.fix = Some(fix.into());
        self
    }
}

async fn bounded<T, E: Display>(f: impl Future<Output = Result<T, E>>) -> Result<T, String> {
    match tokio::time::timeout(PROBE_TIMEOUT, f).await {
        Ok(r) => r.map_err(|e| e.to_string()),
        Err(_) => Err("probe timed out".into()),
    }
}

fn pool_check(pool: &str, pools: &Result<Vec<StoragePool>, String>) -> Check {
    const ID: &str = "default_rbd_pool";
    match pools {
        Err(e) => check(ID, Status::Warn, format!("could not list Ceph pools: {e}"))
            .fix("Check that the gateway can reach Ceph (ceph.conf, keyring, monitors)."),
        Ok(list) if list.iter().any(|p| p.name == pool) => {
            check(ID, Status::Ok, format!("default RBD pool '{pool}' exists"))
        }
        Ok(list) => {
            let rbd: Vec<&str> = list
                .iter()
                .filter(|p| p.kind == "rbd")
                .map(|p| p.name.as_str())
                .collect();
            let found = if rbd.is_empty() {
                "none".to_string()
            } else {
                rbd.join(", ")
            };
            check(
                ID,
                Status::Fail,
                format!("default RBD pool '{pool}' does not exist (RBD pools found: {found})"),
            )
            .fix(format!(
                "Set ATLAS_CEPH_DEFAULT_RBD_POOL (Helm: ceph.defaultRbdPool) to an existing RBD pool, or create '{pool}'."
            ))
        }
    }
}

/// `info` is `rbd mirror pool info`; `None` when the default pool was not found.
fn mirroring_check(pool: &str, info: Option<Result<Value, String>>) -> Check {
    const ID: &str = "rbd_mirroring";
    let enable = format!(
        "Only needed for DR: set spec.mirroring on the CephBlockPool (or run `rbd mirror pool enable {pool} image`) and add a peer, see docs/DR.md."
    );
    match info {
        None => check(ID, Status::Skip, "the default RBD pool was not found"),
        Some(Err(e)) => check(
            ID,
            Status::Warn,
            format!("could not read mirroring state of pool '{pool}': {e}"),
        )
        .fix(enable),
        Some(Ok(v)) => {
            let mode = v["mode"].as_str().unwrap_or("disabled");
            if mode == "disabled" {
                check(
                    ID,
                    Status::Warn,
                    format!("RBD mirroring is not enabled on pool '{pool}'"),
                )
                .fix(enable)
            } else if v["peers"].as_array().is_none_or(|p| p.is_empty()) {
                check(
                    ID,
                    Status::Warn,
                    format!("pool '{pool}' has mirroring mode '{mode}' but no peer cluster"),
                )
                .fix("Exchange a bootstrap token with the DR cluster, see docs/DR.md.")
            } else {
                check(
                    ID,
                    Status::Ok,
                    format!("pool '{pool}' is mirrored (mode '{mode}')"),
                )
            }
        }
    }
}

fn object_store_check(
    namespace: &str,
    stores: &Result<Vec<RookCrStatus>, String>,
    classes: &Result<Vec<StorageClassInfo>, String>,
) -> Check {
    const ID: &str = "object_store";
    let create =
        "Create a CephObjectStore (Rook) and its bucket StorageClass; buckets fail without them.";
    let stores = match stores {
        Ok(s) => s,
        Err(e) => {
            return check(
                ID,
                Status::Warn,
                format!("could not list CephObjectStores in '{namespace}': {e}"),
            )
            .fix("Check that Rook is installed, ATLAS_ROOK_NAMESPACE is right and the gateway may list cephobjectstores.")
        }
    };
    if stores.is_empty() {
        return check(
            ID,
            Status::Fail,
            format!("there is no object store in namespace '{namespace}'"),
        )
        .fix(create);
    }
    if !stores
        .iter()
        .any(|s| matches!(s.phase.as_deref(), Some("Ready" | "Connected")))
    {
        return check(ID, Status::Warn, "no CephObjectStore is Ready yet")
            .fix("Inspect `kubectl describe cephobjectstore` and the Rook operator log.");
    }
    match classes {
        Ok(list) if !list.iter().any(|c| c.name == BUCKET_STORAGE_CLASS) => check(
            ID,
            Status::Fail,
            format!("bucket StorageClass '{BUCKET_STORAGE_CLASS}' does not exist"),
        )
        .fix(create),
        Ok(_) => check(ID, Status::Ok, "an object store is Ready"),
        Err(e) => check(
            ID,
            Status::Warn,
            format!("an object store is Ready but StorageClasses could not be listed: {e}"),
        ),
    }
}

fn storage_class_check(classes: &Result<Vec<StorageClassInfo>, String>) -> Check {
    const ID: &str = "storage_classes";
    let block = atlas_policy::DEFAULT_BLOCK_SC;
    let file = atlas_policy::DEFAULT_FILE_SC;
    let list = match classes {
        Ok(l) => l,
        Err(e) => {
            return check(
                ID,
                Status::Warn,
                format!("could not list StorageClasses: {e}"),
            )
            .fix("Check the gateway's ClusterRole allows listing storageclasses.")
        }
    };
    let has = |name: &str| list.iter().any(|c| c.name == name);
    let fix = "Install Ceph CSI and create the StorageClasses (see deploy/rook-ceph-lab/).";
    match (has(block), has(file)) {
        (true, true) => check(ID, Status::Ok, format!("'{block}' and '{file}' exist")),
        (true, false) => check(
            ID,
            Status::Warn,
            format!("StorageClass '{file}' is missing; shared (RWX) volumes will fail"),
        )
        .fix(fix),
        (false, _) => check(
            ID,
            Status::Fail,
            format!(
                "StorageClass '{block}' is missing; volumes without an explicit class will fail"
            ),
        )
        .fix(fix),
    }
}

fn snapshot_class_check(classes: &Result<Vec<String>, String>) -> Check {
    const ID: &str = "volume_snapshot_classes";
    let fix = format!(
        "Install the CSI snapshot CRDs and snapshot-controller, then create VolumeSnapshotClass '{RBD_SNAPSHOT_CLASS}'."
    );
    match classes {
        Err(e) => check(
            ID,
            Status::Fail,
            format!("could not list VolumeSnapshotClasses: {e}"),
        )
        .fix(fix),
        Ok(l) if l.iter().any(|n| n == RBD_SNAPSHOT_CLASS) => {
            check(ID, Status::Ok, format!("'{RBD_SNAPSHOT_CLASS}' exists"))
        }
        Ok(_) => check(
            ID,
            Status::Fail,
            format!("VolumeSnapshotClass '{RBD_SNAPSHOT_CLASS}' is missing; snapshots and backups will fail"),
        )
        .fix(fix),
    }
}

async fn ceph_checks(s: &AppState) -> Vec<Check> {
    let pool = default_rbd_pool();
    // Not `driver_for`: another backend's pools say nothing about Ceph.
    let Some(driver) = s.drivers.get(CEPH_BACKEND_ID) else {
        return ["default_rbd_pool", "rbd_mirroring"]
            .map(|id| check(id, Status::Skip, "no Ceph driver is registered"))
            .into();
    };
    let pools = bounded(driver.list_pools()).await;
    let found = pools
        .as_ref()
        .is_ok_and(|l| l.iter().any(|p| p.name == pool));
    let info = if found {
        Some(bounded(driver.ceph_pool_mirror_info(&pool)).await)
    } else {
        None
    };
    let mut out = vec![pool_check(&pool, &pools), mirroring_check(&pool, info)];
    if s.config.ceph_driver_mode == CephDriverMode::Fake {
        for c in &mut out {
            c.reason.push_str(" (fake Ceph driver: fixture data)");
        }
    }
    out
}

async fn kubernetes_checks(s: &AppState) -> Vec<Check> {
    let Some(k8s) = &s.k8s else {
        return ["object_store", "storage_classes", "volume_snapshot_classes"]
            .map(|id| {
                check(
                    id,
                    Status::Warn,
                    "not checked: no Kubernetes cluster is attached",
                )
                .fix("Run the gateway in the cluster or set KUBECONFIG.")
            })
            .into();
    };
    let ns = &s.config.rook_namespace;
    let (stores, classes, snapshot_classes) = tokio::join!(
        bounded(k8s.list_ceph_object_stores(ns)),
        bounded(k8s.list_storage_classes()),
        bounded(k8s.list_volume_snapshot_classes()),
    );
    vec![
        object_store_check(ns, &stores, &classes),
        storage_class_check(&classes),
        snapshot_class_check(&snapshot_classes),
    ]
}

/// Where the control plane's own backups go, when they are turned on.
async fn state_backup_check() -> Check {
    const ID: &str = "state_backup";
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    if var("ATLAS_STATE_BACKUP_SECS").parse::<u64>().unwrap_or(0) == 0 {
        return check(ID, Status::Skip, "state backup is off");
    }
    let fix = "Point ATLAS_STATE_BACKUP_ENDPOINT / _BUCKET / _ACCESS_KEY / _SECRET_KEY at a reachable S3 object store.";
    let (endpoint, bucket) = (
        var("ATLAS_STATE_BACKUP_ENDPOINT"),
        var("ATLAS_STATE_BACKUP_BUCKET"),
    );
    if endpoint.is_empty() || bucket.is_empty() {
        return check(
            ID,
            Status::Fail,
            "state backup is on but has no endpoint or bucket",
        )
        .fix(fix);
    }
    let region = std::env::var("ATLAS_STATE_BACKUP_REGION").unwrap_or_else(|_| "us-east-1".into());
    let target = atlas_driver_rgw::S3Target::new(
        &endpoint,
        &region,
        &bucket,
        &var("ATLAS_STATE_BACKUP_ACCESS_KEY"),
        &var("ATLAS_STATE_BACKUP_SECRET_KEY"),
    );
    match target {
        Err(e) => check(
            ID,
            Status::Fail,
            format!("invalid state backup target: {e}"),
        )
        .fix(fix),
        Ok(s3) => match tokio::time::timeout(PROBE_TIMEOUT, s3.bucket_exists()).await {
            Ok(true) => check(ID, Status::Ok, "the state backup bucket is reachable"),
            _ => check(
                ID,
                Status::Warn,
                "the state backup bucket is missing or its endpoint is unreachable",
            )
            .fix(fix),
        },
    }
}

/// What [`production_checks`] looks at, gathered once so the rules can be tested without touching
/// the process environment.
#[derive(Debug, Default)]
struct ProductionInput {
    database_url: String,
    /// `PGSSLMODE`, used when the URL has no `sslmode`.
    pg_sslmode_env: Option<String>,
    auth_required: bool,
    jwt_previous_set: bool,
    bootstrap_token_set: bool,
    /// Backends that serve fixture data.
    fake_backends: Vec<&'static str>,
    https: bool,
    oidc: Option<OidcInput>,
    /// 0 when `ATLAS_REPLICA_COUNT` is not set.
    replicas: u32,
    rate_limit_rpm: u32,
    rate_limit_sync_secs: u64,
    login_limit_per_min: u32,
    job_poll_secs: u64,
    lab_authorization_server: bool,
    state_backup_on: bool,
    pg_dump_on_path: bool,
}

#[derive(Debug, Default)]
struct OidcInput {
    issuer_url: String,
    redirect_url: String,
    client_secret_set: bool,
    admin_group_set: bool,
    /// Discovery succeeded at startup, so SSO login is actually served.
    discovered: bool,
}

/// Passwords that are published in this repository's lab manifests or are common defaults.
const WELL_KNOWN_DB_PASSWORDS: [&str; 4] = ["atlas", "postgres", "password", "changeme"];

fn database_password(url: &str) -> Option<&str> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split('?').next()?;
    let (userinfo, _) = authority.rsplit_once('@')?;
    userinfo.split_once(':').map(|(_, password)| password)
}

/// `https` to a host that is not this machine.
fn is_remote_https(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit('@').next().unwrap_or("");
    let loopback = host.starts_with("localhost")
        || host.starts_with("127.")
        || host.starts_with("[::1]")
        || host.is_empty();
    !loopback
}

fn database_check(input: &ProductionInput) -> Check {
    const ID: &str = "production_database";
    if !atlas_inventory::is_postgres_url(&input.database_url) {
        return check(
            ID,
            Status::Fail,
            "the control-plane database is SQLite: one replica, one volume, no failover",
        )
        .fix("Point ATLAS_DATABASE_URL at an HA Postgres (Helm: database.kind=postgres), see docs/HA.md.");
    }
    if database_password(&input.database_url).is_some_and(|p| WELL_KNOWN_DB_PASSWORDS.contains(&p))
    {
        return check(
            ID,
            Status::Fail,
            "the Postgres password is a published or default value",
        )
        .fix("Give the Atlas database role its own random password.");
    }
    let mode =
        atlas_inventory::postgres_sslmode(&input.database_url, input.pg_sslmode_env.as_deref());
    match mode.as_deref() {
        Some("verify-ca" | "verify-full") => check(
            ID,
            Status::Ok,
            "Postgres over TLS with the server certificate verified; whether the server is highly available is not checked",
        ),
        Some("require") => check(
            ID,
            Status::Warn,
            "the Postgres connection is encrypted but the server certificate is not verified (sslmode=require)",
        )
        .fix("Use sslmode=verify-full in the database URL, with sslrootcert for a private CA (Helm: database.caSecretName)."),
        _ => check(
            ID,
            Status::Warn,
            "the Postgres connection is not required to use TLS, so it may be unencrypted and the server is not verified",
        )
        .fix("Add sslmode=verify-full to the database URL, with sslrootcert for a private CA (Helm: database.caSecretName)."),
    }
}

fn auth_check(input: &ProductionInput) -> Check {
    const ID: &str = "production_auth";
    if !input.auth_required {
        check(ID, Status::Fail, "authentication is off").fix(
            "Set ATLAS_AUTH_REQUIRED=1 with a strong ATLAS_JWT_SECRET and ATLAS_ADMIN_PASSWORD.",
        )
    } else if input.bootstrap_token_set {
        check(ID, Status::Fail, "a bootstrap admin token is still set")
            .fix("Mint real tokens, then remove ATLAS_BOOTSTRAP_ADMIN_TOKEN and restart.")
    } else if input.lab_authorization_server {
        check(
            ID,
            Status::Fail,
            "the lab OAuth authorization server is on; it approves requests without a login",
        )
        .fix("Unset ATLAS_MCP_AS_ENABLE and use your identity provider.")
    } else if input.jwt_previous_set {
        check(ID, Status::Warn, "a previous JWT secret is still accepted")
            .fix("Unset ATLAS_JWT_SECRET_PREVIOUS once the old tokens have expired.")
    } else {
        check(ID, Status::Ok, "authentication is on")
    }
}

fn driver_check(input: &ProductionInput) -> Check {
    const ID: &str = "production_drivers";
    if input.fake_backends.is_empty() {
        return check(ID, Status::Ok, "no backend uses a fake driver");
    }
    check(
        ID,
        Status::Fail,
        format!(
            "fake drivers report fixture data, not your storage: {}",
            input.fake_backends.join(", ")
        ),
    )
    .fix("Set each listed backend's driver mode to real (Ceph: Helm ceph.enabled=true) or disable it.")
}

fn https_check(input: &ProductionInput) -> Check {
    const ID: &str = "production_https";
    if input.https {
        check(ID, Status::Ok, "the gateway has an HTTPS listener")
    } else {
        check(ID, Status::Warn, "the gateway has no HTTPS listener")
            .fix("Set ATLAS_HTTPS_ADDR, ATLAS_TLS_CERT and ATLAS_TLS_KEY, or make sure TLS is terminated in front of it.")
    }
}

fn oidc_check(input: &ProductionInput) -> Check {
    const ID: &str = "production_oidc";
    let Some(oidc) = &input.oidc else {
        return check(
            ID,
            Status::Warn,
            "no identity provider: only local console accounts",
        )
        .fix("Set ATLAS_OIDC_ISSUER_URL, _CLIENT_ID, _CLIENT_SECRET and _REDIRECT_URL (Helm: oidc.*).");
    };
    if !is_remote_https(&oidc.issuer_url) || !is_remote_https(&oidc.redirect_url) {
        return check(
            ID,
            Status::Fail,
            "the OIDC issuer and redirect URL must both be https and not a loopback host",
        )
        .fix("Use your identity provider's https issuer and the gateway's https callback URL.");
    }
    if !oidc.client_secret_set {
        return check(ID, Status::Fail, "the OIDC client secret is empty")
            .fix("Put the client secret in a Secret (Helm: oidc.clientSecretName).");
    }
    if !oidc.discovered {
        return check(
            ID,
            Status::Fail,
            "OIDC discovery failed at startup, so SSO login is not served by this replica",
        )
        .fix("Check the issuer URL and that the pod can reach it, then restart.");
    }
    if !oidc.admin_group_set {
        return check(
            ID,
            Status::Warn,
            "no admin group is mapped, so nobody can be an admin through SSO",
        )
        .fix("Set ATLAS_OIDC_ADMIN_GROUP (Helm: oidc.adminGroup).");
    }
    check(ID, Status::Ok, "OIDC is configured")
}

fn limits_check(input: &ProductionInput) -> Check {
    const ID: &str = "production_limits";
    let mut off = Vec::new();
    if input.rate_limit_rpm == 0 {
        off.push("the request rate limit is off (ATLAS_RATE_LIMIT_RPM)");
    }
    if input.login_limit_per_min == 0 {
        off.push("the sign-in rate limit is off (ATLAS_LOGIN_RATE_LIMIT_PER_MIN)");
    }
    if input.replicas > 1 && input.rate_limit_sync_secs == 0 {
        off.push("rate limits are counted per replica (ATLAS_RATE_LIMIT_SYNC_SECS=0)");
    }
    if input.job_poll_secs == 0 {
        off.push("the job poller is off, so queued jobs can be lost (ATLAS_JOB_POLL_SECS=0)");
    }
    if off.is_empty() {
        check(ID, Status::Ok, "rate limits and the job poller are on")
    } else {
        check(ID, Status::Warn, off.join("; "))
            .fix("Restore the defaults, see docs/CONFIGURATION.md.")
    }
}

fn backup_check(input: &ProductionInput) -> Check {
    const ID: &str = "production_backup";
    let postgres = atlas_inventory::is_postgres_url(&input.database_url);
    if input.state_backup_on && postgres && !input.pg_dump_on_path {
        check(
            ID,
            Status::Fail,
            "state backup is on but pg_dump is not on PATH, so every backup will fail",
        )
        .fix("Turn state backup off and back up Postgres itself, or use an image that has pg_dump.")
    } else if !input.state_backup_on {
        check(
            ID,
            Status::Warn,
            "Atlas's own state backup is off; whether the database is backed up is not checked",
        )
        .fix("Configure and restore-test backups on the database, see docs/DAY2.md.")
    } else {
        check(ID, Status::Ok, "state backup is on")
    }
}

fn production_checks(input: &ProductionInput) -> Vec<Check> {
    vec![
        database_check(input),
        auth_check(input),
        driver_check(input),
        https_check(input),
        oidc_check(input),
        limits_check(input),
        backup_check(input),
    ]
}

fn env_value(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn env_number<T: std::str::FromStr>(name: &str, default: T) -> T {
    env_value(name)
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn env_on(name: &str) -> bool {
    env_value(name).is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"))
}

fn production_input(s: &AppState) -> ProductionInput {
    let c = &s.config;
    let mut fake_backends = Vec::new();
    if c.ceph_driver_mode == CephDriverMode::Fake {
        fake_backends.push("ceph");
    }
    for (name, enabled, mode) in [
        ("nfs", c.nfs_enable, c.nfs_driver_mode),
        ("zfs", c.zfs_enable, c.zfs_driver_mode),
        ("san", c.san_enable, c.san_driver_mode),
        ("cloudblock", c.cloudblock_enable, c.cloudblock_driver_mode),
    ] {
        if enabled && mode == DriverMode::Fake {
            fake_backends.push(name);
        }
    }
    for (name, enable, mode) in [
        ("native", "ATLAS_NATIVE_ENABLE", "ATLAS_NATIVE_DRIVER_MODE"),
        ("weka", "ATLAS_WEKA_ENABLE", "ATLAS_WEKA_DRIVER_MODE"),
    ] {
        let mode = DriverMode::from_env_str(&env_value(mode).unwrap_or_default());
        if env_on(enable) && mode == DriverMode::Fake {
            fake_backends.push(name);
        }
    }
    let pg_dump_on_path = std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("pg_dump").is_file()));
    ProductionInput {
        database_url: c.database_url.clone(),
        pg_sslmode_env: env_value("PGSSLMODE"),
        auth_required: c.auth_required,
        jwt_previous_set: c.jwt_secret_previous.is_some(),
        bootstrap_token_set: c.bootstrap_admin_token.is_some(),
        fake_backends,
        https: c.https_addr.is_some() && c.tls_cert_path.is_some() && c.tls_key_path.is_some(),
        oidc: c.oidc.as_ref().map(|o| OidcInput {
            issuer_url: o.issuer_url.clone(),
            redirect_url: o.redirect_url.clone(),
            client_secret_set: !o.client_secret.is_empty(),
            admin_group_set: !o.admin_groups.is_empty(),
            discovered: s.oidc.is_some(),
        }),
        replicas: env_number("ATLAS_REPLICA_COUNT", 0),
        rate_limit_rpm: env_number("ATLAS_RATE_LIMIT_RPM", 0),
        rate_limit_sync_secs: env_number("ATLAS_RATE_LIMIT_SYNC_SECS", 2),
        login_limit_per_min: env_number(
            "ATLAS_LOGIN_RATE_LIMIT_PER_MIN",
            crate::login_guard::DEFAULT_PER_MIN,
        ),
        job_poll_secs: c.job_poll_secs,
        lab_authorization_server: env_on("ATLAS_MCP_AS_ENABLE"),
        state_backup_on: env_number::<u64>("ATLAS_STATE_BACKUP_SECS", 0) > 0,
        pg_dump_on_path,
    }
}

/// The production rules apply only to an install that declares itself one; labs would otherwise
/// fail them by design.
fn production_profile_checks(s: &AppState) -> Vec<Check> {
    if env_value("ATLAS_DEPLOYMENT_PROFILE").is_some_and(|v| v.trim() == "production") {
        production_checks(&production_input(s))
    } else {
        vec![check(
            "production_settings",
            Status::Skip,
            "not checked: ATLAS_DEPLOYMENT_PROFILE is not 'production'",
        )]
    }
}

/// Run every check. Probes live backends, so only platform operators may trigger it over HTTP.
pub async fn run_checks(s: &AppState) -> Vec<Check> {
    let (mut checks, kubernetes, backup) =
        tokio::join!(ceph_checks(s), kubernetes_checks(s), state_backup_check());
    checks.extend(kubernetes);
    checks.push(backup);
    checks.extend(production_profile_checks(s));
    checks
}

/// Count of checks per status.
pub fn summarize(checks: &[Check]) -> Value {
    let n = |status: Status| checks.iter().filter(|c| c.status == status).count();
    json!({
        "ok": n(Status::Ok),
        "warn": n(Status::Warn),
        "fail": n(Status::Fail),
        "skip": n(Status::Skip),
    })
}

/// Log the check results once, off the startup path: nothing here delays or fails startup.
pub fn spawn_startup_log(s: AppState) {
    tokio::spawn(async move {
        let checks = run_checks(&s).await;
        for c in &checks {
            if matches!(c.status, Status::Warn | Status::Fail) {
                tracing::warn!(
                    check = c.id,
                    status = ?c.status,
                    fix = c.fix.as_deref().unwrap_or(""),
                    "install check: {}",
                    c.reason
                );
            }
        }
        tracing::info!(summary = %summarize(&checks), "install checks done (see atlasctl doctor)");
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn class(name: &str) -> StorageClassInfo {
        StorageClassInfo {
            name: name.into(),
            provisioner: "rook-ceph.rbd.csi.ceph.com".into(),
            reclaim_policy: None,
            volume_binding_mode: None,
            allow_volume_expansion: None,
            is_ceph: true,
            backend_type: None,
            labels: Default::default(),
        }
    }

    #[test]
    fn a_missing_default_pool_fails_with_a_fix() {
        let c = pool_check("rbd-nvme-prod", &Ok(Vec::new()));
        assert_eq!(c.status, Status::Fail);
        assert!(c.fix.unwrap().contains("ATLAS_CEPH_DEFAULT_RBD_POOL"));
    }

    #[test]
    fn mirroring_reports_disabled_peerless_and_healthy() {
        let status = |v: Value| mirroring_check("p", Some(Ok(v))).status;
        assert_eq!(status(json!({ "mode": "disabled" })), Status::Warn);
        assert_eq!(
            status(json!({ "mode": "image", "peers": [] })),
            Status::Warn
        );
        assert_eq!(
            status(json!({ "mode": "image", "peers": [{}] })),
            Status::Ok
        );
        assert_eq!(mirroring_check("p", None).status, Status::Skip);
    }

    #[test]
    fn an_object_store_needs_a_ready_store_and_its_bucket_class() {
        let ready = Ok(vec![RookCrStatus {
            name: "s".into(),
            phase: Some("Ready".into()),
        }]);
        let none = Ok(Vec::new());
        let with = Ok(vec![class(BUCKET_STORAGE_CLASS)]);
        let without = Ok(Vec::new());
        assert_eq!(object_store_check("ns", &none, &with).status, Status::Fail);
        assert_eq!(
            object_store_check("ns", &ready, &without).status,
            Status::Fail
        );
        assert_eq!(object_store_check("ns", &ready, &with).status, Status::Ok);
    }

    #[test]
    fn missing_classes_are_reported() {
        let block = Ok(vec![class(atlas_policy::DEFAULT_BLOCK_SC)]);
        assert_eq!(storage_class_check(&block).status, Status::Warn);
        assert_eq!(storage_class_check(&Ok(Vec::new())).status, Status::Fail);
        assert_eq!(snapshot_class_check(&Ok(Vec::new())).status, Status::Fail);
        assert_eq!(
            snapshot_class_check(&Ok(vec![RBD_SNAPSHOT_CLASS.into()])).status,
            Status::Ok
        );
    }

    fn production() -> ProductionInput {
        ProductionInput {
            database_url: "postgres://atlas:k3Jd9fQ2@db:5432/atlas".into(),
            auth_required: true,
            https: true,
            oidc: Some(OidcInput {
                issuer_url: "https://idp.example.com/realms/atlas".into(),
                redirect_url: "https://atlas.example.com/api/atlas/v1/auth/oidc/callback".into(),
                client_secret_set: true,
                admin_group_set: true,
                discovered: true,
            }),
            replicas: 1,
            rate_limit_rpm: 600,
            rate_limit_sync_secs: 2,
            login_limit_per_min: 10,
            job_poll_secs: 2,
            state_backup_on: true,
            pg_dump_on_path: true,
            ..Default::default()
        }
    }

    fn of(input: &ProductionInput, id: &str) -> Status {
        production_checks(input)
            .into_iter()
            .find(|c| c.id == id)
            .unwrap()
            .status
    }

    #[test]
    fn a_good_production_setup_has_no_failures() {
        // The database stays a warning: the URL does not require TLS.
        for c in production_checks(&production()) {
            let expected = if c.id == "production_database" {
                Status::Warn
            } else {
                Status::Ok
            };
            assert_eq!(c.status, expected, "{}: {}", c.id, c.reason);
        }
    }

    #[test]
    fn unsafe_production_settings_fail() {
        let mut p = production();
        p.database_url = "sqlite://atlas.db".into();
        assert_eq!(of(&p, "production_database"), Status::Fail);
        p.database_url = "postgres://atlas:atlas@db/atlas".into();
        assert_eq!(of(&p, "production_database"), Status::Fail);

        let mut p = production();
        p.auth_required = false;
        assert_eq!(of(&p, "production_auth"), Status::Fail);
        let mut p = production();
        p.bootstrap_token_set = true;
        assert_eq!(of(&p, "production_auth"), Status::Fail);
        let mut p = production();
        p.lab_authorization_server = true;
        assert_eq!(of(&p, "production_auth"), Status::Fail);

        let mut p = production();
        p.database_url = "postgres://atlas:k3Jd9fQ2@db/atlas?sslmode=require".into();
        assert_eq!(of(&p, "production_database"), Status::Warn);
        p.pg_sslmode_env = Some("verify-full".into());
        assert_eq!(of(&p, "production_database"), Status::Warn, "the URL wins");
        p.database_url = "postgres://atlas:k3Jd9fQ2@db/atlas".into();
        assert_eq!(of(&p, "production_database"), Status::Ok);
        p.database_url.push_str("?sslmode=VERIFY-FULL");
        p.pg_sslmode_env = None;
        assert_eq!(of(&p, "production_database"), Status::Ok);

        let mut p = production();
        p.fake_backends = vec!["ceph"];
        assert_eq!(of(&p, "production_drivers"), Status::Fail);

        let mut p = production();
        p.pg_dump_on_path = false;
        assert_eq!(of(&p, "production_backup"), Status::Fail);
    }

    #[test]
    fn oidc_must_be_remote_https() {
        for url in [
            "http://idp.example.com",
            "https://localhost:5556/dex",
            "https://127.0.0.1/dex",
            "https://[::1]/dex",
        ] {
            let mut p = production();
            p.oidc.as_mut().unwrap().issuer_url = url.into();
            assert_eq!(of(&p, "production_oidc"), Status::Fail, "{url}");
        }
        let mut p = production();
        p.oidc.as_mut().unwrap().discovered = false;
        assert_eq!(of(&p, "production_oidc"), Status::Fail);
        let mut p = production();
        p.replicas = 3;
        assert_eq!(of(&p, "production_oidc"), Status::Ok);
    }

    #[test]
    fn check_text_never_carries_the_database_password() {
        for c in production_checks(&production()) {
            assert!(!format!("{c:?}").contains("k3Jd9fQ2"), "{}", c.id);
        }
    }
}
