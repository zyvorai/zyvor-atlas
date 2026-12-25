// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
use axum::{
    body::Bytes,
    extract::{Path, Query, RawQuery, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Extension, Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use atlas_common::{ids, AppError, AppResult};
use atlas_jobs::JobSpec;

use super::util::{accepted, admit_capacity, enqueue_claimed, CEPH_BACKEND_ID};
use super::volumes::ForceParams;
use crate::auth::Actor;
use crate::state::AppState;

// ---- object storage (buckets) ----

pub(crate) async fn list_buckets(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> AppResult<Json<Value>> {
    let mut items = atlas_inventory::buckets::list_buckets(&s.pool).await?;
    if let Some(t) = crate::auth::tenant_scope(s.config.auth_required, &actor) {
        items.retain(|b| b.tenant_id == t);
    }
    Ok(Json(json!(items)))
}

pub(crate) async fn get_bucket(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let b = atlas_inventory::buckets::get_bucket(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("bucket {id}")))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &b.tenant_id,
        format!("bucket {id}"),
    )?;
    Ok(Json(json!(b)))
}

/// `GET /buckets/{id}/stats` — RGW usage + quota for the bucket (via `radosgw-admin bucket stats`).
/// Soft-fails on timeout/driver errors so the console can show "unavailable" instead of hanging.
/// Fake mode: no `radosgw-admin` binary in the image — there's no persisted usage/quota to read
/// back either (unlike RBD images/snapshots, buckets don't cache stats in inventory), so report a
/// zeroed-but-available stub instead of shelling out and failing.
pub(crate) async fn bucket_stats(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    use atlas_common::config::CephDriverMode;

    let b = atlas_inventory::buckets::get_bucket(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("bucket {id}")))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &b.tenant_id,
        format!("bucket {id}"),
    )?;
    let name = b
        .bucket_name
        .ok_or_else(|| AppError::Validation("bucket has no bucket_name".into()))?;

    if b.external {
        return Ok(Json(json!({
            "bucket_id": id, "bucket": name, "available": false,
            "reason": "usage is not read from external backup targets",
        })));
    }

    if b.backend_id.as_deref() == Some(crate::startup::RUSTFS_BACKEND_ID) {
        return Ok(Json(json!({
            "bucket_id": id, "bucket": name, "available": false,
            "reason": "this bucket was provisioned on the retired RustFS backend; migrate to Ceph RGW",
        })));
    }

    if s.config.ceph_driver_mode == CephDriverMode::Fake {
        return Ok(Json(json!({
            "bucket_id": id, "bucket": name, "available": true,
            "num_objects": 0, "size_bytes": 0, "quota": Value::Null,
        })));
    }

    let timed = tokio::time::timeout(
        std::time::Duration::from_secs(12),
        atlas_driver_ceph::radosgw_admin_json(&["bucket", "stats", "--bucket", &name]),
    )
    .await;
    let stats = match timed {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => {
            return Ok(Json(json!({
                "bucket_id": id, "bucket": name, "available": false,
                "reason": e.to_string(),
            })));
        }
        Err(_) => {
            return Ok(Json(json!({
                "bucket_id": id, "bucket": name, "available": false,
                "reason": "stats timed out",
            })));
        }
    };
    let main = stats
        .get("usage")
        .and_then(|u| u.get("rgw.main"))
        .cloned()
        .unwrap_or(Value::Null);
    Ok(Json(json!({
        "bucket_id": id, "bucket": name, "available": true,
        "num_objects": main.get("num_objects").cloned().unwrap_or(json!(0)),
        "size_bytes": main.get("size_actual").cloned().unwrap_or(json!(0)),
        "quota": stats.get("bucket_quota").cloned().unwrap_or(Value::Null)
    })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct PrefixQuery {
    prefix: Option<String>,
}

#[derive(serde::Deserialize)]
pub(crate) struct ObjectKeyQuery {
    key: Option<String>,
    ttl_secs: Option<u64>,
}

/// Build an `S3Target` for a bound bucket, reading the OBC credentials from its in-cluster
/// Secret. The endpoint prefers `rgw_public_endpoint` (the browser-reachable URL) so presigned
/// upload/download URLs it mints are usable from outside the cluster. Shared by every object op —
/// enforcing tenant scoping here, once, covers every caller (list/upload-url/download-url/
/// delete/prune) instead of repeating the check at each route handler.
pub(crate) async fn bucket_s3_target(
    s: &AppState,
    actor: &Actor,
    id: &str,
) -> AppResult<atlas_driver_rgw::S3Target> {
    let b = atlas_inventory::buckets::get_bucket(&s.pool, id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("bucket {id}")))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        actor,
        &b.tenant_id,
        format!("bucket {id}"),
    )?;
    if b.external {
        return Err(AppError::Validation(
            "an external backup target only holds Atlas backups; manage other objects with the \
             provider's own tools"
                .into(),
        ));
    }
    if b.state != "bound" {
        return Err(AppError::Validation("bucket is not bound".into()));
    }
    let k8s = s
        .k8s
        .as_ref()
        .ok_or_else(|| AppError::Driver("no reachable Kubernetes cluster".into()))?;
    let ns = b.namespace.clone().unwrap_or_else(|| "rook-ceph".into());
    let secret_ref = b
        .secret_ref
        .clone()
        .ok_or_else(|| AppError::Validation("bucket has no secret".into()))?;
    let secret = k8s
        .get_secret(&ns, &secret_ref)
        .await
        .map_err(|e| AppError::Driver(e.to_string()))?
        .ok_or_else(|| AppError::NotFound(format!("bucket secret {secret_ref}")))?;
    let access = secret
        .get("AWS_ACCESS_KEY_ID")
        .ok_or_else(|| AppError::Internal("bucket secret missing AWS_ACCESS_KEY_ID".into()))?;
    let secret_key = secret
        .get("AWS_SECRET_ACCESS_KEY")
        .ok_or_else(|| AppError::Internal("bucket secret missing AWS_SECRET_ACCESS_KEY".into()))?;
    // `rgw_public_endpoint` is a browser-reachable override for Ceph RGW specifically (so
    // presigned URLs work from outside the cluster).
    let endpoint = s
        .config
        .rgw_public_endpoint
        .clone()
        .or(b.endpoint)
        .unwrap_or_default();
    atlas_driver_rgw::S3Target::new(
        &endpoint,
        &b.region.unwrap_or_else(|| "us-east-1".into()),
        &b.bucket_name.unwrap_or_default(),
        access,
        secret_key,
    )
    .map_err(|e| AppError::Driver(e.to_string()))
}

/// Bucket-level S3 subresources the console's per-bucket Settings panel reads/writes — a bare
/// `?<name>` query, no value, matching S3's own convention for all of these. Deliberately narrow
/// (only what the console actually calls) rather than every subresource S3 defines.
const BUCKET_SUBRESOURCES: [&str; 5] = [
    "versioning",
    "lifecycle",
    "policy",
    "object-lock",
    "versions",
];

