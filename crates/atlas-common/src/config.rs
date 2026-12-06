// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Environment-driven configuration with secret redaction (mirrors the ragnarok/machina pattern).

use std::fmt;

const DEV_JWT_DEFAULT: &str = "atlas-dev-jwt-secret-change-me-please-32b";
const MIN_JWT_SECRET_LEN: usize = 32;
const MIN_ADMIN_PASSWORD_LEN: usize = 12;
/// A JWT secret needs at least this many different bytes. Any random secret of the required
/// length (base64, hex, a passphrase) has far more; `aaaa...` or `abababab...` do not.
const MIN_JWT_SECRET_DISTINCT: usize = 6;
/// How the values in `deploy/k8s/atlas-auth-secret.example.yaml` start. They are published, so a
/// Secret applied without editing them protects nothing.
const PLACEHOLDER_PREFIX: &str = "REPLACE-WITH";

/// Whether a JWT signing or verification secret is the shipped dev value, an example placeholder or
/// too short to be safe. Anyone who can guess it can forge tokens.
fn is_weak_jwt_secret(secret: &str) -> bool {
    secret == DEV_JWT_DEFAULT
        || secret.starts_with(PLACEHOLDER_PREFIX)
        || secret.len() < MIN_JWT_SECRET_LEN
        || secret
            .bytes()
            .collect::<std::collections::HashSet<u8>>()
            .len()
            < MIN_JWT_SECRET_DISTINCT
}

/// Whether a listen address is reachable from this host only. It must be written as an IP address
/// and port, as the listeners require.
fn is_loopback_listener(addr: &str) -> bool {
    addr.parse::<std::net::SocketAddr>()
        .is_ok_and(|a| a.ip().to_canonical().is_loopback())
}

/// A boolean setting: `1`/`true`/`yes`/`on` or `0`/`false`/`no`/`off`, in any case, surrounding
/// whitespace ignored. An empty value is off. `None` for anything else.
pub fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "" | "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// A switch that turns a protection on (authentication, no plain HTTP). Unset is off. A value that
/// is not a recognised boolean turns the protection **on**, with a warning: a typo must never
/// leave it silently off.
pub fn protective_flag(name: &str, value: Option<&str>) -> bool {
    let value = value.unwrap_or_default();
    parse_bool(value).unwrap_or_else(|| {
        // Printed, not traced: the configuration is read before tracing is set up in some binaries.
        eprintln!("warning: {name}={value:?} is not a boolean (1/0, true/false, yes/no, on/off); treating it as ON");
        true
    })
}

/// Which Ceph driver implementation the gateway wires up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CephDriverMode {
    /// Shell out to `ceph`/`rbd` against a real cluster.
    Real,
    /// Serve canned fixtures (local dev / tests without a Ceph cluster).
    Fake,
}

impl CephDriverMode {
    pub fn from_env_str(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "real" => CephDriverMode::Real,
            _ => CephDriverMode::Fake,
        }
    }
}

/// Which NFS/ZFS/SAN/cloud-block driver implementation the gateway wires up — same `Real`/`Fake`
/// shape as `CephDriverMode`, shared across these backends since none of them has anything
/// Ceph-specific about the choice (kept as a separate type from `CephDriverMode` since the two
/// aren't interchangeable — a `CephDriverMode` accidentally passed where one of these modes was
/// meant wouldn't be a compile error otherwise).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverMode {
    /// Shell out to real commands (`showmount`/`df` for NFS, `zpool`/`zfs` for ZFS, `iscsiadm`
    /// for SAN, `aws ec2 describe-volumes` for cloud block) against a real, reachable target.
    /// Errors (unreachable, command missing, provider not implemented) surface as real errors —
    /// never a fabricated fallback value.
    Real,
    /// Serve canned fixtures (local dev / tests without real NFS/ZFS/SAN/cloud infra) — the
    /// historical MVP behavior, still the default so existing deployments/demos are unaffected.
    Fake,
}

impl DriverMode {
    pub fn from_env_str(s: &str) -> Self {
        match s.trim().to_lowercase().as_str() {
            "real" => DriverMode::Real,
            _ => DriverMode::Fake,
        }
    }
}

/// OIDC/SSO login configuration. Only built when `ATLAS_OIDC_ISSUER_URL`, `_CLIENT_ID`, and
/// `_REDIRECT_URL` are all set — absence disables the feature entirely (no route exposed, no
/// "Sign in with SSO" button), mirroring how `ceph_prometheus_url`/`alert_webhook_url` auto-gate.
/// A successful OIDC login mints the same Atlas-issued HS256 JWT `POST /auth/login` does — OIDC is
/// only ever a second way to *obtain* a token, never a parallel validation path, so
/// `auth_middleware`/`require_role`/token revocation are all untouched.
#[derive(Clone)]
pub struct OidcConfig {
    pub issuer_url: String,
    pub client_id: String,
    pub client_secret: String,
    pub redirect_url: String,
    /// OIDC group names (from the `groups` claim) that map to the `admin` role.
    pub admin_groups: Vec<String>,
    /// OIDC group names that map to the `operator` role. Anything matching neither list, or a
    /// token with no `groups` claim at all, gets `viewer` (least privilege by default).
    pub operator_groups: Vec<String>,
    /// Name of the ID-token claim carrying the caller's tenant id (e.g. `"tenant"` or
    /// `"department"` — configurable since enterprise IdPs vary in what they call it). A token
    /// missing this claim, or an unset `ATLAS_OIDC_TENANT_CLAIM`, resolves to the `"global"`
    /// tenant so existing single-tenant deployments keep working unchanged.
    pub tenant_claim: Option<String>,
}

