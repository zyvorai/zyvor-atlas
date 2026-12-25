// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! KV-cache tier management (`docs/AI_INFERENCE.md`).
//!
//! A *location* is a key prefix inside a bound bucket, where an inference engine keeps its cold
//! tier. Atlas reports what is under it and, when asked, evicts by age and size. It never deletes
//! outside the prefix, and `cleanup` only reports unless the request says `apply: true`.
//!
//! S3 records when an object was written, not when it was last read, so eviction is oldest write
//! first. Hit rate comes only from the engine's own Prometheus counters.

use std::time::Duration;

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use atlas_common::{ids, AppError, AppResult};
use atlas_driver_rgw::{ObjectMeta, S3Target};
use atlas_inventory::kv_cache::{self, KvCacheLocation};

use super::object_store::bucket_s3_target;
use super::util::confined_tenant;
use crate::auth::{Actor, ROLE_ADMIN, ROLE_OPERATOR};
use crate::state::AppState;

/// Most objects one usage or cleanup call examines.
const SCAN_LIMIT: usize = 500_000;
/// Most objects one cleanup call deletes, unless the request asks for fewer.
const MAX_DELETE: usize = 1000;
/// Keys echoed back by a cleanup report.
const SAMPLE_KEYS: usize = 20;
const METRICS_TIMEOUT: Duration = Duration::from_secs(5);
const METRICS_MAX_BYTES: usize = 4 * 1024 * 1024;

// ---- path rules ----

fn dot_segment(s: &str) -> bool {
    s == "." || s == ".."
}

fn forbidden_char(c: char) -> bool {
    c.is_control() || c == '\\'
}

/// A prefix names one directory-like subtree: never the whole bucket, never something a URL
/// normaliser could rewrite.
fn validate_prefix(prefix: &str) -> AppResult<()> {
    let ok = prefix.len() <= 512
        && prefix.strip_suffix('/').is_some_and(|p| {
            !p.is_empty() && p.split('/').all(|s| !s.is_empty() && !dot_segment(s))
        })
        && !prefix.chars().any(|c| forbidden_char(c) || c == '%');
    if ok {
        Ok(())
    } else {
        Err(AppError::Validation(format!(
            "prefix {prefix:?} must be a non-empty path ending in '/', without a leading '/', empty, \
             '.' or '..' segments, '%', backslashes or control characters"
        )))
    }
}

/// Whether deleting `key` can only remove an object under `prefix`. The request URL is built from
/// the key, and URL parsing resolves `.` and `..` segments (`kv/../backups/x` would delete
/// `backups/x`), so the signed URL is checked too: it must still name exactly this key.
fn deletable(s3: &S3Target, bucket: &str, prefix: &str, key: &str) -> bool {
    if key.len() <= prefix.len()
        || !key.starts_with(prefix)
        || key.chars().any(forbidden_char)
        || key.split('/').any(dot_segment)
    {
        return false;
    }
    let Ok(url) = reqwest::Url::parse(&s3.presigned_get(key, 1)) else {
        return false;
    };
    percent_encoding::percent_decode_str(url.path())
        .decode_utf8()
        .is_ok_and(|path| path.ends_with(&format!("/{bucket}/{key}")))
}

// ---- eviction ----

#[derive(Debug, Default)]
struct Plan {
    total_objects: usize,
    total_bytes: u64,
    /// Listed but never deleted: outside the location by [`deletable`], or no readable timestamp.
    skipped: usize,
    expired_objects: usize,
    oldest: Option<DateTime<Utc>>,
    newest: Option<DateTime<Utc>>,
    /// Oldest first.
    evict: Vec<ObjectMeta>,
}