fn require_subresource(raw: Option<String>) -> AppResult<String> {
    let sub = raw.unwrap_or_default();
    if BUCKET_SUBRESOURCES.contains(&sub.as_str()) {
        Ok(sub)
    } else {
        Err(AppError::Validation(format!(
            "unsupported bucket subresource {sub:?}"
        )))
    }
}

/// Forwards the backend's own status/content-type/body verbatim — this proxy signs and routes
/// the request but never reinterprets an S3-compatible server's XML/JSON response.
fn subresource_response(
    status: u16,
    content_type: Option<&str>,
    body: String,
) -> AppResult<Response> {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut headers = HeaderMap::new();
    if let Some(ct) = content_type {
        if let Ok(v) = ct.parse() {
            headers.insert(header::CONTENT_TYPE, v);
        }
    }
    Ok((status, headers, body).into_response())
}

/// `GET /buckets/{id}/subresource?<name>` — read a bucket-level S3 subresource (versioning,
/// lifecycle, policy, object-lock, versions) from whichever backend actually owns the bucket.
/// A backend-agnostic admin proxy: works for Ceph RGW and any bring-your-own
/// S3 bucket, since it signs through the bucket's own resolved `S3Target`.
pub(crate) async fn bucket_subresource_get(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> AppResult<Response> {
    let sub = require_subresource(raw)?;
    let s3 = bucket_s3_target(&s, &actor, &id).await?;
    let (status, body) = s3
        .get_bucket_subresource(&sub)
        .await
        .map_err(|e| AppError::Driver(e.to_string()))?;
    subresource_response(status, Some("application/xml"), body)
}

/// `PUT /buckets/{id}/subresource?<name>` — write a bucket-level S3 subresource. Every write is
/// audited; the body is forwarded to the backend unparsed (XML for versioning/lifecycle/
/// object-lock, JSON for policy).
pub(crate) async fn bucket_subresource_put(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
    headers: HeaderMap,
    body: Bytes,
) -> AppResult<Response> {
    let sub = require_subresource(raw)?;
    let s3 = bucket_s3_target(&s, &actor, &id).await?;
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/xml")
        .to_string();
    let (status, resp_body) = s3
        .put_bucket_subresource(&sub, &content_type, body.to_vec())
        .await
        .map_err(|e| AppError::Driver(e.to_string()))?;
    let _ = atlas_inventory::audit::record(
        &s.pool,
        None,
        &actor.id,
        "bucket.subresource.put",
        "bucket",
        &id,
        if (200..300).contains(&status) {
            "ok"
        } else {
            "failed"
        },
        Some(json!({ "subresource": sub })),
        None,
    )
    .await;
    subresource_response(status, Some(&content_type), resp_body)
}

/// `DELETE /buckets/{id}/subresource?<name>` — clear a bucket-level S3 subresource (e.g. remove a
/// lifecycle config or bucket policy).
pub(crate) async fn bucket_subresource_delete(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    RawQuery(raw): RawQuery,
) -> AppResult<Response> {
    let sub = require_subresource(raw)?;
    let s3 = bucket_s3_target(&s, &actor, &id).await?;
    let (status, body) = s3
        .delete_bucket_subresource(&sub)
        .await
        .map_err(|e| AppError::Driver(e.to_string()))?;
    let _ = atlas_inventory::audit::record(
        &s.pool,
        None,
        &actor.id,
        "bucket.subresource.delete",
        "bucket",
        &id,
        if (200..300).contains(&status) {
            "ok"
        } else {
            "failed"
        },
        Some(json!({ "subresource": sub })),
        None,
    )
    .await;
    subresource_response(status, Some("application/xml"), body)
}

/// `GET /buckets/{id}/objects[?prefix=]` — list objects in the bucket over S3 (creds in-cluster).
pub(crate) async fn bucket_objects(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Query(q): Query<PrefixQuery>,
) -> AppResult<Json<Value>> {
    let s3 = bucket_s3_target(&s, &actor, &id).await?;
    let objects = s3
        .list_objects(q.prefix.as_deref())
        .await
        .map_err(|e| AppError::Driver(e.to_string()))?;
    let items: Vec<Value> = objects
        .into_iter()
        .map(|(key, size)| json!({ "key": key, "size_bytes": size }))
        .collect();
    Ok(Json(
        json!({ "bucket_id": id, "count": items.len(), "objects": items }),
    ))
}

/// TTL for minted object upload/download URLs; long enough for a large db file over a slow link.
const OBJECT_URL_TTL_SECS: u64 = 3600;

/// `POST /buckets/{id}/objects/upload-url` — mint a presigned PUT URL so the browser uploads a
/// file straight to RGW (the gateway never touches the bytes). Body: `{ "key": "...", "ttl_secs"? }`.
pub(crate) async fn bucket_object_upload_url(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let key = body
        .get("key")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| AppError::Validation("object key is required".into()))?
        .to_string();
    let ttl = body
        .get("ttl_secs")
        .and_then(|v| v.as_u64())
        .unwrap_or(OBJECT_URL_TTL_SECS);
    // Versioned uploads (for db-file backups): store each upload at `<key>.<UTC-timestamp>` so old
    // copies are retained instead of overwritten. The timestamp is lexicographically sortable, so
    // the prune endpoint can keep the newest N by a plain string sort. base_key + "." is the prefix
    // that lists all versions of this key.
    let versioned = body
        .get("versioned")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let stored_key = if versioned {
        format!("{key}.{}", chrono::Utc::now().format("%Y%m%dT%H%M%SZ"))
    } else {
        key.clone()
    };
    let s3 = bucket_s3_target(&s, &actor, &id).await?;
    let url = s3.presigned_put(&stored_key, ttl);
    let _ = atlas_inventory::audit::record(
        &s.pool,
        None,
        &actor.id,
        "bucket.object.upload-url",
        "bucket.object",
        &format!("{id}/{stored_key}"),
        "success",
        None,
        None,
    )
    .await;
    Ok(Json(json!({
        "bucket_id": id,
        "key": stored_key,
        "base_key": key,
        "versioned": versioned,
        "method": "PUT",
        "url": url,
        "expires_in": ttl,
    })))
}

/// `GET /buckets/{id}/objects/download-url?key=...[&ttl_secs=]` — mint a presigned GET URL so the
/// browser downloads an object straight from RGW.
pub(crate) async fn bucket_object_download_url(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Query(q): Query<ObjectKeyQuery>,
) -> AppResult<Json<Value>> {
    let key = q
        .key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| AppError::Validation("object key is required".into()))?;
    let ttl = q.ttl_secs.unwrap_or(OBJECT_URL_TTL_SECS);
    let s3 = bucket_s3_target(&s, &actor, &id).await?;
    let url = s3.presigned_get(key, ttl);
    Ok(Json(
        json!({ "bucket_id": id, "key": key, "method": "GET", "url": url, "expires_in": ttl }),
    ))
}

