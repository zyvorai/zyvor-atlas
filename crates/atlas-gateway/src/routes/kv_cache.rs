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
//!
//! Cleanup can also run on a schedule (per location, off by default). That is not enforcement:
//! engines write straight to S3, so the only hard cap is the RGW quota of the whole bucket, which
//! the `hard-limit` handlers set and read back.

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Extension, Json,
};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use atlas_common::{config::CephDriverMode, ids, AppError, AppResult};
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
/// Bounds of a location's scheduled cleanup interval.
const MIN_INTERVAL_SECS: i64 = 300;
const MAX_INTERVAL_SECS: i64 = 30 * 24 * 3600;
/// How often the schedule is checked for due locations.
const SCHEDULE_TICK: Duration = Duration::from_secs(60);
const SCHEDULE_ACTOR: &str = "system:kv-cache-cleanup";
/// RGW may round a quota up to its 4 KiB accounting unit.
const QUOTA_ROUNDING: u64 = 4096;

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
        auto_cleanup: false,
        cleanup_interval_secs: 3600,
        schedule_anchor_at: String::new(),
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
    auto_cleanup: Option<bool>,
    cleanup_interval_secs: Option<i64>,
}

/// `PUT /kv-cache/{id}` — change the limits, the schedule or the metrics endpoint; omitted fields
/// are kept.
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
    let auto_cleanup = body.auto_cleanup.unwrap_or(loc.auto_cleanup);
    let interval = body
        .cleanup_interval_secs
        .unwrap_or(loc.cleanup_interval_secs);
    if !(MIN_INTERVAL_SECS..=MAX_INTERVAL_SECS).contains(&interval) {
        return Err(AppError::Validation(format!(
            "cleanup_interval_secs must be between {MIN_INTERVAL_SECS} and {MAX_INTERVAL_SECS}"
        )));
    }
    if auto_cleanup && max_bytes == 0 && max_age_secs == 0 {
        return Err(AppError::Validation(
            "scheduled cleanup needs max_bytes or max_age_secs".into(),
        ));
    }
    if auto_cleanup && !loc.auto_cleanup {
        refuse_backup_bucket(&s, &loc.bucket_id).await?;
    }
    // Switching the schedule on starts its clock, so the first run is one interval away.
    let anchor = if auto_cleanup && !loc.auto_cleanup {
        Utc::now().to_rfc3339()
    } else {
        loc.schedule_anchor_at.clone()
    };
    kv_cache::set_policy(&s.pool, &id, max_bytes, max_age_secs, &metrics_url).await?;
    kv_cache::set_schedule(&s.pool, &id, auto_cleanup, interval, &anchor).await?;
    audit(
        &s,
        &loc,
        &actor,
        "kv_cache.update",
        json!({
            "max_bytes": max_bytes, "max_age_secs": max_age_secs,
            "auto_cleanup": auto_cleanup, "cleanup_interval_secs": interval,
        }),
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
    let (plan, truncated) = list_plan(&s3, &bucket, loc).await?;
    Ok((s3, bucket, plan, truncated))
}

async fn list_plan(s3: &S3Target, bucket: &str, loc: &KvCacheLocation) -> AppResult<(Plan, bool)> {
    let (objects, truncated) = s3
        .list_objects_meta(Some(&loc.prefix), SCAN_LIMIT)
        .await
        .map_err(|e| AppError::Driver(e.to_string()))?;
    let plan = plan(s3, bucket, loc, objects, truncated, Utc::now());
    Ok((plan, truncated))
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

// ---- scheduled cleanup ----

/// Whether the location's schedule asks for a run at `now`.
fn due(loc: &KvCacheLocation, now: DateTime<Utc>) -> bool {
    if !loc.auto_cleanup || (loc.max_bytes == 0 && loc.max_age_secs == 0) {
        return false;
    }
    let Ok(anchor) = DateTime::parse_from_rfc3339(&loc.schedule_anchor_at) else {
        return true;
    };
    (now - anchor.with_timezone(&Utc)).num_seconds()
        >= loc.cleanup_interval_secs.max(MIN_INTERVAL_SECS)
}

/// Start the scheduled-cleanup worker. Only the leader replica runs it.
pub(crate) fn spawn_scheduled_cleanup(s: AppState, is_leader: Arc<AtomicBool>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SCHEDULE_TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            if is_leader.load(Ordering::Relaxed) {
                run_due_cleanups(&s).await;
            }
        }
    });
}