/// What cleanup would delete: everything older than `max_age_secs`, then the oldest of the rest
/// until the location is within `max_bytes`. With a truncated listing the size rule is skipped,
/// since "oldest" is not known.
fn plan(
    s3: &S3Target,
    bucket: &str,
    loc: &KvCacheLocation,
    objects: Vec<ObjectMeta>,
    truncated: bool,
    now: DateTime<Utc>,
) -> Plan {
    let mut plan = Plan::default();
    let mut candidates = Vec::new();
    for o in objects {
        plan.total_objects += 1;
        plan.total_bytes = plan.total_bytes.saturating_add(o.size);
        let written = DateTime::parse_from_rfc3339(&o.last_modified)
            .ok()
            .map(|t| t.with_timezone(&Utc));
        match written {
            Some(t) if deletable(s3, bucket, &loc.prefix, &o.key) => {
                plan.oldest = Some(plan.oldest.map_or(t, |x| x.min(t)));
                plan.newest = Some(plan.newest.map_or(t, |x| x.max(t)));
                candidates.push((t, o));
            }
            _ => plan.skipped += 1,
        }
    }
    candidates.sort_by(|a, b| (a.0, &a.1.key).cmp(&(b.0, &b.1.key)));
    let max_bytes = u64::try_from(loc.max_bytes).unwrap_or(0);
    let mut remaining = plan.total_bytes;
    for (written, o) in candidates {
        let expired = loc.max_age_secs > 0 && (now - written).num_seconds() > loc.max_age_secs;
        let over = !truncated && max_bytes > 0 && remaining > max_bytes;
        if !(expired || over) {
            // Sorted by age: nothing later is expired, and `remaining` only shrinks by eviction.
            break;
        }
        plan.expired_objects += usize::from(expired);
        remaining = remaining.saturating_sub(o.size);
        plan.evict.push(o);
    }
    plan
}

fn bytes_of(objects: &[ObjectMeta]) -> u64 {
    objects.iter().map(|o| o.size).sum()
}

/// Delete the first `max_delete` planned objects, stopping at the first failure.
async fn evict(
    s3: &S3Target,
    bucket: &str,
    prefix: &str,
    planned: &[ObjectMeta],
    max_delete: usize,
) -> (usize, u64, Option<String>) {
    let (mut count, mut bytes) = (0, 0);
    for o in planned.iter().take(max_delete) {
        if !deletable(s3, bucket, prefix, &o.key) {
            return (count, bytes, Some(format!("refused to delete {:?}", o.key)));
        }
        if let Err(e) = s3.delete_object(&o.key).await {
            return (count, bytes, Some(e.to_string()));
        }
        count += 1;
        bytes += o.size;
    }
    (count, bytes, None)
}

// ---- engine metrics ----

/// Sum of every series of the counter `name` in Prometheus text format; `None` when absent.
fn counter_sum(text: &str, name: &str) -> Option<f64> {
    let mut sum = None;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix(name) else {
            continue;
        };
        // Exposition adds `_total` to counters; `_created` and other suffixes are not the value.
        let rest = rest.strip_prefix("_total").unwrap_or(rest);
        let value = match rest.chars().next() {
            Some('{') => rest.rfind('}').map(|i| &rest[i + 1..]),
            Some(' ') => Some(rest),
            _ => None,
        };
        let parsed = value
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0);
        if let Some(v) = parsed {
            sum = Some(sum.unwrap_or(0.0) + v);
        }
    }
    sum
}

/// Hit rate of the engine's external KV tier, from vLLM's KV-connector counters.
fn hit_rate_report(text: &str) -> Value {
    let queries = counter_sum(text, "vllm:external_prefix_cache_queries");
    let hits = counter_sum(text, "vllm:external_prefix_cache_hits");
    match (queries, hits) {
        (Some(q), Some(h)) => json!({
            "available": true,
            "queried_tokens": q,
            "hit_tokens": h,
            "hit_rate": (q > 0.0).then(|| h / q),
            "source": "vllm:external_prefix_cache_{queries,hits}_total",
            "note": "Cumulative since the engine started, in tokens, over everything behind its KV connector, not only this location.",
        }),
        _ => unavailable(
            "the endpoint has no vllm:external_prefix_cache_queries/hits counters (no KV connector, or another engine)",
        ),
    }
}

fn unavailable(reason: impl Into<String>) -> Value {
    json!({ "available": false, "reason": reason.into() })
}

fn validate_metrics_url(raw: &str) -> AppResult<()> {
    if raw.is_empty() {
        return Ok(());
    }
    let ok = reqwest::Url::parse(raw).is_ok_and(|u| {
        matches!(u.scheme(), "http" | "https")
            && u.host_str().is_some()
            && u.username().is_empty()
            && u.password().is_none()
    });
    if ok {
        Ok(())
    } else {
        Err(AppError::Validation(
            "metrics_url must be an http(s) URL without credentials".into(),
        ))
    }
}