/// `DELETE /buckets/{id}/objects?key=...` — delete a single object (proxied through the gateway so
/// it stays authenticated + audited; the payload is tiny so there's no streaming concern).
pub(crate) async fn bucket_object_delete(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Query(q): Query<ObjectKeyQuery>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let key = q
        .key
        .as_deref()
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .ok_or_else(|| AppError::Validation("object key is required".into()))?;
    let s3 = bucket_s3_target(&s, &actor, &id).await?;
    s3.delete_object(key)
        .await
        .map_err(|e| AppError::Driver(e.to_string()))?;
    let _ = atlas_inventory::audit::record(
        &s.pool,
        None,
        &actor.id,
        "bucket.object.delete",
        "bucket.object",
        &format!("{id}/{key}"),
        "success",
        None,
        None,
    )
    .await;
    Ok(Json(
        json!({ "bucket_id": id, "key": key, "deleted": true }),
    ))
}

/// `POST /buckets/{id}/objects/prune` — retention for versioned db-file backups. Body:
/// `{ "prefix": "<base_key>.", "keep": N }`. Lists objects under `prefix`, keeps the newest N
/// (version suffixes are sortable UTC timestamps → lexicographic desc = newest first) and deletes
/// the rest. Returns the deleted keys. Call it after a versioned upload to enforce keep-N.
pub(crate) async fn bucket_objects_prune(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let prefix = body
        .get("prefix")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| AppError::Validation("prefix is required".into()))?
        .to_string();
    let keep = body.get("keep").and_then(|v| v.as_u64()).unwrap_or(5) as usize;
    let s3 = bucket_s3_target(&s, &actor, &id).await?;
    let mut objs = s3
        .list_objects(Some(&prefix))
        .await
        .map_err(|e| AppError::Driver(e.to_string()))?;
    objs.sort_by(|a, b| b.0.cmp(&a.0)); // newest (highest timestamp suffix) first
    let mut pruned = Vec::new();
    for (key, _size) in objs.into_iter().skip(keep) {
        s3.delete_object(&key)
            .await
            .map_err(|e| AppError::Driver(e.to_string()))?;
        pruned.push(key);
    }
    let _ = atlas_inventory::audit::record(
        &s.pool,
        None,
        &actor.id,
        "bucket.object.prune",
        "bucket.object",
        &format!("{id}/{prefix} keep={keep} pruned={}", pruned.len()),
        "success",
        None,
        None,
    )
    .await;
    Ok(Json(json!({
        "bucket_id": id, "prefix": prefix, "keep": keep,
        "pruned_count": pruned.len(), "pruned": pruned,
    })))
}

/// `DELETE /buckets/{id}[?force=true]` — delete the OBC + row; blocked if backups reference it.
pub(crate) async fn delete_bucket(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Query(q): Query<ForceParams>,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let bucket = atlas_inventory::buckets::get_bucket(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("bucket {id}")))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &bucket.tenant_id,
        format!("bucket {id}"),
    )?;

    // Unregistering an external target is a platform operation, like registering it.
    if bucket.external {
        require_target_admin(&s, &actor, "unregister a backup target")?;
    }

    let deps = atlas_inventory::backups::count_for_bucket(&s.pool, &id).await?;
    if deps > 0 && !q.force {
        return Err(AppError::Conflict(format!(
            "bucket {id} still holds {deps} backup(s); delete them first or pass ?force=true"
        )));
    }

    // Only Atlas's record changes: nothing is ever sent to the external bucket. While backups
    // reference the target its row stays, so registering it again brings them back.
    if bucket.external {
        if deps > 0 {
            atlas_inventory::buckets::set_unregistered(&s.pool, &id).await?;
        } else {
            atlas_inventory::buckets::delete_bucket_row(&s.pool, &id).await?;
        }
        let _ = atlas_inventory::audit::record(
            &s.pool,
            Some(&bucket.tenant_id),
            &actor.id,
            "backup_target.unregister",
            "bucket",
            &id,
            "success",
            Some(json!({ "backups_retained": deps })),
            None,
        )
        .await;
        return Ok((
            StatusCode::OK,
            Json(json!({ "bucket_id": id, "unregistered": true, "backups_retained": deps })),
        ));
    }

    // `NULL`/missing backend_id means the row predates this field — default is Ceph RGW.
    if bucket.backend_id.as_deref() == Some(crate::startup::RUSTFS_BACKEND_ID) {
        return Err(AppError::Validation(
            "this bucket is on the retired RustFS backend; delete it out of band or migrate first"
                .into(),
        ));
    }
    let spec = JobSpec::BucketDelete {
        bucket_id: id.clone(),
        namespace: bucket.namespace.unwrap_or_else(|| "rook-ceph".into()),
        // The OBC name equals the bucket's registered name (set at creation).
        obc_name: bucket.name,
    };
    let job_id = ids::job_id();
    let job = s
        .jobs
        .enqueue(&job_id, &bucket.tenant_id, &actor.id, spec, None)
        .await
        .map_err(AppError::from)?;
    let _ = atlas_inventory::audit::record(
        &s.pool,
        None,
        &actor.id,
        "bucket.delete.requested",
        "bucket",
        &id,
        "accepted",
        None,
        None,
    )
    .await;
    Ok(accepted(&job, json!({ "bucket_id": id })))
}

/// Where a bucket claim goes when the request names no namespace.
const DEFAULT_OBC_NAMESPACE: &str = "rook-ceph";

#[derive(Debug, Deserialize)]
pub(crate) struct CreateBucketBody {
    name: String,
    /// Which backend provisions this bucket. Defaults to Ceph RGW (`bkd_ceph_lab`).
    #[serde(default)]
    backend_id: Option<String>,
    namespace: Option<String>,
    storage_class: Option<String>,
    /// Optional RGW quota: max object count.
    max_objects: Option<i64>,
    /// Optional RGW quota: max size (e.g. "2G").
    max_size: Option<String>,
    /// S3 Object Lock (WORM retention), set at creation. The job recreates the empty Rook bucket
    /// with `x-amz-bucket-object-lock-enabled` because an ObjectBucketClaim cannot set the header.
    #[serde(default)]
    object_lock: bool,
}