impl fmt::Debug for OidcConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OidcConfig")
            .field("issuer_url", &self.issuer_url)
            .field("client_id", &self.client_id)
            .field("client_secret", &"<redacted>")
            .field("redirect_url", &self.redirect_url)
            .field("admin_groups", &self.admin_groups)
            .field("operator_groups", &self.operator_groups)
            .field("tenant_claim", &self.tenant_claim)
            .finish()
    }
}

#[derive(Clone)]
pub struct Config {
    pub bind_addr: String,
    /// gRPC listen address (empty disables the gRPC edge).
    pub grpc_addr: String,
    pub database_url: String,
    pub ceph_driver_mode: CephDriverMode,
    /// Optional explicit kubeconfig path for the live k8s driver (empty = default resolution).
    pub kubeconfig_path: Option<String>,
    pub jwt_secret: String,
    /// Previous JWT secret, still accepted for *validating* tokens (never for minting new ones)
    /// during a rotation window — set this to the outgoing `ATLAS_JWT_SECRET` value when rotating
    /// to a new one, so already-issued tokens keep working until they naturally expire instead of
    /// every session being force-logged-out the moment the secret changes. Remove once confident
    /// no outstanding token still uses it (bounded by each token's own TTL, capped at 90 days).
    pub jwt_secret_previous: Option<String>,
    /// When true, protected REST routes AND the gRPC edge require a valid JWT; false (dev) = open.
    pub auth_required: bool,
    /// Optional one-shot bootstrap admin bearer (raw string, not a JWT). Accepted only when
    /// `auth_required` so a fresh deploy can mint real service-account tokens, then unset this.
    pub bootstrap_admin_token: Option<String>,
    /// Console operator username for `POST /auth/login` (default `admin`).
    pub admin_username: String,
    /// Console operator password for `POST /auth/login` (`ATLAS_ADMIN_PASSWORD`). There is no
    /// built-in value: empty when unset. Required when authentication is on. With authentication
    /// off (loopback listeners only) an empty value lets the console sign in with any password.
    pub admin_password: String,
    /// Monitor loop interval in seconds (0 disables the monitor/alerts worker).
    pub monitor_interval_secs: u64,
    /// Ceph mgr Prometheus `/metrics` URL to scrape (None disables metric collection).
    pub ceph_prometheus_url: Option<String>,
    /// Optional webhook URL (Slack-compatible JSON) notified when an alert fires/resolves.
    pub alert_webhook_url: Option<String>,
    /// Default backups to retain per volume (0 = unlimited); overridable per request.
    pub backup_keep: i64,
    /// Default max backup age in seconds (0 = no age limit); overridable per request.
    pub backup_max_age_secs: i64,
    /// Public RGW endpoint (`http://host:port`) used to sign presigned download URLs so they are
    /// reachable off-cluster. When None, the bucket's in-cluster endpoint is used.
    pub rgw_public_endpoint: Option<String>,
    /// How often (seconds) the protection-schedule worker checks for due snapshot schedules
    /// (0 disables it).
    pub snapshot_tick_secs: u64,
    /// How often (seconds) the DataBridge reconciler advances migration pipelines / CDC lag
    /// (0 disables it).
    pub databridge_reconcile_secs: u64,
    /// How often (seconds) the job engine polls SQLite for due `queued`/`pending` work. The
    /// in-memory channel is a fast wake-up; the DB poller is the durable source of truth
    /// (survives channel loss, honors `next_attempt_at`). `0` disables the poller (tests).
    pub job_poll_secs: u64,
    /// Reclaim `running` jobs whose `locked_at`/`updated_at` is older than this many seconds
    /// (stale mid-flight after a hard kill that never ran boot recovery). `0` disables reclaim.
    pub job_stale_secs: u64,
    /// Optional HTTPS listen address (empty disables TLS). Served alongside the plain HTTP
    /// listener unless `disable_http` is also set.
    pub https_addr: Option<String>,
    /// PEM cert/key paths for HTTPS (both required unless `tls_self_signed`).
    pub tls_cert_path: Option<String>,
    pub tls_key_path: Option<String>,
    /// Generate a self-signed cert at startup when no cert/key is provided (lab convenience).
    pub tls_self_signed: bool,
    /// Skip binding the plain HTTP listener entirely, so TLS can't be bypassed by hitting the
    /// HTTP port directly. Only takes effect when HTTPS is actually configured —
    /// `validate_for_start()` refuses to boot with this set but no working HTTPS listener, since
    /// that would mean no REST listener at all.
    pub disable_http: bool,
    /// Register a second NFS backend (demonstrates the pluggable-driver architecture).
    pub nfs_enable: bool,
    /// NFS server host for the NFS backend (defaults to a demo host when enabled without one).
    pub nfs_server: Option<String>,
    /// Comma-separated NFS export paths (defaults to demo exports when enabled without any).
    pub nfs_exports: Vec<String>,
    /// `Fake` (default) serves canned fixtures; `Real` shells out to `showmount`/`df` against
    /// `nfs_server`. See `DriverMode`.
    pub nfs_driver_mode: DriverMode,
    /// Register a third ZFS backend (demonstrates the pluggable-driver architecture scaling).
    pub zfs_enable: bool,
    /// ZFS host for the ZFS backend (defaults to a demo host when enabled without one).
    pub zfs_host: Option<String>,
    /// Comma-separated zpool names (defaults to demo zpools when enabled without any).
    pub zfs_pools: Vec<String>,
    /// `Fake` (default) serves canned fixtures; `Real` shells out to local `zpool`/`zfs` commands
    /// (assumes the gateway runs on/near the ZFS host — no remote/SSH support). See `DriverMode`.
    pub zfs_driver_mode: DriverMode,
    /// Register a SAN (iSCSI) backend. The portal is one pool (`kind = san_portal`); targets are
    /// block LUNs.
    pub san_enable: bool,
    /// iSCSI portal (`host` or `host:port`). Defaults to a demo portal when enabled without one.
    pub san_server: Option<String>,
    /// Comma-separated LUN/target paths (the IQNs `iscsiadm` prints). Defaults to demo targets
    /// when enabled without any.
    pub san_targets: Vec<String>,
    /// `Fake` (default) serves canned fixtures; `Real` shells out to `iscsiadm -m discovery`.
    /// See `DriverMode`.
    pub san_driver_mode: DriverMode,
    /// Register a cloud-block backend (AWS EBS in real mode; GCP and Azure are not implemented).
    pub cloudblock_enable: bool,
    /// Provider id in the driver `server` field: `aws`, `gcp`, or `azure`.
    pub cloudblock_server: Option<String>,
    /// Comma-separated cloud volume ids. Defaults to demo ids when enabled without any.
    pub cloudblock_targets: Vec<String>,
    /// `Fake` (default) invents the configured volumes; `Real` shells out to
    /// `aws ec2 describe-volumes` for `aws` and returns `NotImplemented` for `gcp`/`azure`.
    pub cloudblock_driver_mode: DriverMode,
    /// OIDC/SSO login (`None` = feature disabled — no unauthenticated OIDC routes are mounted).
    pub oidc: Option<OidcConfig>,
    /// Kubernetes namespace the Rook operator/CephCluster runs in — used when reading Rook's own
    /// `ceph.rook.io/v1` CRs (CephCluster/CephBlockPool/CephFilesystem/CephObjectStore) as a
    /// second, precise source of truth alongside the `ceph`/`rbd` CLI path.
    pub rook_namespace: String,
    /// Name of the `CephCluster` CR within `rook_namespace` (the lab always names it `rook-ceph`).
    pub rook_cluster_name: String,
    /// True only once an operator has personally run the live two-site `rbd mirror` drill
    /// documented in `docs/DR.md`'s "Live two-site checklist" against THIS deployment's real
    /// Ceph cluster and a real peer — never set generically. A hard-coded blanket claim here
    /// would be dishonest for any deployment that hasn't actually done the drill, so it's a
    /// per-deployment config toggle instead. Read by `GET /dr/status`'s `dataplane_verified`
    /// field; defaults to `false` (control-plane-only, matching every deployment until proven
    /// otherwise).
    pub dr_dataplane_verified: bool,
}

