// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! `GET /api/atlas/v1/support-bundle`: one JSON document to attach to a support request.
//!
//! Two layers keep secrets out. The document is built from named fields only (no table or
//! configuration struct is serialized whole, so job requests and results, backend connection
//! references and credentials never enter it). Then every string in it is scrubbed, because error
//! messages and check reasons are free text that can quote a connection string or a key.

use axum::{extract::State, Extension, Json};
use serde_json::{json, Value};

use atlas_common::config::CephDriverMode;
use atlas_common::AppResult;

use crate::auth::Actor;
use crate::state::AppState;

const REDACTED: &str = "<redacted>";
const FAILED_JOBS: i64 = 50;
const OPEN_ALERTS: usize = 200;
/// Shorter values are too likely to be ordinary words to replace wherever they appear.
const MIN_SECRET_LEN: usize = 6;

/// An environment variable whose name contains one of these may hold a secret.
const SECRET_ENV_MARKERS: [&str; 8] = [
    "SECRET",
    "PASSWORD",
    "TOKEN",
    "KEY",
    "WEBHOOK",
    "CREDENTIAL",
    "DSN",
    "URL",
];

/// A field whose name contains one of these never carries its text value.
const SECRET_FIELD_MARKERS: [&str; 11] = [
    "password",
    "passwd",
    "secret",
    "token",
    "keyring",
    "api_key",
    "access_key",
    "private_key",
    "authorization",
    "credential",
    "connection",
];

/// `<marker>...=value` or `<marker>...: value` in free text.
const ASSIGNMENT_MARKERS: [&str; 10] = [
    "password",
    "passwd",
    "pwd",
    "secret",
    "token",
    "key",
    "authorization",
    "signature",
    "credential",
    "cookie",
];

/// The value follows these after a space.
const PREFIX_MARKERS: [&str; 7] = [
    "bearer ",
    "basic ",
    "--password ",
    "--secret ",
    "--token ",
    "--key ",
    "identified by ",
];

/// Where the secret part of a line starts, if it has one. Everything from there on is dropped:
/// guessing where a password ends would leak the rest of one that contains spaces or commas.
fn secret_start(line: &str) -> Option<usize> {
    let lower = line.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let prefixed = PREFIX_MARKERS
        .iter()
        .filter_map(|m| lower.find(m).map(|i| i + m.len()));
    let assigned = ASSIGNMENT_MARKERS.iter().flat_map(|&m| {
        lower.match_indices(m).filter_map(move |(i, _)| {
            let mut at = i + m.len();
            // The rest of the name (`secret_access_key`), then any closing quote.
            while at < bytes.len()
                && (bytes[at].is_ascii_alphanumeric() || matches!(bytes[at], b'_' | b'-'))
            {
                at += 1;
            }
            while at < bytes.len() && matches!(bytes[at], b' ' | b'"' | b'\'' | b'\\') {
                at += 1;
            }
            matches!(bytes.get(at), Some(b'=' | b':')).then_some(at + 1)
        })
    });
    prefixed.chain(assigned).min()
}

/// Whether a bare word has the shape of a credential: a JWT, a Ceph key, an AWS access key id, or
/// a long mixed-case base64 string.
fn looks_like_credential(word: &str) -> bool {
    let w = word.trim_matches(|c: char| !(c.is_ascii_alphanumeric() || "+/=".contains(c)));
    if w.starts_with("eyJ") && w.len() >= 20 {
        return true;
    }
    if w.len() >= 32 && w.starts_with("AQ") && w.ends_with('=') {
        return true;
    }
    if w.len() == 20 && (w.starts_with("AKIA") || w.starts_with("ASIA")) {
        return true;
    }
    w.len() >= 32
        && w.chars()
            .all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c))
        && w.chars().any(|c| c.is_ascii_lowercase())
        && w.chars().any(|c| c.is_ascii_uppercase())
        && w.chars().any(|c| c.is_ascii_digit())
}

/// A URL keeps only its scheme and host: user info, path (webhook secrets live there) and query
/// (presigned signatures) go. `user:password@host` without a scheme loses the part before `@`.
fn scrub_word(word: &str) -> String {
    if let Some((scheme, rest)) = word.split_once("://") {
        // The last '@' ends the user info, so a password containing '@' or '/' is covered too.
        let (user, rest) = match rest.rsplit_once('@') {
            Some((_, host)) => (format!("{REDACTED}@"), host),
            None => (String::new(), rest),
        };
        let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let (host, tail) = rest.split_at(end);
        let tail = if tail.len() > 1 {
            format!("/{REDACTED}")
        } else {
            tail.to_string()
        };
        return format!("{scheme}://{user}{host}{tail}");
    }
    if let Some((user, host)) = word.rsplit_once('@') {
        if user.contains([':', '/']) {
            return format!("{REDACTED}@{host}");
        }
    }
    if looks_like_credential(word) {
        return REDACTED.to_string();
    }
    word.to_string()
}