/// `POST /buckets` — provision a bucket on the requested backend (async job). Defaults to
/// Ceph RGW via Rook `ObjectBucketClaim` (`bkd_ceph_lab`). The retired RustFS backend id is rejected.
pub(crate) async fn create_bucket(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<CreateBucketBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    if body.name.trim().is_empty() {
        return Err(AppError::Validation("name is required".into()));
    }
    if body.name.len() < 3 {
        return Err(AppError::Validation(format!(
            "bucket name {:?} must be at least 3 characters (S3 bucket naming rules)",
            body.name
        )));
    }
    super::util::validate_k8s_name(&body.name)?;
    // A tenant's claim goes where the platform keeps buckets (the default) or into a namespace the
    // tenant may provision into; the job and the bucket are the tenant's.
    let tenant = super::util::confined_tenant(&s, &actor).map(str::to_string);
    if let Some(ns) = body.namespace.as_deref() {
        if tenant.is_none() || ns != DEFAULT_OBC_NAMESPACE {
            super::util::check_pvc_namespace(&s, tenant.as_deref(), ns)?;
        }
    }
    let owner = tenant.unwrap_or_else(|| "global".into());

    let backend_id = atlas_policy::resolve_object_backend(body.backend_id.as_deref());

    // Maintenance: a cordoned backend rejects new provisioning (existing buckets are untouched).
    if atlas_inventory::is_backend_cordoned(&s.pool, &backend_id).await? {
        return Err(AppError::Unavailable(format!(
            "backend {backend_id} is cordoned for maintenance"
        )));
    }

    let bucket_id = ids::bucket_id();
    let job_id = ids::job_id();

    let spec = if backend_id == crate::startup::RUSTFS_BACKEND_ID {
        return Err(AppError::Validation(
            "the RustFS backend was removed; omit backend_id or pass \"bkd_ceph_lab\" for Ceph RGW"
                .into(),
        ));
    } else if backend_id == CEPH_BACKEND_ID {
        // The OBC (and its Secret/ConfigMap) live where this gateway can read them.
        let namespace = body
            .namespace
            .unwrap_or_else(|| DEFAULT_OBC_NAMESPACE.into());
        let storage_class = body
            .storage_class
            .unwrap_or_else(|| "zyvor-rgw-bucket".into());
        let obc_name = body.name.clone();
        // The inventory row is inserted from the job dispatcher
        // (`dispatch::object::BucketCreate`) only after k8s has accepted the OBC create call —
        // inserting it here, eagerly, before the job even runs, left a permanent orphan row
        // (`bucket_name: null`) whenever the OBC creation later failed (e.g. an invalid name),
        // unlike `volume.create`'s equivalent path which only ever writes its inventory row
        // after the PVC create call succeeds.
        JobSpec::BucketCreate {
            bucket_id: bucket_id.clone(),
            backend_id: backend_id.clone(),
            namespace,
            obc_name,
            storage_class,
            max_objects: body.max_objects,
            max_size: body.max_size.clone(),
            object_lock: body.object_lock,
        }
    } else {
        return Err(AppError::Validation(format!(
            "unknown or unsupported bucket backend {backend_id:?}"
        )));
    };

    let job = s
        .jobs
        .enqueue(&job_id, &owner, &actor.id, spec, None)
        .await
        .map_err(AppError::from)?;
    let _ = atlas_inventory::audit::record(
        &s.pool,
        Some(&owner),
        &actor.id,
        "bucket.create.requested",
        "bucket",
        &bucket_id,
        "accepted",
        Some(
            json!({ "name": body.name, "backend_id": backend_id, "object_lock": body.object_lock }),
        ),
        None,
    )
    .await;
    Ok(accepted(
        &job,
        json!({ "bucket_id": bucket_id, "backend_id": backend_id }),
    ))
}

// ---- external backup targets ----

fn require_target_admin(s: &AppState, actor: &Actor, what: &str) -> AppResult<()> {
    crate::auth::require_role(s.config.auth_required, actor, crate::auth::ROLE_ADMIN)?;
    super::util::require_platform(s, actor, what)
}

#[derive(Debug, Deserialize)]
pub(crate) struct RegisterBackupTargetBody {
    name: String,
    /// `https://host[:port]` of the S3 service.
    endpoint: String,
    /// The existing bucket to write backups to (path-style addressing).
    bucket: String,
    region: Option<String>,
    /// Namespace and name of the Secret holding `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY`.
    secret_namespace: String,
    secret_name: String,
    /// Which tenant may use the target; `global` when omitted.
    tenant_id: Option<String>,
    /// Accept an `http://` endpoint.
    #[serde(default)]
    allow_insecure: bool,
}