async fn run_due_cleanups(s: &AppState) {
    let locations = match kv_cache::list(&s.pool).await {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("kv cache schedule: {e:#}");
            return;
        }
    };
    for loc in locations {
        // Read per location: an earlier one may have taken a long time.
        let now = Utc::now();
        if !due(&loc, now) {
            continue;
        }
        match kv_cache::claim_cleanup(&s.pool, &loc.id, &loc.schedule_anchor_at, &now.to_rfc3339())
            .await
        {
            Ok(true) => {}
            Ok(false) => continue,
            Err(e) => {
                tracing::warn!(kv_cache = %loc.id, "claim scheduled cleanup: {e:#}");
                continue;
            }
        }
        if let Err(e) = scheduled_cleanup(s, &loc).await {
            tracing::warn!(kv_cache = %loc.id, "scheduled cleanup: {e}");
            audit(
                s,
                &loc,
                &schedule_actor(),
                "kv_cache.cleanup",
                json!({ "trigger": "schedule", "prefix": loc.prefix, "error": e.to_string() }),
            )
            .await;
        }
    }
}

fn schedule_actor() -> Actor {
    Actor {
        id: SCHEDULE_ACTOR.into(),
        role: "admin".into(),
        tenant_id: "global".into(),
        tools: Vec::new(),
        scope: None,
        workspace_bytes: None,
        jti: String::new(),
    }
}

async fn scheduled_cleanup(s: &AppState, loc: &KvCacheLocation) -> AppResult<()> {
    validate_prefix(&loc.prefix)?;
    refuse_backup_bucket(s, &loc.bucket_id).await?;
    let bucket = atlas_inventory::buckets::get_bucket(&s.pool, &loc.bucket_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("bucket {}", loc.bucket_id)))?;
    // The worker acts as the platform, so it checks ownership itself.
    if bucket.tenant_id != loc.tenant_id {
        return Err(AppError::Conflict(
            "the bucket no longer belongs to the location's tenant".into(),
        ));
    }
    let name = bucket
        .bucket_name
        .ok_or_else(|| AppError::NotFound(format!("bucket {}", loc.bucket_id)))?;
    let s3 = bucket_s3_target(s, &schedule_actor(), &loc.bucket_id).await?;
    clean_unattended(s, &s3, &name, loc).await
}

/// One scheduled run over an already resolved bucket.
async fn clean_unattended(
    s: &AppState,
    s3: &S3Target,
    bucket: &str,
    loc: &KvCacheLocation,
) -> AppResult<()> {
    let (plan, truncated) = list_plan(s3, bucket, loc).await?;
    if plan.evict.is_empty() {
        return Ok(());
    }
    // Listing can take a while: stop if the location was removed, opted out or changed meanwhile.
    let unchanged = kv_cache::get(&s.pool, &loc.id).await?.is_some_and(|now| {
        now.auto_cleanup
            && now.bucket_id == loc.bucket_id
            && now.prefix == loc.prefix
            && now.max_bytes == loc.max_bytes
            && now.max_age_secs == loc.max_age_secs
    });
    if !unchanged {
        return Ok(());
    }
    refuse_backup_bucket(s, &loc.bucket_id).await?;
    // Nothing is deleted unattended unless the intent is on record.
    atlas_inventory::audit::record(
        &s.pool,
        Some(&loc.tenant_id),
        SCHEDULE_ACTOR,
        "kv_cache.cleanup.started",
        "kv_cache",
        &loc.id,
        "accepted",
        Some(json!({
            "trigger": "schedule",
            "prefix": loc.prefix,
            "planned_objects": plan.evict.len(),
            "planned_bytes": bytes_of(&plan.evict),
            "max_delete": MAX_DELETE,
        })),
        None,
    )
    .await?;
    let (count, bytes, error) = evict(s3, bucket, &loc.prefix, &plan.evict, MAX_DELETE).await;
    audit(
        s,
        loc,
        &schedule_actor(),
        "kv_cache.cleanup",
        json!({
            "trigger": "schedule",
            "prefix": loc.prefix,
            "deleted_objects": count,
            "deleted_bytes": bytes,
            "remaining_planned": plan.evict.len() - count,
            "truncated": truncated,
            "error": error,
        }),
    )
    .await;
    Ok(())
}

// ---- hard limit (RGW bucket quota) ----