fn oidc_from_env() -> Option<OidcConfig> {
    let issuer_url = std::env::var("ATLAS_OIDC_ISSUER_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())?;
    let client_id = std::env::var("ATLAS_OIDC_CLIENT_ID")
        .ok()
        .filter(|s| !s.trim().is_empty())?;
    let redirect_url = std::env::var("ATLAS_OIDC_REDIRECT_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())?;
    let client_secret = std::env::var("ATLAS_OIDC_CLIENT_SECRET").unwrap_or_default();
    let mapping = IdentityMapping::from_env();
    Some(OidcConfig {
        issuer_url,
        client_id,
        client_secret,
        redirect_url,
        admin_groups: mapping.admin_groups,
        operator_groups: mapping.operator_groups,
        tenant_claim: mapping.tenant_claim,
    })
}

/// How an identity provider's claims map to an Atlas role and tenant: the `groups` claim against
/// `ATLAS_OIDC_ADMIN_GROUP` / `ATLAS_OIDC_OPERATOR_GROUP` (comma-separated), and the claim named by
/// `ATLAS_OIDC_TENANT_CLAIM`. Shared by the console SSO login and the IdP access tokens accepted on
/// `/mcp` (`ATLAS_MCP_IDP_ISSUER`), so both resolve a person to the same role. Read independently of
/// the rest of the OIDC login settings, which MCP token validation does not need.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IdentityMapping {
    pub admin_groups: Vec<String>,
    pub operator_groups: Vec<String>,
    pub tenant_claim: Option<String>,
}

impl IdentityMapping {
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    /// [`Self::from_env`] over an arbitrary variable lookup (tests pass a map instead of mutating
    /// the process environment).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let split_csv = |var: &str| -> Vec<String> {
            get(var)
                .map(|s| {
                    s.split(',')
                        .map(|x| x.trim().to_string())
                        .filter(|x| !x.is_empty())
                        .collect()
                })
                .unwrap_or_default()
        };
        Self {
            admin_groups: split_csv("ATLAS_OIDC_ADMIN_GROUP"),
            operator_groups: split_csv("ATLAS_OIDC_OPERATOR_GROUP"),
            tenant_claim: get("ATLAS_OIDC_TENANT_CLAIM").filter(|s| !s.trim().is_empty()),
        }
    }
}