fn plain_word(value: &str, max: usize) -> bool {
    !value.is_empty()
        && value.len() <= max
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

/// `POST /backup-targets` — register an existing bucket on an S3-compatible service outside the
/// cluster as a place for backups. Platform admins only: the caller chooses which Secret the gateway
/// signs with. The credentials are read from that Secret on each use and never stored.
pub(crate) async fn register_backup_target(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<RegisterBackupTargetBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    require_target_admin(&s, &actor, "register a backup target")?;
    let name = body.name.trim();
    if name.is_empty() || name.len() > 128 {
        return Err(AppError::Validation("name must be 1-128 characters".into()));
    }
    let bucket = body.bucket.as_str();
    if bucket.len() < 3
        || bucket.len() > 63
        || !bucket
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.'))
    {
        return Err(AppError::Validation(
            "bucket must be 3-63 lowercase letters, digits, dots or hyphens".into(),
        ));
    }
    let region = body.region.as_deref().unwrap_or("us-east-1");
    if !plain_word(region, 64) {
        return Err(AppError::Validation("invalid region".into()));
    }
    let tenant = body.tenant_id.as_deref().unwrap_or("global");
    if !plain_word(tenant, 128) {
        return Err(AppError::Validation("invalid tenant_id".into()));
    }
    super::util::validate_k8s_name(&body.secret_namespace)?;
    super::util::validate_k8s_name(&body.secret_name)?;
    let url = atlas_jobs::parse_external_endpoint(&body.endpoint).map_err(AppError::Validation)?;
    if url.scheme() != "https" && !body.allow_insecure {
        return Err(AppError::Validation(
            "endpoint must use https; set allow_insecure to send backups unencrypted".into(),
        ));
    }
    let endpoint = url.as_str().trim_end_matches('/').to_string();
    let addresses = atlas_jobs::vet_external_endpoint(tenant, &endpoint)
        .await
        .map_err(AppError::Validation)?;

    let (access, secret_key) =
        secret_credentials(&s, &body.secret_namespace, &body.secret_name).await?;
    let reachable =
        atlas_driver_rgw::S3Target::new(&endpoint, region, bucket, &access, &secret_key)
            .and_then(|t| t.pinned(&addresses))
            .map_err(|e| AppError::Driver(e.to_string()))?
            .bucket_exists()
            .await;
    if !reachable {
        return Err(AppError::Validation(format!(
            "bucket {bucket:?} is not reachable at {endpoint} with these credentials"
        )));
    }

    // The same tenant, endpoint and bucket always get the same id, so backups catalogued before an
    // unregister are usable again.
    let id = ids::stable_id("bkt", &format!("external|{tenant}|{endpoint}|{bucket}"));
    let registered = atlas_inventory::buckets::register_external(
        &s.pool,
        &id,
        tenant,
        name,
        bucket,
        &endpoint,
        region,
        &body.secret_namespace,
        &body.secret_name,
    )
    .await?;
    if !registered {
        return Err(AppError::Conflict(format!(
            "this bucket is already registered as {id}"
        )));
    }
    let _ = atlas_inventory::audit::record(
        &s.pool,
        Some(tenant),
        &actor.id,
        "backup_target.register",
        "bucket",
        &id,
        "success",
        Some(json!({
            "endpoint": endpoint, "bucket": bucket,
            "secret": format!("{}/{}", body.secret_namespace, body.secret_name),
            "allow_insecure": body.allow_insecure,
        })),
        None,
    )
    .await;
    Ok((
        StatusCode::CREATED,
        Json(json!({ "bucket_id": id, "tenant_id": tenant, "endpoint": endpoint })),
    ))
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ImportBackupsBody {
    /// Report what would be imported without recording anything.
    #[serde(default)]
    dry_run: bool,
}

/// `POST /backup-targets/{id}/import` — recreate the records of the backups found in an external
/// target, for when the database that catalogued them is lost. Platform admins only. Existing
/// records are never changed, so it can be run again.
pub(crate) async fn import_backup_target(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    body: Option<Json<ImportBackupsBody>>,
) -> AppResult<Json<Value>> {
    require_target_admin(&s, &actor, "import from a backup target")?;
    let dry_run = body.map(|Json(b)| b.dry_run).unwrap_or_default();
    let bucket = atlas_inventory::buckets::get_bucket(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("bucket {id}")))?;
    if !bucket.external {
        return Err(AppError::Validation(format!(
            "bucket {id} is not an external backup target"
        )));
    }
    require_registered(&bucket)?;
    let endpoint = bucket.endpoint.clone().unwrap_or_default();
    let addresses = atlas_jobs::vet_external_endpoint(&bucket.tenant_id, &endpoint)
        .await
        .map_err(AppError::Validation)?;
    let (access, secret_key) = secret_credentials(
        &s,
        bucket.namespace.as_deref().unwrap_or_default(),
        bucket.secret_ref.as_deref().unwrap_or_default(),
    )
    .await?;
    let s3 = atlas_driver_rgw::S3Target::new(
        &endpoint,
        bucket.region.as_deref().unwrap_or("us-east-1"),
        bucket.bucket_name.as_deref().unwrap_or_default(),
        &access,
        &secret_key,
    )
    .and_then(|t| t.pinned(&addresses))
    .map_err(|e| AppError::Driver(e.to_string()))?;
    let report = atlas_jobs::import_backups(&s.pool, &s3, &bucket, dry_run)
        .await
        .map_err(|e| AppError::Driver(format!("{e:#}")))?;
    if !dry_run {
        let _ = atlas_inventory::audit::record(
            &s.pool,
            Some(&bucket.tenant_id),
            &actor.id,
            "backup_target.import",
            "bucket",
            &id,
            "success",
            Some(json!({
                "imported": report.imported.len(),
                "already_present": report.already_present.len(),
                "skipped": report.skipped.len(),
            })),
            None,
        )
        .await;
    }
    Ok(Json(json!(report)))
}

/// The S3 key pair in a Secret. Neither value is ever logged or returned to a caller.
async fn secret_credentials(
    s: &AppState,
    namespace: &str,
    name: &str,
) -> AppResult<(String, String)> {
    let k8s = s
        .k8s
        .as_ref()
        .ok_or_else(|| AppError::Driver("no reachable Kubernetes cluster".into()))?;
    let mut secret = k8s
        .get_secret(namespace, name)
        .await
        .map_err(|e| AppError::Driver(e.to_string()))?
        .ok_or_else(|| AppError::NotFound(format!("secret {namespace}/{name}")))?;
    match (
        secret.remove("AWS_ACCESS_KEY_ID"),
        secret.remove("AWS_SECRET_ACCESS_KEY"),
    ) {
        (Some(access), Some(secret_key)) => Ok((access, secret_key)),
        _ => Err(AppError::Validation(format!(
            "secret {namespace}/{name} needs AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY"
        ))),
    }
}

/// Refuse work that would contact an external target after it was unregistered.
fn require_registered(bucket: &atlas_api_types::StorageBucket) -> AppResult<()> {
    if bucket.external && bucket.state != "bound" {
        return Err(AppError::Conflict(format!(
            "backup target {} is unregistered; register it again first",
            bucket.id
        )));
    }
    Ok(())
}

// ---- backups ----

#[derive(Debug, Deserialize)]
pub(crate) struct ListBackupsQuery {
    pub(crate) volume_id: Option<String>,
}

pub(crate) async fn list_backups(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<ListBackupsQuery>,
) -> AppResult<Json<Value>> {
    let mut items = atlas_inventory::backups::list_backups(&s.pool, q.volume_id.as_deref()).await?;
    if let Some(t) = crate::auth::tenant_scope(s.config.auth_required, &actor) {
        items.retain(|b| b.tenant_id == t);
    }
    Ok(Json(json!(items)))
}

pub(crate) async fn get_backup(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    let b = atlas_inventory::backups::get_backup(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("backup {id}")))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &b.tenant_id,
        format!("backup {id}"),
    )?;
    Ok(Json(json!(b)))
}

/// `DELETE /backups/{id}` — remove the backup's S3 objects + RBD snapshot + row (async job).
pub(crate) async fn delete_backup(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let backup = atlas_inventory::backups::get_backup(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("backup {id}")))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &backup.tenant_id,
        format!("backup {id}"),
    )?;
    let bucket = atlas_inventory::buckets::get_bucket(&s.pool, &backup.bucket_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("bucket {}", backup.bucket_id)))?;
    require_registered(&bucket)?;
    let children = atlas_inventory::backups::children_of(&s.pool, &id).await?;
    if !children.is_empty() {
        return Err(AppError::Conflict(format!(
            "backup {id} is the parent of incremental backup(s) {}; delete those first",
            children.join(", ")
        )));
    }

    // The source volume gives the namespace/pvc for best-effort RBD snapshot cleanup.
    let vol = atlas_inventory::get_volume(&s.pool, &backup.volume_id).await?;
    let volume_namespace = vol
        .as_ref()
        .and_then(|v| v.kubernetes_namespace.clone())
        .unwrap_or_default();
    let pvc_name = vol.and_then(|v| v.pvc_name).unwrap_or_default();

    let spec = make_backup_delete_spec(&backup, bucket, volume_namespace, pvc_name);
    let job_id = ids::job_id();
    let job = s
        .jobs
        .enqueue(&job_id, &backup.tenant_id, &actor.id, spec, None)
        .await
        .map_err(AppError::from)?;
    let _ = atlas_inventory::audit::record(
        &s.pool,
        None,
        &actor.id,
        "backup.delete.requested",
        "backup",
        &id,
        "accepted",
        None,
        None,
    )
    .await;
    Ok(accepted(&job, json!({ "backup_id": id })))
}