/// GET the engine's metrics: no redirects, bounded time and size, never a link-local address
/// (cloud metadata services live there).
async fn fetch_metrics(url: &str) -> Result<String, String> {
    let url = reqwest::Url::parse(url).map_err(|e| e.to_string())?;
    let host = url.host_str().ok_or("no host")?.to_string();
    let port = url.port_or_known_default().ok_or("no port")?;
    let bare = host.trim_start_matches('[').trim_end_matches(']');
    let addrs: Vec<_> = tokio::net::lookup_host((bare, port))
        .await
        .map_err(|e| format!("resolve {host}: {e}"))?
        .collect();
    let blocked = |a: &std::net::SocketAddr| match a.ip().to_canonical() {
        std::net::IpAddr::V4(v4) => v4.is_link_local() || v4.is_unspecified() || v4.is_multicast(),
        std::net::IpAddr::V6(v6) => {
            (v6.segments()[0] & 0xffc0) == 0xfe80 || v6.is_unspecified() || v6.is_multicast()
        }
    };
    if addrs.is_empty() || addrs.iter().any(blocked) {
        return Err(format!("{host} does not resolve to an allowed address"));
    }
    let client = atlas_driver_core::pinned_http_client(&host, &addrs).map_err(|e| e.to_string())?;
    let read = async {
        let mut resp = client.get(url).send().await.map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {}", resp.status()));
        }
        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
            if body.len() + chunk.len() > METRICS_MAX_BYTES {
                return Err("metrics response is too large".to_string());
            }
            body.extend_from_slice(&chunk);
        }
        Ok(String::from_utf8_lossy(&body).into_owned())
    };
    tokio::time::timeout(METRICS_TIMEOUT, read)
        .await
        .map_err(|_| "timed out".to_string())?
}

// ---- handlers ----

/// The location, if the actor's tenant may see it.
async fn load(s: &AppState, actor: &Actor, id: &str) -> AppResult<KvCacheLocation> {
    let loc = kv_cache::get(&s.pool, id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("kv cache {id}")))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        actor,
        &loc.tenant_id,
        format!("kv cache {id}"),
    )?;
    Ok(loc)
}

/// The engine endpoint is internal addressing: only the platform sees it.
fn view(s: &AppState, actor: &Actor, mut loc: KvCacheLocation) -> Value {
    let metrics_configured = !loc.metrics_url.is_empty();
    if confined_tenant(s, actor).is_some() {
        loc.metrics_url.clear();
    }
    let mut v = json!(loc);
    v["metrics_configured"] = json!(metrics_configured);
    v
}

/// Setting a URL makes the gateway call it, so that is for platform admins.
fn require_metrics_admin(s: &AppState, actor: &Actor) -> AppResult<()> {
    crate::auth::require_role(s.config.auth_required, actor, ROLE_ADMIN)?;
    super::util::require_platform(s, actor, "set a KV-cache metrics_url")
}

fn validate_limits(max_bytes: i64, max_age_secs: i64) -> AppResult<()> {
    if max_bytes < 0 || max_age_secs < 0 {
        return Err(AppError::Validation(
            "max_bytes and max_age_secs must be >= 0 (0 = no limit)".into(),
        ));
    }
    Ok(())
}

/// A bucket holding Atlas backups is never treated as a cache.
async fn refuse_backup_bucket(s: &AppState, bucket_id: &str) -> AppResult<()> {
    if atlas_inventory::backups::count_for_bucket(&s.pool, bucket_id).await? > 0 {
        return Err(AppError::Conflict(format!(
            "bucket {bucket_id} holds Atlas backups; use a separate bucket for the KV cache"
        )));
    }
    Ok(())
}

async fn audit(s: &AppState, loc: &KvCacheLocation, actor: &Actor, action: &str, detail: Value) {
    let result = if detail.get("error").is_some_and(|e| !e.is_null()) {
        "failed"
    } else {
        "success"
    };
    let _ = atlas_inventory::audit::record(
        &s.pool,
        Some(&loc.tenant_id),
        &actor.id,
        action,
        "kv_cache",
        &loc.id,
        result,
        Some(detail),
        None,
    )
    .await;
}