/// Remove secrets from free text. `known` holds this deployment's own secret values.
fn scrub_text(text: &str, known: &[String]) -> String {
    let mut text = text.to_string();
    for secret in known {
        text = text.replace(secret.as_str(), REDACTED);
    }
    // Key material in PEM form spans lines: drop from its header on.
    if let Some(at) = text.find("-----BEGIN") {
        text.truncate(at);
        text.push_str(REDACTED);
    }
    text.split('\n')
        .map(|line| {
            let (keep, cut) = match secret_start(line) {
                Some(at) => (&line[..at], true),
                None => (line, false),
            };
            let mut out = keep
                .split(' ')
                .map(scrub_word)
                .collect::<Vec<_>>()
                .join(" ");
            if cut {
                if !out.ends_with(' ') {
                    out.push(' ');
                }
                out.push_str(REDACTED);
            }
            out
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Scrub every string of a document, and drop the text of fields named like a secret.
fn scrub(value: &mut Value, known: &[String]) {
    match value {
        Value::String(s) => *s = scrub_text(s, known),
        Value::Array(items) => items.iter_mut().for_each(|v| scrub(v, known)),
        Value::Object(map) => {
            for (name, v) in map.iter_mut() {
                let name = name.to_ascii_lowercase();
                if v.is_string() && SECRET_FIELD_MARKERS.iter().any(|m| name.contains(m)) {
                    *v = json!(REDACTED);
                } else {
                    scrub(v, known);
                }
            }
        }
        _ => {}
    }
}

/// The secret values this process holds, longest first so that one containing another goes whole.
fn known_secrets(s: &AppState) -> Vec<String> {
    let c = &s.config;
    let mut out: Vec<String> = std::env::vars_os()
        .filter_map(|(name, value)| {
            let name = name.to_string_lossy().to_ascii_uppercase();
            SECRET_ENV_MARKERS
                .iter()
                .any(|m| name.contains(m))
                .then(|| value.to_string_lossy().into_owned())
        })
        .collect();
    // These can come from Vault rather than the environment.
    out.push(c.jwt_secret.clone());
    out.extend(c.jwt_secret_previous.clone());
    out.extend(c.bootstrap_admin_token.clone());
    out.push(c.admin_password.clone());
    out.extend(c.oidc.as_ref().map(|o| o.client_secret.clone()));
    out.push(c.database_url.clone());
    let userinfo = c
        .database_url
        .split_once("://")
        .and_then(|(_, rest)| rest.rsplit_once('@'));
    if let Some((_, password)) = userinfo.and_then(|(user, _)| user.split_once(':')) {
        out.push(password.to_string());
    }
    out.retain(|v| v.len() >= MIN_SECRET_LEN);
    out.sort_by_key(|v| std::cmp::Reverse(v.len()));
    out.dedup();
    out
}

/// The settings that help diagnose an install. An allowlist: no URL, path or credential.
fn config_summary(s: &AppState) -> Value {
    let c = &s.config;
    json!({
        "database": if atlas_inventory::is_postgres_url(&c.database_url) { "postgres" } else { "sqlite" },
        "ceph_driver_mode": match c.ceph_driver_mode {
            CephDriverMode::Real => "real",
            CephDriverMode::Fake => "fake",
        },
        "auth_required": c.auth_required,
        "https_configured": c.https_addr.is_some(),
        "http_disabled": c.disable_http,
        "oidc_configured": c.oidc.is_some(),
        "alert_webhook_configured": c.alert_webhook_url.is_some(),
        "ceph_prometheus_configured": c.ceph_prometheus_url.is_some(),
        "monitor_interval_secs": c.monitor_interval_secs,
        "snapshot_tick_secs": c.snapshot_tick_secs,
        "job_poll_secs": c.job_poll_secs,
        "job_stale_secs": c.job_stale_secs,
        "backup_keep": c.backup_keep,
        "backup_max_age_secs": c.backup_max_age_secs,
        "nfs_enabled": c.nfs_enable,
        "zfs_enabled": c.zfs_enable,
        "san_enabled": c.san_enable,
        "cloudblock_enabled": c.cloudblock_enable,
    })
}

/// `GET /api/atlas/v1/support-bundle` (admin). It covers every tenant, as an admin's own views do.
pub(crate) async fn support_bundle(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_ADMIN)?;

    let mut doctor = super::meta::doctor_report(&s).await;
    super::meta::add_checks(&s, &mut doctor).await;
    let health = doctor["ready"].take();

    let backends: Vec<Value> = atlas_inventory::list_backends(&s.pool)
        .await?
        .into_iter()
        .map(|b| {
            json!({
                "id": b.id,
                "name": b.name,
                "type": b.backend_type,
                "mode": b.mode,
                "status": b.status,
                "cordoned": b.cordoned,
            })
        })
        .collect();
    let failed_jobs: Vec<Value> =
        atlas_inventory::jobs::list_jobs_filtered(&s.pool, Some("failed"), FAILED_JOBS)
            .await?
            .into_iter()
            .map(|j| {
                json!({
                    "id": j.id,
                    "tenant_id": j.tenant_id,
                    "job_type": j.job_type,
                    "error": j.error,
                    "created_at": j.created_at,
                    "updated_at": j.updated_at,
                })
            })
            .collect();
    let open_alerts: Vec<Value> = atlas_inventory::alerts::list(&s.pool, Some("open"))
        .await?
        .into_iter()
        .take(OPEN_ALERTS)
        .map(|a| {
            json!({
                "id": a.id,
                "severity": a.severity,
                "resource_type": a.resource_type,
                "resource_id": a.resource_id,
                "title": a.title,
                "description": a.description,
                "created_at": a.created_at,
            })
        })
        .collect();

    let mut bundle = json!({
        "schema": "atlas.support-bundle/1",
        "generated_at": atlas_inventory::now_rfc3339(chrono::Utc::now()),
        "versions": {
            "atlas": env!("CARGO_PKG_VERSION"),
            "api": "v1",
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
        },
        "doctor": doctor,
        "health": health,
        "backends": backends,
        "failed_jobs": failed_jobs,
        "open_alerts": open_alerts,
        "config": config_summary(&s),
    });
    scrub(&mut bundle, &known_secrets(&s));
    Ok(Json(bundle))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scrubbed(text: &str) -> String {
        scrub_text(text, &["hunter2-configured".to_string()])
    }

    #[test]
    fn secrets_in_free_text_are_removed() {
        for (text, secret) in [
            ("connect postgres://atlas:s3cr3t@db:5432/a failed", "s3cr3t"),
            ("mongodb://u:p@ss/w0rd@mongo/admin", "w0rd"),
            (
                "POST https://hooks.example.com/services/T0/B0/XyZzy",
                "XyZzy",
            ),
            ("GET http://rgw/b/k?X-Amz-Signature=deadbeef", "deadbeef"),
            ("oracle scott/tiger99@//ora:1521/x", "tiger99"),
            ("dsn host=db password=correct horse,battery", "battery"),
            (r#"{"secret_access_key": "wJalrXUt"}"#, "wJalrXUt"),
            ("Authorization: Bearer abc.def.ghi", "abc.def.ghi"),
            ("sent Bearer abc123def", "abc123def"),
            ("ceph auth: key = AQBq1x0000000000example==", "AQBq1x"),
            (
                "bad keyring AQCz9PplAAAAABAAxYz0123456789abcdefgh== here",
                "AQCz9Ppl",
            ),
            ("jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ4In0.sig", "eyJzdWIi"),
            ("using AKIAIOSFODNN7EXAMPLE for s3", "AKIAIOSFODNN7EXAMPLE"),
            ("login hunter2-configured rejected", "hunter2-configured"),
            (
                "key file:\n-----BEGIN PRIVATE KEY-----\nMIIEvQIBADAN\n-----END PRIVATE KEY-----",
                "MIIEvQIBADAN",
            ),
        ] {
            let out = scrubbed(text);
            assert!(!out.contains(secret), "{text:?} became {out:?}");
            assert!(out.contains(REDACTED), "{text:?} became {out:?}");
        }
    }

    #[test]
    fn ordinary_diagnostics_stay_readable() {
        for text in [
            "Pool rbd-nvme-prod is 91% full",
            "password authentication failed for user atlas",
            "the OIDC client secret is empty",
            "job job_01ARZ3NDEKTSV4RRFFQ69G5FAV timed out after 30s",
            "mail admin@example.com",
        ] {
            assert_eq!(scrubbed(text), text);
        }
    }

    #[test]
    fn secret_named_fields_are_dropped_and_others_scrubbed() {
        let mut v = json!({
            "connection_ref": "ceph-admin-keyring",
            "nested": [{ "api_token": "abc", "error": "password=zzz" }],
            "bootstrap_token_set": true,
        });
        scrub(&mut v, &[]);
        assert_eq!(v["connection_ref"], REDACTED);
        assert_eq!(v["nested"][0]["api_token"], REDACTED);
        assert_eq!(v["nested"][0]["error"], "password= <redacted>");
        assert_eq!(v["bootstrap_token_set"], true);
    }
}