#[derive(Debug, Deserialize)]
pub(crate) struct DownloadQuery {
    /// "manifest" (default) or "data" (the `.rbd-diff` object).
    what: Option<String>,
}

/// `GET /backups/{id}/download?what=data|manifest` — a time-limited presigned S3 URL for the
/// backup object, so a client downloads it straight from RGW (no proxy, no credentials).
pub(crate) async fn download_backup(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Query(q): Query<DownloadQuery>,
) -> AppResult<Json<Value>> {
    let backup = atlas_inventory::backups::get_backup(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("backup {id}")))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &backup.tenant_id,
        format!("backup {id}"),
    )?;
    let bucket = atlas_inventory::buckets::get_bucket(&s.pool, &backup.bucket_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("bucket {}", backup.bucket_id)))?;
    if bucket.state != "bound" {
        return Err(AppError::Validation("bucket is not bound".into()));
    }
    let key = match q.what.as_deref() {
        Some("data") => format!("{}.rbd-diff", backup.object_key),
        _ => backup.object_key.clone(),
    };

    // Sign with the bucket's credentials, read in-cluster (never returned to the caller).
    let k8s = s
        .k8s
        .as_ref()
        .ok_or_else(|| AppError::Driver("no reachable Kubernetes cluster".into()))?;
    let ns = bucket
        .namespace
        .clone()
        .unwrap_or_else(|| "rook-ceph".into());
    let secret_ref = bucket
        .secret_ref
        .clone()
        .ok_or_else(|| AppError::Validation("bucket has no secret".into()))?;
    let secret = k8s
        .get_secret(&ns, &secret_ref)
        .await
        .map_err(|e| AppError::Driver(e.to_string()))?
        .ok_or_else(|| AppError::NotFound(format!("bucket secret {secret_ref}")))?;
    let access = secret
        .get("AWS_ACCESS_KEY_ID")
        .ok_or_else(|| AppError::Internal("bucket secret missing AWS_ACCESS_KEY_ID".into()))?;
    let secret_key = secret
        .get("AWS_SECRET_ACCESS_KEY")
        .ok_or_else(|| AppError::Internal("bucket secret missing AWS_SECRET_ACCESS_KEY".into()))?;

    // Prefer the configured public RGW endpoint so the presigned URL is reachable off-cluster;
    // the signature binds to this host, so the client must connect to the same endpoint.
    // An external target keeps its own endpoint: its credentials never sign for the RGW one.
    let endpoint = s
        .config
        .rgw_public_endpoint
        .clone()
        .filter(|_| !bucket.external)
        .or(bucket.endpoint)
        .unwrap_or_default();
    if bucket.external {
        atlas_jobs::vet_external_endpoint(&bucket.tenant_id, &endpoint)
            .await
            .map_err(AppError::Validation)?;
    }
    let s3 = atlas_driver_rgw::S3Target::new(
        &endpoint,
        &bucket.region.unwrap_or_else(|| "us-east-1".into()),
        &bucket.bucket_name.unwrap_or_default(),
        access,
        secret_key,
    )
    .map_err(|e| AppError::Driver(e.to_string()))?;
    let ttl_secs = 900;
    let url = s3.presigned_get(&key, ttl_secs);
    Ok(Json(json!({
        "url": url, "object_key": key, "expires_in_secs": ttl_secs
    })))
}

/// Build a `BackupDelete` job spec for a backup + its bucket.
pub(crate) fn make_backup_delete_spec(
    backup: &atlas_api_types::BackupRecord,
    bucket: atlas_api_types::StorageBucket,
    volume_namespace: String,
    pvc_name: String,
) -> JobSpec {
    JobSpec::BackupDelete {
        backup_id: backup.id.clone(),
        manifest_key: backup.object_key.clone(),
        data_key: format!("{}.rbd-diff", backup.object_key),
        volume_namespace,
        // Same derivation `create_backup` used for the CSI VolumeSnapshot name (object_store.rs)
        // — recomputed here since it isn't persisted anywhere the delete path can read back.
        snapshot_name: format!("{pvc_name}-bkp-{}", &backup.id[4..]),
        pvc_name,
        rbd_snap: format!("atlasbkp-{}", &backup.id[4..]),
        bucket_namespace: bucket.namespace.unwrap_or_else(|| "rook-ceph".into()),
        bucket_secret_ref: bucket.secret_ref.unwrap_or_default(),
        bucket_endpoint: bucket.endpoint.unwrap_or_default(),
        bucket_name: bucket.bucket_name.unwrap_or_default(),
        bucket_region: bucket.region.unwrap_or_else(|| "us-east-1".into()),
    }
}

/// Enqueue a backup-delete job for one backup (resolves its bucket + volume placement first).
/// No-op if the bucket is gone/unbound.
pub(crate) async fn enqueue_backup_delete(
    s: &AppState,
    actor_id: &str,
    old: &atlas_api_types::BackupRecord,
) {
    let bucket = match atlas_inventory::buckets::get_bucket(&s.pool, &old.bucket_id).await {
        Ok(Some(b)) if b.state == "bound" => b,
        _ => return,
    };
    let vol = atlas_inventory::get_volume(&s.pool, &old.volume_id)
        .await
        .ok()
        .flatten();
    let ns = vol
        .as_ref()
        .and_then(|v| v.kubernetes_namespace.clone())
        .unwrap_or_default();
    let pvc = vol.and_then(|v| v.pvc_name).unwrap_or_default();
    let spec = make_backup_delete_spec(old, bucket, ns, pvc);
    let _ = s
        .jobs
        .enqueue(&ids::job_id(), &old.tenant_id, actor_id, spec, None)
        .await;
}

/// Retention: prune backups for a volume older than its newest `keep` successful ones (enqueues
/// delete jobs). The same rule as scheduled pruning, see [`atlas_jobs::prunable_beyond_keep`].
pub(crate) async fn prune_backups(s: &AppState, actor_id: &str, volume_id: &str, keep: i64) {
    if keep <= 0 {
        return;
    }
    let all = match atlas_inventory::backups::list_backups(&s.pool, Some(volume_id)).await {
        Ok(a) => a,
        Err(_) => return,
    };
    for old in atlas_jobs::prunable_beyond_keep(&all, keep) {
        enqueue_backup_delete(s, actor_id, old).await;
    }
}