pub(crate) async fn list_kv_caches(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> AppResult<Json<Value>> {
    let mut items = kv_cache::list(&s.pool).await?;
    if let Some(t) = crate::auth::tenant_scope(s.config.auth_required, &actor) {
        items.retain(|l| l.tenant_id == t);
    }
    let items: Vec<Value> = items.into_iter().map(|l| view(&s, &actor, l)).collect();
    Ok(Json(json!(items)))
}

pub(crate) async fn get_kv_cache(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let loc = load(&s, &actor, &id).await?;
    Ok(Json(view(&s, &actor, loc)))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CreateBody {
    name: String,
    bucket_id: String,
    prefix: String,
    #[serde(default)]
    max_bytes: i64,
    #[serde(default)]
    max_age_secs: i64,
    #[serde(default)]
    metrics_url: String,
}

/// `POST /kv-cache` — register a bucket prefix as a KV-cache location. Deletes nothing.
pub(crate) async fn create_kv_cache(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<CreateBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, &actor, ROLE_OPERATOR)?;
    let name = body.name.trim().to_string();
    if name.is_empty() || name.len() > 128 {
        return Err(AppError::Validation("name must be 1-128 characters".into()));
    }
    validate_prefix(&body.prefix)?;
    validate_limits(body.max_bytes, body.max_age_secs)?;
    validate_metrics_url(&body.metrics_url)?;
    if !body.metrics_url.is_empty() {
        require_metrics_admin(&s, &actor)?;
    }
    let bucket = atlas_inventory::buckets::get_bucket(&s.pool, &body.bucket_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("bucket {}", body.bucket_id)))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &bucket.tenant_id,
        format!("bucket {}", body.bucket_id),
    )?;
    if bucket.external {
        return Err(AppError::Validation(
            "an external backup target cannot hold a KV cache".into(),
        ));
    }
    if bucket.state != "bound" {
        return Err(AppError::Validation("bucket is not bound".into()));
    }
    refuse_backup_bucket(&s, &bucket.id).await?;
    let overlaps = kv_cache::list(&s.pool).await?.into_iter().any(|l| {
        l.bucket_id == bucket.id
            && (l.prefix.starts_with(&body.prefix) || body.prefix.starts_with(&l.prefix))
    });
    let taken =
        || AppError::Conflict("the name is in use, or the prefix overlaps another location".into());
    if overlaps {
        return Err(taken());
    }
    let loc = KvCacheLocation {
        id: ids::kv_cache_id(),
        tenant_id: bucket.tenant_id,
        name,
        bucket_id: bucket.id,
        prefix: body.prefix,
        max_bytes: body.max_bytes,
        max_age_secs: body.max_age_secs,
        metrics_url: body.metrics_url,
        created_by: actor.id.clone(),
        created_at: String::new(),
    };
    if !kv_cache::insert(&s.pool, &loc).await? {
        return Err(taken());
    }
    audit(
        &s,
        &loc,
        &actor,
        "kv_cache.create",
        json!({ "bucket_id": loc.bucket_id, "prefix": loc.prefix }),
    )
    .await;
    let loc = load(&s, &actor, &loc.id).await?;
    Ok((StatusCode::CREATED, Json(view(&s, &actor, loc))))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UpdateBody {
    max_bytes: Option<i64>,
    max_age_secs: Option<i64>,
    metrics_url: Option<String>,
}

/// `PUT /kv-cache/{id}` — change the limits or the metrics endpoint; omitted fields are kept.
pub(crate) async fn update_kv_cache(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<UpdateBody>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, ROLE_OPERATOR)?;
    let loc = load(&s, &actor, &id).await?;
    let max_bytes = body.max_bytes.unwrap_or(loc.max_bytes);
    let max_age_secs = body.max_age_secs.unwrap_or(loc.max_age_secs);
    validate_limits(max_bytes, max_age_secs)?;
    let metrics_url = match body.metrics_url {
        Some(url) => {
            require_metrics_admin(&s, &actor)?;
            validate_metrics_url(&url)?;
            url
        }
        None => loc.metrics_url.clone(),
    };
    kv_cache::set_policy(&s.pool, &id, max_bytes, max_age_secs, &metrics_url).await?;
    audit(
        &s,
        &loc,
        &actor,
        "kv_cache.update",
        json!({ "max_bytes": max_bytes, "max_age_secs": max_age_secs }),
    )
    .await;
    let loc = load(&s, &actor, &id).await?;
    Ok(Json(view(&s, &actor, loc)))
}