impl Config {
    /// Load from environment. Calls `dotenvy::dotenv()` first so a local `.env` is honored.
    pub fn from_env() -> Self {
        let _ = dotenvy::dotenv();
        let ceph_driver_mode = CephDriverMode::from_env_str(
            &std::env::var("ATLAS_CEPH_DRIVER_MODE").unwrap_or_else(|_| "fake".into()),
        );
        let kubeconfig_path = std::env::var("ATLAS_KUBECONFIG")
            .ok()
            .filter(|s| !s.trim().is_empty());
        // `var_os` + lossy: a value that is not UTF-8 is unrecognised (so ON), not unset.
        let protective = |name: &str| {
            protective_flag(
                name,
                std::env::var_os(name)
                    .map(|v| v.to_string_lossy().into_owned())
                    .as_deref(),
            )
        };
        let auth_required = protective("ATLAS_AUTH_REQUIRED");
        Self {
            bind_addr: std::env::var("ATLAS_BIND_ADDR").unwrap_or_else(|_| "127.0.0.1:5110".into()),
            grpc_addr: std::env::var("ATLAS_GRPC_ADDR").unwrap_or_else(|_| "127.0.0.1:5111".into()),
            database_url: std::env::var("ATLAS_DATABASE_URL")
                .unwrap_or_else(|_| "sqlite://atlas.db?mode=rwc".into()),
            ceph_driver_mode,
            kubeconfig_path,
            jwt_secret: std::env::var("ATLAS_JWT_SECRET")
                .unwrap_or_else(|_| DEV_JWT_DEFAULT.into()),
            jwt_secret_previous: std::env::var("ATLAS_JWT_SECRET_PREVIOUS")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            auth_required,
            bootstrap_admin_token: std::env::var("ATLAS_BOOTSTRAP_ADMIN_TOKEN")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            admin_username: std::env::var("ATLAS_ADMIN_USERNAME")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "admin".into()),
            admin_password: std::env::var("ATLAS_ADMIN_PASSWORD").unwrap_or_default(),
            monitor_interval_secs: std::env::var("ATLAS_MONITOR_INTERVAL_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(60),
            ceph_prometheus_url: std::env::var("ATLAS_CEPH_PROMETHEUS_URL")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            alert_webhook_url: std::env::var("ATLAS_ALERT_WEBHOOK_URL")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            backup_keep: std::env::var("ATLAS_BACKUP_KEEP")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            backup_max_age_secs: std::env::var("ATLAS_BACKUP_MAX_AGE_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            rgw_public_endpoint: std::env::var("ATLAS_RGW_PUBLIC_ENDPOINT")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            snapshot_tick_secs: std::env::var("ATLAS_SNAPSHOT_TICK_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(60),
            databridge_reconcile_secs: std::env::var("ATLAS_DATABRIDGE_RECONCILE_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(15),
            job_poll_secs: std::env::var("ATLAS_JOB_POLL_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(2),
            job_stale_secs: std::env::var("ATLAS_JOB_STALE_SECS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(900),
            https_addr: std::env::var("ATLAS_HTTPS_ADDR")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            tls_cert_path: std::env::var("ATLAS_TLS_CERT")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            tls_key_path: std::env::var("ATLAS_TLS_KEY")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            tls_self_signed: matches!(
                std::env::var("ATLAS_TLS_SELF_SIGNED")
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase()
                    .as_str(),
                "1" | "true" | "yes"
            ),
            disable_http: protective("ATLAS_DISABLE_HTTP"),
            nfs_enable: matches!(
                std::env::var("ATLAS_NFS_ENABLE")
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase()
                    .as_str(),
                "1" | "true" | "yes"
            ),
            nfs_server: std::env::var("ATLAS_NFS_SERVER")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            nfs_exports: std::env::var("ATLAS_NFS_EXPORTS")
                .ok()
                .map(|s| {
                    s.split(',')
                        .map(|x| x.trim().to_string())
                        .filter(|x| !x.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            nfs_driver_mode: DriverMode::from_env_str(
                &std::env::var("ATLAS_NFS_DRIVER_MODE").unwrap_or_else(|_| "fake".into()),
            ),
            zfs_enable: matches!(
                std::env::var("ATLAS_ZFS_ENABLE")
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase()
                    .as_str(),
                "1" | "true" | "yes"
            ),
            zfs_host: std::env::var("ATLAS_ZFS_HOST")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            zfs_pools: std::env::var("ATLAS_ZFS_POOLS")
                .ok()
                .map(|s| {
                    s.split(',')
                        .map(|x| x.trim().to_string())
                        .filter(|x| !x.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            zfs_driver_mode: DriverMode::from_env_str(
                &std::env::var("ATLAS_ZFS_DRIVER_MODE").unwrap_or_else(|_| "fake".into()),
            ),
            san_enable: matches!(
                std::env::var("ATLAS_SAN_ENABLE")
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase()
                    .as_str(),
                "1" | "true" | "yes"
            ),
            san_server: std::env::var("ATLAS_SAN_SERVER")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            san_targets: std::env::var("ATLAS_SAN_TARGETS")
                .ok()
                .map(|s| {
                    s.split(',')
                        .map(|x| x.trim().to_string())
                        .filter(|x| !x.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            san_driver_mode: DriverMode::from_env_str(
                &std::env::var("ATLAS_SAN_DRIVER_MODE").unwrap_or_else(|_| "fake".into()),
            ),
            cloudblock_enable: matches!(
                std::env::var("ATLAS_CLOUDBLOCK_ENABLE")
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase()
                    .as_str(),
                "1" | "true" | "yes"
            ),
            cloudblock_server: std::env::var("ATLAS_CLOUDBLOCK_SERVER")
                .ok()
                .filter(|s| !s.trim().is_empty()),
            cloudblock_targets: std::env::var("ATLAS_CLOUDBLOCK_TARGETS")
                .ok()
                .map(|s| {
                    s.split(',')
                        .map(|x| x.trim().to_string())
                        .filter(|x| !x.is_empty())
                        .collect()
                })
                .unwrap_or_default(),
            cloudblock_driver_mode: DriverMode::from_env_str(
                &std::env::var("ATLAS_CLOUDBLOCK_DRIVER_MODE").unwrap_or_else(|_| "fake".into()),
            ),
            oidc: oidc_from_env(),
            rook_namespace: std::env::var("ATLAS_ROOK_NAMESPACE")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "rook-ceph".into()),
            rook_cluster_name: std::env::var("ATLAS_ROOK_CLUSTER_NAME")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "rook-ceph".into()),
            dr_dataplane_verified: matches!(
                std::env::var("ATLAS_DR_DATAPLANE_VERIFIED")
                    .unwrap_or_default()
                    .trim()
                    .to_lowercase()
                    .as_str(),
                "1" | "true" | "yes"
            ),
        }
    }

    /// True when the JWT secret is the shipped dev default, an example placeholder or too short to
    /// be safe.
    pub fn jwt_secret_is_weak(&self) -> bool {
        is_weak_jwt_secret(&self.jwt_secret)
    }

    /// True when a previous JWT secret is set and not empty, and is weak in the same way. Tokens
    /// signed with it are accepted, so it needs the same protection as the current one.
    pub fn jwt_secret_previous_is_weak(&self) -> bool {
        self.jwt_secret_previous
            .as_deref()
            .is_some_and(|s| !s.is_empty() && is_weak_jwt_secret(s))
    }

    /// True when the console admin password is unset, an example placeholder or too short to be
    /// safe.
    pub fn admin_password_is_weak(&self) -> bool {
        self.admin_password.starts_with(PLACEHOLDER_PREFIX)
            || self.admin_password.len() < MIN_ADMIN_PASSWORD_LEN
    }

    /// The listeners the gateway would open that are reachable from another host, as
    /// `VARIABLE=address`. Anything that is not a loopback IP address counts.
    pub fn network_listeners(&self) -> Vec<String> {
        let mut listeners = Vec::new();
        if !self.disable_http {
            listeners.push(("ATLAS_BIND_ADDR", self.bind_addr.as_str()));
        }
        // The HTTPS listener is only opened when the address, certificate and key are all set.
        if let (Some(addr), Some(_), Some(_)) =
            (&self.https_addr, &self.tls_cert_path, &self.tls_key_path)
        {
            listeners.push(("ATLAS_HTTPS_ADDR", addr.as_str()));
        }
        if !self.grpc_addr.trim().is_empty() {
            listeners.push(("ATLAS_GRPC_ADDR", self.grpc_addr.as_str()));
        }
        listeners
            .into_iter()
            .filter(|(_, addr)| !is_loopback_listener(addr))
            .map(|(name, addr)| format!("{name}={addr}"))
            .collect()
    }

    /// Refuse to start in a state that leaves the API open to the network: a non-loopback listener
    /// without authentication, or authentication with a forgeable signing secret or a missing or
    /// weak admin password. Authentication may stay off while every listener is on loopback, which
    /// is what local `make run` does.
    pub fn validate_for_start(&self) -> Result<(), String> {
        let jwt_hint = format!(
            "ATLAS_JWT_SECRET to a random value of at least {MIN_JWT_SECRET_LEN} bytes (openssl rand -base64 48)"
        );
        let admin_hint = format!(
            "ATLAS_ADMIN_PASSWORD to a password of at least {MIN_ADMIN_PASSWORD_LEN} characters (openssl rand -base64 18)"
        );
        if !self.auth_required {
            let exposed = self.network_listeners();
            if !exposed.is_empty() {
                return Err(format!(
                    "refusing to start: authentication is off but the gateway would listen beyond loopback ({}). \
                     Set all of: ATLAS_AUTH_REQUIRED=1; {jwt_hint}; {admin_hint}. \
                     To run without authentication, listen on loopback IP addresses only: \
                     ATLAS_BIND_ADDR=127.0.0.1:5110 and ATLAS_GRPC_ADDR=127.0.0.1:5111 (or empty), \
                     with ATLAS_HTTPS_ADDR unset or on 127.0.0.1. See docs/CONFIGURATION.md.",
                    exposed.join(", ")
                ));
            }
        } else {
            let mut missing = Vec::new();
            if self.jwt_secret_is_weak() {
                missing.push(jwt_hint);
            }
            if self.jwt_secret_previous_is_weak() {
                missing.push(format!(
                    "ATLAS_JWT_SECRET_PREVIOUS to nothing (unset it): tokens signed with it are accepted, so it may only hold an outgoing secret that was private and at least {MIN_JWT_SECRET_LEN} bytes"
                ));
            }
            if self.admin_password_is_weak() {
                missing.push(admin_hint);
            }
            if !missing.is_empty() {
                return Err(format!(
                    "refusing to start: authentication is on but its secrets are unset, too short or published values. \
                     Set {}. See docs/CONFIGURATION.md.",
                    missing.join("; and ")
                ));
            }
        }
        if self.disable_http
            && (self.https_addr.is_none()
                || self.tls_cert_path.is_none()
                || self.tls_key_path.is_none())
        {
            return Err(
                "ATLAS_DISABLE_HTTP is set but ATLAS_HTTPS_ADDR/ATLAS_TLS_CERT/ATLAS_TLS_KEY aren't all configured — that would leave no REST listener at all, refuse to start"
                    .into(),
            );
        }
        Ok(())
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:5110".into(),
            grpc_addr: "127.0.0.1:5111".into(),
            database_url: "sqlite://atlas.db?mode=rwc".into(),
            ceph_driver_mode: CephDriverMode::Fake,
            kubeconfig_path: None,
            jwt_secret: DEV_JWT_DEFAULT.into(),
            jwt_secret_previous: None,
            auth_required: false,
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
            nfs_driver_mode: DriverMode::Fake,
            zfs_enable: false,
            zfs_host: None,
            zfs_pools: Vec::new(),
            zfs_driver_mode: DriverMode::Fake,
            san_enable: false,
            san_server: None,
            san_targets: Vec::new(),
            san_driver_mode: DriverMode::Fake,
            cloudblock_enable: false,
            cloudblock_server: None,
            cloudblock_targets: Vec::new(),
            cloudblock_driver_mode: DriverMode::Fake,
            oidc: None,
            rook_namespace: "rook-ceph".into(),
            rook_cluster_name: "rook-ceph".into(),
            dr_dataplane_verified: false,
        }
    }
}

/// A database URL with its password replaced: the one in the user info
/// (`postgres://user:password@host`) and any `password`/`sslpassword` query parameter.
fn redact_database_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    // A SQLite "URL" is a file path.
    if scheme.starts_with("sqlite") {
        return url.to_string();
    }
    let (address, query) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };
    // The last '@' ends the user info, so a password containing '@' or '/' is covered too.
    let address = match address.rsplit_once('@') {
        Some((userinfo, host)) => match userinfo.split_once(':') {
            Some((user, _)) => format!("{user}:<redacted>@{host}"),
            None => format!("{userinfo}@{host}"),
        },
        None => address.to_string(),
    };
    let Some(query) = query else {
        return format!("{scheme}://{address}");
    };
    let query: Vec<String> = query
        .split('&')
        .map(|pair| match pair.split_once('=') {
            Some((key, _))
                if key.eq_ignore_ascii_case("password")
                    || key.eq_ignore_ascii_case("sslpassword") =>
            {
                format!("{key}=<redacted>")
            }
            _ => pair.to_string(),
        })
        .collect();
    format!("{scheme}://{address}?{}", query.join("&"))
}

/// Redact secrets in debug output so config is safe to log.
impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("bind_addr", &self.bind_addr)
            .field("database_url", &redact_database_url(&self.database_url))
            .field("ceph_driver_mode", &self.ceph_driver_mode)
            .field("kubeconfig_path", &self.kubeconfig_path)
            .field("jwt_secret", &"<redacted>")
            .field(
                "jwt_secret_previous",
                &self.jwt_secret_previous.as_ref().map(|_| "<redacted>"),
            )
            .field("auth_required", &self.auth_required)
            .field(
                "bootstrap_admin_token",
                &self.bootstrap_admin_token.as_ref().map(|_| "<redacted>"),
            )
            .field("admin_username", &self.admin_username)
            .field("admin_password", &"<redacted>")
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_hides_the_database_password() {
        for (url, shown) in [
            (
                "postgres://atlas:s3cret@db:5432/atlas",
                "postgres://atlas:<redacted>@db:5432/atlas",
            ),
            (
                "postgresql://atlas:s3c@r/et@db/atlas?sslmode=require",
                "postgresql://atlas:<redacted>@db/atlas?sslmode=require",
            ),
            (
                "postgres://db/atlas?user=atlas&Password=s3cret&sslmode=require",
                "postgres://db/atlas?user=atlas&Password=<redacted>&sslmode=require",
            ),
            ("postgres://atlas@db/atlas", "postgres://atlas@db/atlas"),
            ("postgres://db:5432/atlas", "postgres://db:5432/atlas"),
            ("sqlite://atlas.db?mode=rwc", "sqlite://atlas.db?mode=rwc"),
        ] {
            assert_eq!(redact_database_url(url), shown);
        }
        let config = Config {
            database_url: "postgres://atlas:s3cret@db/atlas".into(),
            ..Config::default()
        };
        assert!(!format!("{config:?}").contains("s3cret"));
    }

    #[test]
    fn boolean_settings_ignore_case_and_whitespace() {
        for on in ["1", "true", "TRUE", "True", "yes", "YES", "on", " true \n"] {
            assert_eq!(parse_bool(on), Some(true), "{on:?}");
        }
        for off in ["", "0", "false", "FALSE", "no", "Off"] {
            assert_eq!(parse_bool(off), Some(false), "{off:?}");
        }
        assert_eq!(parse_bool("enabled"), None);
    }

    /// The only test in this crate that touches these variables, so setting them is safe.
    #[test]
    fn auth_required_is_never_switched_off_by_spelling() {
        let read = |v: &str| {
            std::env::set_var("ATLAS_AUTH_REQUIRED", v);
            std::env::set_var("ATLAS_DISABLE_HTTP", v);
            let c = Config::from_env();
            (c.auth_required, c.disable_http)
        };
        for on in ["TRUE", "True", "Yes", "on", " 1 ", "enabled", "ture"] {
            assert_eq!(read(on), (true, true), "{on:?}");
        }
        for off in ["", "0", "false", "FALSE", "no", "off"] {
            assert_eq!(read(off), (false, false), "{off:?}");
        }
        std::env::remove_var("ATLAS_AUTH_REQUIRED");
        std::env::remove_var("ATLAS_DISABLE_HTTP");
        assert!(!Config::from_env().auth_required);
    }

    /// A secret made up at run time, so that none is written into the source.
    fn generated() -> String {
        uuid::Uuid::new_v4().simple().to_string()
    }

    fn authenticated() -> Config {
        Config {
            auth_required: true,
            jwt_secret: generated(),
            admin_password: generated(),
            ..Default::default()
        }
    }

    /// `c` must be refused, with a message naming everything in `names`.
    fn refused(c: &Config, names: &[&str]) {
        let msg = c.validate_for_start().expect_err("must refuse to start");
        // The refusal itself is left out of the failure output; the name says what is missing.
        for name in names {
            assert!(msg.contains(name), "the refusal does not name {name}");
        }
    }

    const EVERYTHING: [&str; 3] = [
        "ATLAS_AUTH_REQUIRED=1",
        "ATLAS_JWT_SECRET",
        "ATLAS_ADMIN_PASSWORD",
    ];

    /// The only test in this crate that touches this variable.
    #[test]
    fn there_is_no_built_in_admin_password() {
        assert!(Config::default().admin_password.is_empty());
        std::env::remove_var("ATLAS_ADMIN_PASSWORD");
        // `from_env` also reads a `.env` file; the repository carries none.
        assert!(Config::from_env().admin_password.is_empty());
    }

    #[test]
    fn validate_rejects_weak_secret_when_auth_required() {
        let mut c = authenticated();
        assert!(c.validate_for_start().is_ok());
        for weak in [
            DEV_JWT_DEFAULT.to_string(),
            generated()[..31].to_string(),
            format!("{PLACEHOLDER_PREFIX}-{}", generated()),
            "a".repeat(40),
            "abc".repeat(14),
        ] {
            c.jwt_secret = weak;
            refused(&c, &["ATLAS_JWT_SECRET"]);
        }
        // Hex of the shortest accepted length (16 random bytes) and a plain passphrase are fine.
        for ok in [
            "0123456789abcdef0123456789abcdef",
            "correct horse battery staple, 4 words",
        ] {
            c.jwt_secret = ok.to_string();
            assert!(c.validate_for_start().is_ok(), "{ok}");
        }
    }

    #[test]
    fn validate_rejects_weak_previous_secret_when_auth_required() {
        let mut c = authenticated();
        for weak in [
            DEV_JWT_DEFAULT.to_string(),
            generated()[..31].to_string(),
            format!("{PLACEHOLDER_PREFIX}-{}", generated()),
        ] {
            c.jwt_secret_previous = Some(weak);
            refused(&c, &["ATLAS_JWT_SECRET_PREVIOUS"]);
        }
        for accepted in [None, Some(String::new()), Some(generated())] {
            c.jwt_secret_previous = accepted;
            assert!(c.validate_for_start().is_ok());
        }
    }

    #[test]
    fn validate_rejects_missing_or_weak_admin_password_when_auth_required() {
        let mut c = authenticated();
        for weak in [
            String::new(),
            generated()[..11].to_string(),
            format!("{PLACEHOLDER_PREFIX}-{}", generated()),
        ] {
            c.admin_password = weak;
            refused(&c, &["ATLAS_ADMIN_PASSWORD"]);
        }
        c.admin_password = generated()[..12].to_string();
        assert!(c.validate_for_start().is_ok());
    }

    #[test]
    fn auth_off_is_allowed_on_loopback_only() {
        let c = Config::default();
        assert!(!c.auth_required);
        assert!(c.network_listeners().is_empty());
        assert!(c.validate_for_start().is_ok());
        for loopback in [
            "127.0.0.1:5110",
            "127.8.0.1:80",
            "[::1]:5110",
            "[::ffff:127.0.0.1]:1",
        ] {
            let c = Config {
                bind_addr: loopback.into(),
                grpc_addr: String::new(),
                ..Default::default()
            };
            assert!(c.validate_for_start().is_ok(), "{loopback}");
        }
    }

    #[test]
    fn auth_off_refuses_every_network_listener() {
        for exposed in [
            "0.0.0.0:5110",
            "[::]:5110",
            "10.0.0.5:5110",
            "[::ffff:10.0.0.5]:5110",
            "localhost:5110",
        ] {
            let rest = Config {
                bind_addr: exposed.into(),
                ..Default::default()
            };
            refused(&rest, &EVERYTHING);
            refused(&rest, &[&format!("ATLAS_BIND_ADDR={exposed}")]);
            let grpc = Config {
                grpc_addr: exposed.into(),
                ..Default::default()
            };
            refused(&grpc, &EVERYTHING);
            refused(&grpc, &[&format!("ATLAS_GRPC_ADDR={exposed}")]);
            let https = Config {
                https_addr: Some(exposed.into()),
                tls_cert_path: Some("tls.crt".into()),
                tls_key_path: Some("tls.key".into()),
                ..Default::default()
            };
            refused(&https, &EVERYTHING);
            refused(&https, &[&format!("ATLAS_HTTPS_ADDR={exposed}")]);
        }
        // Strong secrets do not help while authentication is off.
        let c = Config {
            bind_addr: "0.0.0.0:5110".into(),
            auth_required: false,
            ..authenticated()
        };
        refused(&c, &EVERYTHING);
    }

    #[test]
    fn network_listeners_need_complete_authentication() {
        let mut c = Config {
            bind_addr: "0.0.0.0:5110".into(),
            grpc_addr: "0.0.0.0:5111".into(),
            ..authenticated()
        };
        assert!(c.validate_for_start().is_ok());
        c.jwt_secret = DEV_JWT_DEFAULT.into();
        c.admin_password = String::new();
        refused(&c, &["ATLAS_JWT_SECRET", "ATLAS_ADMIN_PASSWORD"]);
    }

    #[test]
    fn a_listener_that_is_not_opened_does_not_count() {
        // Plain HTTP switched off, HTTPS on loopback.
        let c = Config {
            bind_addr: "0.0.0.0:5110".into(),
            disable_http: true,
            https_addr: Some("127.0.0.1:5443".into()),
            tls_cert_path: Some("tls.crt".into()),
            tls_key_path: Some("tls.key".into()),
            ..Default::default()
        };
        assert!(c.validate_for_start().is_ok());
        // An HTTPS address without certificate and key opens nothing.
        let c = Config {
            https_addr: Some("0.0.0.0:5443".into()),
            ..Default::default()
        };
        assert!(c.validate_for_start().is_ok());
    }

    #[test]
    fn validate_rejects_disable_http_without_working_https() {
        let mut c = Config {
            disable_http: true,
            ..authenticated()
        };
        // No ATLAS_HTTPS_ADDR/TLS_CERT/TLS_KEY at all — would leave no REST listener.
        assert!(c.validate_for_start().is_err());
        c.https_addr = Some("0.0.0.0:5443".into());
        // Still missing cert/key.
        assert!(c.validate_for_start().is_err());
        c.tls_cert_path = Some("/etc/atlas-tls/tls.crt".into());
        c.tls_key_path = Some("/etc/atlas-tls/tls.key".into());
        assert!(c.validate_for_start().is_ok());
    }
}