/// Retention: prune backups for a volume older than `max_age_secs` (enqueues delete jobs).
pub(crate) async fn prune_backups_by_age(
    s: &AppState,
    actor_id: &str,
    volume_id: &str,
    max_age_secs: i64,
) {
    if max_age_secs <= 0 {
        return;
    }
    let cutoff = (chrono::Utc::now() - chrono::Duration::seconds(max_age_secs))
        .format("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string();
    let old = match atlas_inventory::backups::list_older_than(&s.pool, volume_id, &cutoff).await {
        Ok(o) => o,
        Err(_) => return,
    };
    let all = match atlas_inventory::backups::list_backups(&s.pool, Some(volume_id)).await {
        Ok(a) => a,
        Err(_) => return,
    };
    let candidates = old.into_iter().map(|b| b.id).collect();
    for b in atlas_inventory::backups::prunable(&all, &candidates) {
        enqueue_backup_delete(s, actor_id, b).await;
    }
}

/// The mode a new backup or backup schedule runs in. It defaults to `data`: a `manifest` backup
/// copies no volume data, so it has to be asked for by name.
pub(crate) fn backup_mode(
    requested: Option<&str>,
    kind: atlas_api_types::VolumeKind,
) -> Result<String, AppError> {
    match requested.unwrap_or("data") {
        "manifest" => Ok("manifest".into()),
        mode @ ("data" | "incremental") if kind == atlas_api_types::VolumeKind::Block => {
            Ok(mode.into())
        }
        "data" | "incremental" => Err(AppError::Validation(
            "data backups support block volumes only; mode \"manifest\" records metadata and \
             copies no data"
                .into(),
        )),
        other => Err(AppError::Validation(format!(
            "mode must be data, incremental or manifest, not {other:?}"
        ))),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct CreateBackupBody {
    volume_id: String,
    bucket_id: String,
    /// "data" (default; exports the whole RBD image to S3), "incremental" (only what changed since
    /// the previous data backup; a full one if there is none to build on) or "manifest" (metadata
    /// only).
    #[serde(default)]
    mode: Option<String>,
    /// Retain only the most recent `keep` backups for this volume (0/absent = config default).
    #[serde(default)]
    keep: Option<i64>,
    /// Prune backups older than this many seconds (0/absent = config default).
    #[serde(default)]
    max_age_secs: Option<i64>,
}

/// `POST /backup-jobs` — snapshot a volume and write a backup manifest to an RGW bucket (PDF §16).
pub(crate) async fn create_backup(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<CreateBackupBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let vol = atlas_inventory::get_volume(&s.pool, &body.volume_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("volume {}", body.volume_id)))?;
    let volume_tenant = atlas_inventory::volume_tenant(&s.pool, &body.volume_id).await?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &volume_tenant,
        format!("volume {}", body.volume_id),
    )?;
    let volume_namespace = vol
        .kubernetes_namespace
        .clone()
        .ok_or_else(|| AppError::Validation("volume has no kubernetes namespace".into()))?;
    let pvc_name = vol
        .pvc_name
        .clone()
        .ok_or_else(|| AppError::Validation("volume has no pvc".into()))?;

    let mode = backup_mode(body.mode.as_deref(), vol.kind)?;

    let bucket = atlas_inventory::buckets::get_bucket(&s.pool, &body.bucket_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("bucket {}", body.bucket_id)))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &bucket.tenant_id,
        format!("bucket {}", body.bucket_id),
    )?;
    if bucket.state != "bound" {
        return Err(AppError::Validation(format!(
            "bucket {} is not bound yet (state: {})",
            bucket.id, bucket.state
        )));
    }
    let bucket_endpoint = bucket
        .endpoint
        .ok_or_else(|| AppError::Validation("bucket has no endpoint".into()))?;
    let bucket_name = bucket
        .bucket_name
        .ok_or_else(|| AppError::Validation("bucket has no bucket_name".into()))?;
    let bucket_secret_ref = bucket
        .secret_ref
        .ok_or_else(|| AppError::Validation("bucket has no secret ref".into()))?;
    let bucket_namespace = bucket.namespace.unwrap_or_else(|| "rook-ceph".into());
    let bucket_region = bucket.region.unwrap_or_else(|| "us-east-1".into());

    let backup_id = ids::stable_id("bkp", &format!("{}-{}", body.volume_id, ids::job_id()));
    let snapshot_id = ids::snapshot_id();
    let snapshot_name = format!("{pvc_name}-bkp-{}", &backup_id[4..]);
    let object_key = format!("backups/{}/{}.manifest.json", body.volume_id, backup_id);

    let manifest = json!({
        "backup_id": backup_id,
        "source_volume": body.volume_id,
        "source_snapshot": snapshot_id,
        "pvc": format!("{volume_namespace}/{pvc_name}"),
        "object_key": object_key,
        "format": "manifest-v1",
        "created_at": chrono::Utc::now().to_rfc3339(),
    });

    // Record the point-in-time snapshot + the pending backup.
    atlas_inventory::snapshots::insert_snapshot(
        &s.pool,
        &snapshot_id,
        &volume_tenant,
        &body.volume_id,
        &snapshot_name,
        None,
        "app",
        "creating",
    )
    .await?;
    atlas_inventory::backups::insert_backup(
        &s.pool,
        &backup_id,
        &volume_tenant,
        &body.volume_id,
        Some(&snapshot_id),
        &body.bucket_id,
        &object_key,
        "manifest-v1",
        &manifest,
    )
    .await?;

    let job_id = ids::job_id();
    let spec = JobSpec::BackupCreate {
        backup_id: backup_id.clone(),
        snapshot_id,
        volume_namespace,
        pvc_name,
        snapshot_name,
        snapshot_class: "zyvor-rbd-snapclass".into(),
        object_key: object_key.clone(),
        manifest_json: manifest.to_string(),
        bucket_namespace,
        bucket_secret_ref,
        bucket_endpoint,
        bucket_name,
        bucket_region,
        mode,
    };
    let job = s
        .jobs
        .enqueue(&job_id, &volume_tenant, &actor.id, spec, None)
        .await
        .map_err(AppError::from)?;
    let _ = atlas_inventory::audit::record(
        &s.pool,
        Some(&volume_tenant),
        &actor.id,
        "backup.create.requested",
        "volume",
        &body.volume_id,
        "accepted",
        Some(json!({ "backup_id": backup_id, "bucket_id": body.bucket_id })),
        None,
    )
    .await;

    // Retention: prune older backups for this volume beyond the keep count and/or past max age.
    let keep = body.keep.unwrap_or(s.config.backup_keep);
    prune_backups(&s, &actor.id, &body.volume_id, keep).await;
    let max_age = body.max_age_secs.unwrap_or(s.config.backup_max_age_secs);
    prune_backups_by_age(&s, &actor.id, &body.volume_id, max_age).await;

    Ok(accepted(
        &job,
        json!({ "backup_id": backup_id, "object_key": object_key, "bucket_id": body.bucket_id }),
    ))
}