/// `DELETE /kv-cache/{id}` — forget the location. Its objects stay.
pub(crate) async fn delete_kv_cache(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, ROLE_OPERATOR)?;
    let loc = load(&s, &actor, &id).await?;
    kv_cache::delete(&s.pool, &id).await?;
    audit(&s, &loc, &actor, "kv_cache.delete", json!({})).await;
    Ok(Json(json!({ "id": id, "deleted": true })))
}

/// List the location and plan its eviction.
async fn scan(
    s: &AppState,
    actor: &Actor,
    loc: &KvCacheLocation,
) -> AppResult<(S3Target, String, Plan, bool)> {
    // Re-checked on every use: the stored prefix is what bounds the deletes.
    validate_prefix(&loc.prefix)?;
    let bucket = atlas_inventory::buckets::get_bucket(&s.pool, &loc.bucket_id)
        .await?
        .and_then(|b| b.bucket_name)
        .ok_or_else(|| AppError::NotFound(format!("bucket {}", loc.bucket_id)))?;
    let s3 = bucket_s3_target(s, actor, &loc.bucket_id).await?;
    let (objects, truncated) = s3
        .list_objects_meta(Some(&loc.prefix), SCAN_LIMIT)
        .await
        .map_err(|e| AppError::Driver(e.to_string()))?;
    let plan = plan(&s3, &bucket, loc, objects, truncated, Utc::now());
    Ok((s3, bucket, plan, truncated))
}

/// `GET /kv-cache/{id}/usage` — what is under the prefix now, against its limits.
pub(crate) async fn kv_cache_usage(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let loc = load(&s, &actor, &id).await?;
    let (_, _, plan, truncated) = scan(&s, &actor, &loc).await?;
    Ok(Json(json!({
        "id": loc.id,
        "objects": plan.total_objects,
        "bytes": plan.total_bytes,
        "max_bytes": loc.max_bytes,
        "max_age_secs": loc.max_age_secs,
        "over_quota": loc.max_bytes > 0 && plan.total_bytes > loc.max_bytes as u64,
        "expired_objects": plan.expired_objects,
        "evictable_objects": plan.evict.len(),
        "evictable_bytes": bytes_of(&plan.evict),
        "skipped_objects": plan.skipped,
        "oldest_write": plan.oldest.map(|t| t.to_rfc3339()),
        "newest_write": plan.newest.map(|t| t.to_rfc3339()),
        "truncated": truncated,
    })))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CleanupBody {
    /// Delete. Without it the call only reports.
    #[serde(default)]
    apply: bool,
    /// Delete at most this many objects (1-1000).
    max_delete: Option<usize>,
}

/// `POST /kv-cache/{id}/cleanup` — evict by the location's limits. Dry run unless `apply`.
pub(crate) async fn kv_cache_cleanup(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<CleanupBody>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, ROLE_OPERATOR)?;
    let loc = load(&s, &actor, &id).await?;
    if loc.max_bytes == 0 && loc.max_age_secs == 0 {
        return Err(AppError::Validation(
            "set max_bytes or max_age_secs on the location first".into(),
        ));
    }
    let max_delete = body.max_delete.unwrap_or(MAX_DELETE);
    if !(1..=MAX_DELETE).contains(&max_delete) {
        return Err(AppError::Validation(format!(
            "max_delete must be between 1 and {MAX_DELETE}"
        )));
    }
    refuse_backup_bucket(&s, &loc.bucket_id).await?;
    let (s3, bucket, plan, truncated) = scan(&s, &actor, &loc).await?;
    let mut report = json!({
        "id": loc.id,
        "dry_run": !body.apply,
        "planned_objects": plan.evict.len(),
        "planned_bytes": bytes_of(&plan.evict),
        "sample_keys": plan.evict.iter().take(SAMPLE_KEYS).map(|o| &o.key).collect::<Vec<_>>(),
        "skipped_objects": plan.skipped,
        "truncated": truncated,
    });
    if body.apply {
        let (count, bytes, error) = evict(&s3, &bucket, &loc.prefix, &plan.evict, max_delete).await;
        report["deleted_objects"] = json!(count);
        report["deleted_bytes"] = json!(bytes);
        report["remaining_planned"] = json!(plan.evict.len() - count);
        report["error"] = json!(error);
        audit(
            &s,
            &loc,
            &actor,
            "kv_cache.cleanup",
            json!({ "prefix": loc.prefix, "deleted_objects": count, "deleted_bytes": bytes, "error": error }),
        )
        .await;
    }
    Ok(Json(report))
}