/// The bucket quota out of `radosgw-admin bucket stats`: whether it is on, and its size cap.
fn parse_bucket_quota(stats: &Value) -> (bool, Option<u64>) {
    let quota = &stats["bucket_quota"];
    let enabled = quota["enabled"].as_bool().unwrap_or(false);
    // RGW reports -1 for "no limit".
    let max_size = quota["max_size"]
        .as_i64()
        .filter(|v| *v > 0)
        .map(|v| v as u64);
    (enabled, max_size)
}

/// The RGW bucket behind a location, or why no quota can apply to it.
async fn quota_bucket(s: &AppState, loc: &KvCacheLocation) -> AppResult<Result<String, String>> {
    let bucket = atlas_inventory::buckets::get_bucket(&s.pool, &loc.bucket_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("bucket {}", loc.bucket_id)))?;
    // A bucket without a backend id predates the column and is on Ceph.
    if bucket
        .backend_id
        .as_deref()
        .is_some_and(|b| b != super::util::CEPH_BACKEND_ID)
    {
        return Ok(Err("the bucket is not on Ceph RGW".into()));
    }
    if s.config.ceph_driver_mode == CephDriverMode::Fake {
        return Ok(Err(
            "the Ceph driver is in fake mode: there is no RGW to hold a quota".into(),
        ));
    }
    Ok(match bucket.bucket_name.filter(|n| !n.is_empty()) {
        Some(name) if bucket.state == "bound" && bucket.tenant_id == loc.tenant_id => Ok(name),
        _ => Err("the bucket is not bound".into()),
    })
}

async fn live_quota(bucket: &str) -> Result<(bool, Option<u64>), String> {
    atlas_driver_ceph::radosgw_admin_json(&["bucket", "stats", "--bucket", bucket])
        .await
        .map(|stats| parse_bucket_quota(&stats))
        .map_err(|e| e.to_string())
}

fn quota_report(quota: Result<(bool, Option<u64>), String>) -> Value {
    match quota {
        Ok((enabled, max_size)) => {
            let enforced = enabled && max_size.is_some();
            json!({
                "enforced": enforced,
                "mechanism": enforced.then_some("rgw_bucket_quota"),
                "scope": "bucket",
                "max_size_bytes": max_size.filter(|_| enabled),
                "note": "RGW refuses writes to the whole bucket over this size; it may overshoot briefly, and it is not a per-prefix limit.",
            })
        }
        Err(reason) => json!({ "enforced": false, "mechanism": Value::Null, "reason": reason }),
    }
}

/// `GET /kv-cache/{id}/hard-limit` — what, if anything, stops writes, read live from RGW.
pub(crate) async fn get_kv_cache_hard_limit(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let loc = load(&s, &actor, &id).await?;
    let quota = match quota_bucket(&s, &loc).await? {
        Ok(name) => live_quota(&name).await.map_err(|e| {
            // The reason can name internal hosts.
            if confined_tenant(&s, &actor).is_none() {
                format!("the bucket quota could not be read: {e}")
            } else {
                "the bucket quota could not be read".into()
            }
        }),
        Err(reason) => Err(reason),
    };
    Ok(Json(quota_report(quota)))
}