#[derive(Debug, Deserialize)]
pub(crate) struct CreateRestoreBody {
    backup_id: String,
    /// New volume/PVC name; defaults to `restore-<backup-suffix>`.
    name: Option<String>,
    storage_class: Option<String>,
    /// "snapshot" (default) or "data" (reconstruct from the RBD diff in S3). An imported backup
    /// has no snapshot and defaults to "data".
    #[serde(default)]
    mode: Option<String>,
    /// Namespace for the new PVC; the source volume's when omitted. Required for an imported
    /// backup.
    #[serde(default)]
    namespace: Option<String>,
    /// Data mode only: size of the new PVC, at least the backed-up volume's. Required when Atlas
    /// does not know that size.
    #[serde(default)]
    size_bytes: Option<i64>,
}

/// `POST /restore-jobs` — restore a volume from a backup: verify the manifest in RGW, then
/// provision a new PVC from the backup's snapshot (PDF §16, DR-2).
pub(crate) async fn create_restore(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<CreateRestoreBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let backup = atlas_inventory::backups::get_backup(&s.pool, &body.backup_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("backup {}", body.backup_id)))?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &backup.tenant_id,
        format!("backup {}", body.backup_id),
    )?;
    let recorded = atlas_inventory::backups::get_manifest(&s.pool, &backup.id)
        .await?
        .unwrap_or_default();
    let imported = recorded["imported"].as_bool().unwrap_or(false);
    let mode = body
        .mode
        .clone()
        .unwrap_or_else(|| if imported { "data" } else { "snapshot" }.into());
    let data = mode == "data";
    // The backup's VolumeSnapshot (k8s object) + its namespace come from the snapshot's source
    // volume. A data restore reads only the bucket, so it goes on without either.
    let snap = match backup.snapshot_id.as_deref() {
        Some(id) => atlas_inventory::snapshots::get_snapshot(&s.pool, id).await?,
        None => None,
    };
    if !data && snap.is_none() {
        return Err(AppError::Validation(
            "backup snapshot does not exist; restore with mode \"data\"".into(),
        ));
    }
    if data && snap.is_none() && backup.format == "manifest-v1" {
        return Err(AppError::Validation(
            "a manifest backup holds no data to restore".into(),
        ));
    }
    let source_id = snap.as_ref().map_or(&backup.volume_id, |s| &s.volume_id);
    let src = atlas_inventory::get_volume(&s.pool, source_id).await?;

    // What an imported record says came out of a bucket: the caller names the namespace.
    if let Some(ns) = body.namespace.as_deref() {
        super::util::check_pvc_namespace(&s, super::util::confined_tenant(&s, &actor), ns)?;
    } else if imported {
        return Err(AppError::Validation(
            "namespace is required to restore an imported backup".into(),
        ));
    }
    let namespace = body
        .namespace
        .clone()
        .or_else(|| src.as_ref().and_then(|v| v.kubernetes_namespace.clone()))
        .or_else(|| {
            recorded["pvc"]
                .as_str()
                .and_then(|p| p.split_once('/'))
                .map(|(ns, _)| ns.to_string())
        })
        .unwrap_or_else(|| "default".into());
    let storage_class = body
        .storage_class
        .or_else(|| src.as_ref().and_then(|v| v.storage_class_name.clone()))
        .or_else(|| {
            recorded["volume"]["storage_class"]
                .as_str()
                .map(str::to_string)
        })
        .unwrap_or_else(|| atlas_policy::DEFAULT_BLOCK_SC.to_string());
    let size_bytes = if data {
        // The image in the bucket may be larger than the volume is now recorded to be.
        let known = src
            .as_ref()
            .map(|v| v.size_bytes)
            .max(recorded["volume"]["size_bytes"].as_i64());
        let size = match (body.size_bytes, known) {
            (Some(asked), Some(known)) if asked < known => {
                return Err(AppError::Validation(format!(
                    "size_bytes must be at least {known}, the size of the backed-up volume"
                )))
            }
            (Some(asked), _) => asked,
            (None, Some(known)) => known,
            (None, None) => {
                return Err(AppError::Validation(
                    "the size of the backed-up volume is not recorded; pass size_bytes".into(),
                ))
            }
        };
        super::util::validate_volume_size("size_bytes", size)?;
        size
    } else {
        src.as_ref().map(|v| v.size_bytes).unwrap_or(1_073_741_824)
    };

    // Maintenance: a restore provisions a new volume just like `POST /volumes` does, so it needs
    // the same cordon guard — a cordoned backend rejects new provisioning.
    if atlas_inventory::is_backend_cordoned(&s.pool, CEPH_BACKEND_ID).await? {
        return Err(AppError::Unavailable(format!(
            "backend {CEPH_BACKEND_ID} is cordoned for maintenance"
        )));
    }

    // Bucket details to read + verify the manifest.
    let bucket = atlas_inventory::buckets::get_bucket(&s.pool, &backup.bucket_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("bucket {}", backup.bucket_id)))?;
    require_registered(&bucket)?;
    let bucket_endpoint = bucket.endpoint.unwrap_or_default();
    let bucket_name = bucket.bucket_name.unwrap_or_default();
    let bucket_secret_ref = bucket.secret_ref.unwrap_or_default();
    let bucket_namespace = bucket.namespace.unwrap_or_else(|| "rook-ceph".into());
    let bucket_region = bucket.region.unwrap_or_else(|| "us-east-1".into());

    let new_volume_id = ids::volume_id();
    let new_name = body
        .name
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| format!("restore-{}", &backup.id[4..]));
    let job_id = ids::job_id();

    let spec = JobSpec::RestoreBackup {
        backup_id: backup.id.clone(),
        new_volume_id: new_volume_id.clone(),
        backend_id: CEPH_BACKEND_ID.into(),
        // Empty without a source snapshot, which only a data restore allows.
        snapshot_id: snap.as_ref().map(|s| s.id.clone()).unwrap_or_default(),
        snapshot_k8s_name: snap.map(|s| s.name).unwrap_or_default(),
        new_name: new_name.clone(),
        namespace: namespace.clone(),
        storage_class,
        size_bytes,
        object_key: backup.object_key.clone(),
        expected_checksum: backup.checksum.unwrap_or_default(),
        bucket_namespace,
        bucket_secret_ref,
        bucket_endpoint,
        bucket_name,
        bucket_region,
        mode,
    };
    // Tenant quota admission (PDF §14): a restore provisions a new volume just like `POST /volumes`
    // does, so it must be admission-checked the same way.
    admit_capacity(
        &s.pool,
        &backup.tenant_id,
        &job_id,
        &new_volume_id,
        size_bytes,
    )
    .await?;
    let job = enqueue_claimed(&s, &job_id, &backup.tenant_id, &actor.id, spec, None).await?;
    let _ = atlas_inventory::audit::record(
        &s.pool,
        None,
        &actor.id,
        "backup.restore.requested",
        "backup",
        &backup.id,
        "accepted",
        Some(json!({ "new_volume_id": new_volume_id })),
        None,
    )
    .await;
    Ok(accepted(
        &job,
        json!({ "volume_id": new_volume_id, "from_backup": backup.id,
                "namespace": namespace, "pvc": new_name }),
    ))
}