/// `GET /kv-cache/{id}/hit-rate` — from the engine's metrics, or `available: false`.
pub(crate) async fn kv_cache_hit_rate(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let loc = load(&s, &actor, &id).await?;
    if loc.metrics_url.is_empty() {
        return Ok(Json(unavailable(
            "no engine metrics_url is configured for this location",
        )));
    }
    Ok(Json(match fetch_metrics(&loc.metrics_url).await {
        Ok(text) => hit_rate_report(&text),
        // The reason can name internal hosts.
        Err(e) if confined_tenant(&s, &actor).is_none() => {
            unavailable(format!("engine metrics could not be read: {e}"))
        }
        Err(_) => unavailable("engine metrics could not be read"),
    }))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    fn location(prefix: &str, max_bytes: i64, max_age_secs: i64) -> KvCacheLocation {
        KvCacheLocation {
            id: "kvc_test".into(),
            tenant_id: "global".into(),
            name: "t".into(),
            bucket_id: "bkt_test".into(),
            prefix: prefix.into(),
            max_bytes,
            max_age_secs,
            metrics_url: String::new(),
            created_by: "test".into(),
            created_at: String::new(),
        }
    }

    fn object(key: &str, size: u64, age_secs: i64) -> ObjectMeta {
        ObjectMeta {
            key: key.into(),
            size,
            last_modified: (Utc::now() - chrono::Duration::seconds(age_secs)).to_rfc3339(),
        }
    }

    fn target(endpoint: &str) -> S3Target {
        S3Target::new(endpoint, "us-east-1", "bkt", "ak", "sk").unwrap()
    }

    #[test]
    fn prefixes_that_could_reach_outside_are_refused() {
        for bad in [
            "",
            "/",
            "kv",
            "/kv/",
            "kv//x/",
            "../",
            "kv/../",
            "./",
            "kv/./",
            "kv/%2e%2e/",
            "kv\\..\\",
            "kv/\n/",
        ] {
            assert!(validate_prefix(bad).is_err(), "{bad:?}");
        }
        for good in ["kv/", "kv/model@1/", "a/b.c/..d/"] {
            assert!(validate_prefix(good).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn keys_that_escape_the_prefix_are_never_deletable() {
        for endpoint in ["http://127.0.0.1:1", "http://127.0.0.1:1/base/"] {
            let s3 = target(endpoint);
            for bad in [
                "kv/../secret",
                "kv/a/../../secret",
                "kv/./../secret",
                "kv/..",
                "kv/.",
                "kv\\..\\secret",
                "kv/..\\secret",
                "kvx/a",
                "secret",
                "kv/",
                "kv/a\nb",
            ] {
                assert!(!deletable(&s3, "bkt", "kv/", bad), "{bad:?}");
            }
            for good in [
                "kv/a",
                "kv/org/model@0@0@ab",
                "kv/%2e%2e/a",
                "kv/a b?c#d",
                "kv/..a",
            ] {
                assert!(deletable(&s3, "bkt", "kv/", good), "{good:?}");
            }
        }
    }

    #[test]
    fn plan_evicts_expired_then_oldest_until_within_quota() {
        let s3 = target("http://127.0.0.1:1");
        let objects = vec![
            object("kv/new", 40, 10),
            object("kv/expired", 10, 1000),
            object("kv/older", 40, 300),
            object("kv/../outside", 5, 5000),
            ObjectMeta {
                key: "kv/no-time".into(),
                size: 5,
                last_modified: "yesterday".into(),
            },
        ];
        let keys = |p: &Plan| p.evict.iter().map(|o| o.key.clone()).collect::<Vec<_>>();
        let by_age = plan(
            &s3,
            "bkt",
            &location("kv/", 0, 600),
            objects.clone(),
            false,
            Utc::now(),
        );
        assert_eq!(keys(&by_age), ["kv/expired"]);
        assert_eq!(
            (by_age.total_objects, by_age.total_bytes, by_age.skipped),
            (5, 100, 2)
        );
        let both = plan(
            &s3,
            "bkt",
            &location("kv/", 50, 600),
            objects.clone(),
            false,
            Utc::now(),
        );
        assert_eq!(keys(&both), ["kv/expired", "kv/older"]);
        // A partial listing does not know which objects are oldest.
        let partial = plan(
            &s3,
            "bkt",
            &location("kv/", 50, 0),
            objects,
            true,
            Utc::now(),
        );
        assert!(partial.evict.is_empty());
    }

    /// Records the path of every DELETE; answers 204.
    async fn recording_s3() -> (String, Arc<Mutex<Vec<String>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let log = log.clone();
            async move {
                log.lock()
                    .unwrap()
                    .push(format!("{} {}", req.method(), req.uri().path()));
                StatusCode::NO_CONTENT
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, seen)
    }

    #[tokio::test]
    async fn evict_sends_deletes_only_under_the_prefix_and_honours_the_cap() {
        let (url, seen) = recording_s3().await;
        let s3 = target(&url);
        let planned = vec![
            object("kv/a", 1, 9),
            object("kv/b", 2, 8),
            object("kv/c", 3, 7),
        ];
        let done = evict(&s3, "bkt", "kv/", &planned, 2).await;
        assert_eq!(done, (2, 3, None));
        assert_eq!(
            *seen.lock().unwrap(),
            ["DELETE /bkt/kv/a", "DELETE /bkt/kv/b"]
        );

        seen.lock().unwrap().clear();
        let hostile = vec![object("kv/../secret", 1, 9)];
        let (count, _, error) = evict(&s3, "bkt", "kv/", &hostile, 10).await;
        assert_eq!(count, 0);
        assert!(error.unwrap().contains("refused"));
        assert!(seen.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn listed_keys_are_decoded_once() {
        let app = axum::Router::new().fallback(|| async {
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
             <Name>bkt</Name><Prefix>kv%2F</Prefix><KeyCount>2</KeyCount><MaxKeys>1000</MaxKeys>\
             <EncodingType>url</EncodingType><IsTruncated>false</IsTruncated>\
             <Contents><Key>kv%2Fa%252F..%252Fb</Key><Size>3</Size>\
             <LastModified>2026-01-01T00:00:00.000Z</LastModified></Contents>\
             <Contents><Key>kv%2Fc</Key><Size>4</Size>\
             <LastModified>2026-01-02T00:00:00.000Z</LastModified></Contents>\
             </ListBucketResult>"
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let s3 = target(&format!("http://{}", listener.local_addr().unwrap()));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let (objects, truncated) = s3.list_objects_meta(Some("kv/"), 10).await.unwrap();
        let keys: Vec<_> = objects.iter().map(|o| o.key.as_str()).collect();
        assert_eq!(keys, ["kv/a%2F..%2Fb", "kv/c"]);
        assert!(!truncated);
        let (objects, truncated) = s3.list_objects_meta(Some("kv/"), 1).await.unwrap();
        assert_eq!((objects.len(), truncated), (1, true));
    }

    #[test]
    fn hit_rate_comes_only_from_engine_counters() {
        let text = "# TYPE vllm:external_prefix_cache_queries_total counter\n\
            vllm:external_prefix_cache_queries_total{engine=\"0\",model_name=\"m\"} 100.0\n\
            vllm:external_prefix_cache_queries_total{engine=\"1\",model_name=\"m\"} 100.0\n\
            vllm:external_prefix_cache_queries_created{engine=\"0\",model_name=\"m\"} 1.7e9\n\
            vllm:external_prefix_cache_hits_total{engine=\"0\",model_name=\"m\"} 50.0\n\
            vllm:prefix_cache_hits_total{engine=\"0\",model_name=\"m\"} 999.0\n";
        let report = hit_rate_report(text);
        assert_eq!(report["queried_tokens"], 200.0);
        assert_eq!(report["hit_rate"], 0.25);

        let idle =
            "vllm:external_prefix_cache_queries_total 0\nvllm:external_prefix_cache_hits_total 0\n";
        assert!(hit_rate_report(idle)["hit_rate"].is_null());

        let other = hit_rate_report("vllm:prefix_cache_hits_total 3\n");
        assert_eq!(other["available"], false);
        assert!(other.get("hit_rate").is_none());
    }

    #[tokio::test]
    async fn metrics_fetch_refuses_link_local_addresses() {
        let err = fetch_metrics("http://169.254.169.254/latest")
            .await
            .unwrap_err();
        assert!(err.contains("allowed address"), "{err}");
    }
}