/// A quota changes what every writer to the bucket can do, so it is for platform admins.
fn require_quota_admin(s: &AppState, actor: &Actor) -> AppResult<()> {
    crate::auth::require_role(s.config.auth_required, actor, ROLE_ADMIN)?;
    super::util::require_platform(s, actor, "change a bucket quota")
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HardLimitBody {
    max_bytes: i64,
}

/// `PUT /kv-cache/{id}/hard-limit` — set the RGW quota of the location's bucket and verify it.
pub(crate) async fn set_kv_cache_hard_limit(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<HardLimitBody>,
) -> AppResult<Json<Value>> {
    require_quota_admin(&s, &actor)?;
    let loc = load(&s, &actor, &id).await?;
    if body.max_bytes <= 0 || body.max_bytes < loc.max_bytes {
        return Err(AppError::Validation(
            "max_bytes must be positive and no smaller than the location's cleanup max_bytes"
                .into(),
        ));
    }
    // Backup writes to a capped bucket would fail.
    refuse_backup_bucket(&s, &loc.bucket_id).await?;
    let others = kv_cache::list(&s.pool)
        .await?
        .into_iter()
        .any(|l| l.bucket_id == loc.bucket_id && l.id != loc.id);
    if others {
        return Err(AppError::Conflict(
            "the bucket holds other KV-cache locations and a quota would cap them together".into(),
        ));
    }
    let name = quota_bucket(&s, &loc).await?.map_err(AppError::Conflict)?;
    let size = body.max_bytes.to_string();
    let set = atlas_driver_ceph::radosgw_bucket_quota(&name, None, Some(&size)).await;
    let live = match set {
        Ok(()) => live_quota(&name).await,
        Err(e) => Err(e.to_string()),
    };
    let wanted = body.max_bytes as u64;
    let error = match &live {
        Ok((true, Some(got))) if *got >= wanted && *got - wanted < QUOTA_ROUNDING => None,
        Ok(_) => Some("RGW does not report the requested quota".to_string()),
        Err(e) => Some(e.clone()),
    };
    audit(
        &s,
        &loc,
        &actor,
        "kv_cache.hard_limit.set",
        json!({ "bucket_id": loc.bucket_id, "max_bytes": body.max_bytes, "error": error }),
    )
    .await;
    match error {
        Some(e) => Err(AppError::Driver(format!("hard limit not in effect: {e}"))),
        None => Ok(Json(quota_report(live))),
    }
}

/// `DELETE /kv-cache/{id}/hard-limit` — switch the bucket's quota off, including one set when the
/// bucket was created.
pub(crate) async fn delete_kv_cache_hard_limit(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    require_quota_admin(&s, &actor)?;
    let loc = load(&s, &actor, &id).await?;
    let name = quota_bucket(&s, &loc).await?.map_err(AppError::Conflict)?;
    let done = atlas_driver_ceph::radosgw_bucket_quota_disable(&name).await;
    let error = done.as_ref().err().map(ToString::to_string);
    audit(
        &s,
        &loc,
        &actor,
        "kv_cache.hard_limit.remove",
        json!({ "bucket_id": loc.bucket_id, "error": error }),
    )
    .await;
    done.map_err(|e| AppError::Driver(e.to_string()))?;
    Ok(Json(quota_report(live_quota(&name).await)))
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
            auto_cleanup: false,
            cleanup_interval_secs: 3600,
            schedule_anchor_at: String::new(),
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

    async fn state() -> AppState {
        let db = std::env::temp_dir().join(format!("atlas-{}.db", ids::kv_cache_id()));
        let mut config = atlas_common::Config::from_env();
        config.database_url = format!("sqlite://{}?mode=rwc", db.display());
        config.kubeconfig_path = None;
        config.auth_required = false;
        crate::startup::build_state(
            config,
            crate::startup::BuildOptions {
                enable_k8s: false,
                initial_discovery: false,
                enable_monitor: false,
            },
        )
        .await
        .unwrap()
    }

    /// Lists `count` objects under `kv/`, all written long ago, and records every DELETE.
    async fn listing_s3(count: usize) -> (String, Arc<Mutex<Vec<String>>>) {
        let contents: String = (0..count)
            .map(|i| {
                format!(
                    "<Contents><Key>kv%2F{i:05}</Key><Size>1</Size>\
                     <LastModified>2020-01-01T00:00:00.000Z</LastModified></Contents>"
                )
            })
            .collect();
        let listing = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <ListBucketResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
             <Name>bkt</Name><Prefix>kv%2F</Prefix><KeyCount>{count}</KeyCount>\
             <MaxKeys>5000</MaxKeys><EncodingType>url</EncodingType>\
             <IsTruncated>false</IsTruncated>{contents}</ListBucketResult>"
        );
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let app = axum::Router::new().fallback(move |req: axum::extract::Request| {
            let (log, listing) = (log.clone(), listing.clone());
            async move {
                if req.method() == axum::http::Method::DELETE {
                    log.lock().unwrap().push(req.uri().path().to_string());
                    (StatusCode::NO_CONTENT, String::new())
                } else {
                    (StatusCode::OK, listing)
                }
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, seen)
    }

    async fn stored(s: &AppState, auto_cleanup: bool) -> KvCacheLocation {
        let loc = location("kv/", 0, 600);
        assert!(kv_cache::insert(&s.pool, &loc).await.unwrap());
        kv_cache::set_schedule(&s.pool, &loc.id, auto_cleanup, 3600, "")
            .await
            .unwrap();
        kv_cache::get(&s.pool, &loc.id).await.unwrap().unwrap()
    }

    async fn audit_actions(s: &AppState) -> Vec<String> {
        atlas_inventory::audit::list(&s.pool, None, None, Some("kv_cache"), None, 100)
            .await
            .unwrap()
            .iter()
            .map(|r| r["action"].as_str().unwrap().to_string())
            .collect()
    }

    #[test]
    fn a_run_is_due_only_when_opted_in_limited_and_past_the_interval() {
        let now = Utc::now();
        let ago = |secs| (now - chrono::Duration::seconds(secs)).to_rfc3339();
        let mut loc = location("kv/", 0, 600);
        assert!(!due(&loc, now), "off by default");
        loc.auto_cleanup = true;
        loc.schedule_anchor_at = ago(3599);
        assert!(!due(&loc, now));
        loc.schedule_anchor_at = ago(3600);
        assert!(due(&loc, now));
        loc.max_age_secs = 0;
        assert!(!due(&loc, now), "no limit, nothing to clean by");
    }

    #[tokio::test]
    async fn a_scheduled_run_is_capped_audited_and_claimed_once() {
        let s = state().await;
        let loc = stored(&s, true).await;
        let now = Utc::now().to_rfc3339();
        assert!(kv_cache::claim_cleanup(&s.pool, &loc.id, "", &now)
            .await
            .unwrap());
        assert!(!kv_cache::claim_cleanup(&s.pool, &loc.id, "", &now)
            .await
            .unwrap());

        let (url, seen) = listing_s3(MAX_DELETE + 5).await;
        clean_unattended(&s, &target(&url), "bkt", &loc)
            .await
            .unwrap();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), MAX_DELETE);
        assert!(seen.iter().all(|p| p.starts_with("/bkt/kv/")));
        let mut actions = audit_actions(&s).await;
        actions.sort();
        assert_eq!(actions, ["kv_cache.cleanup", "kv_cache.cleanup.started"]);
    }

    #[tokio::test]
    async fn a_scheduled_run_deletes_nothing_once_opted_out_changed_or_removed() {
        let s = state().await;
        let mut stale = stored(&s, false).await;
        // What the worker read before the location was switched off.
        stale.auto_cleanup = true;
        assert!(!kv_cache::claim_cleanup(&s.pool, &stale.id, "", "now")
            .await
            .unwrap());
        let (url, seen) = listing_s3(3).await;
        let s3 = target(&url);
        clean_unattended(&s, &s3, "bkt", &stale).await.unwrap();

        kv_cache::set_schedule(&s.pool, &stale.id, true, 3600, "")
            .await
            .unwrap();
        kv_cache::set_policy(&s.pool, &stale.id, 0, 10_000_000_000, "")
            .await
            .unwrap();
        clean_unattended(&s, &s3, "bkt", &stale).await.unwrap();

        kv_cache::delete(&s.pool, &stale.id).await.unwrap();
        clean_unattended(&s, &s3, "bkt", &stale).await.unwrap();
        assert!(seen.lock().unwrap().is_empty());
        assert!(audit_actions(&s).await.is_empty());
    }

    #[tokio::test]
    async fn a_scheduled_run_refuses_a_backup_bucket_and_records_the_failure() {
        let s = state().await;
        let loc = stored(&s, true).await;
        atlas_inventory::buckets::insert_bucket(
            &s.pool,
            &loc.bucket_id,
            "global",
            "kv",
            "bkd_ceph_lab",
            "rook-ceph",
            "kv",
            "zyvor-rgw-bucket",
        )
        .await
        .unwrap();
        atlas_inventory::backups::insert_backup(
            &s.pool,
            "bak_1",
            "global",
            "vol_1",
            None,
            &loc.bucket_id,
            "kv/x",
            "raw",
            &json!({}),
        )
        .await
        .unwrap();
        assert!(matches!(
            scheduled_cleanup(&s, &loc).await,
            Err(AppError::Conflict(_))
        ));
        run_due_cleanups(&s).await;
        let rows = atlas_inventory::audit::list(&s.pool, None, None, Some("kv_cache"), None, 10)
            .await
            .unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0]["status"], "failed");
    }

    #[test]
    fn a_quota_counts_only_when_rgw_has_it_enabled_with_a_size() {
        let quota = |enabled: bool, size: i64| {
            quota_report(Ok(parse_bucket_quota(
                &json!({ "bucket_quota": { "enabled": enabled, "max_size": size } }),
            )))
        };
        assert_eq!(quota(true, 1024)["enforced"], true);
        assert_eq!(quota(true, 1024)["max_size_bytes"], 1024);
        assert_eq!(quota(false, 1024)["enforced"], false);
        assert_eq!(quota(true, -1)["enforced"], false);
        assert_eq!(
            quota_report(Ok(parse_bucket_quota(&json!({}))))["enforced"],
            false
        );
        assert_eq!(quota_report(Err("x".into()))["enforced"], false);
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
