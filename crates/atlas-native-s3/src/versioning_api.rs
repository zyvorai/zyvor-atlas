// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! The S3 requests and responses of versioning and Object Lock, over [`Bucket`].

use crate::{notify::Notice, service::delete};
use crate::{
    sse::{Choice, CustomerKey, Mode, Sse},
    store::hex,
};
use std::sync::Arc;

use s3s::{dto::*, s3_error, S3Error, S3ErrorCode, S3Response, S3Result};

use crate::{
    object_lock::{unix_now, LockConfig, LockRequest, Period},
    service::{blocking, etag, s3_err, timestamp, url_encode},
    store::{Bucket, Condition, DeleteCondition, Headers, ObjectSpec, StoreError},
    tagging::Tags,
    versioning::{ListedVersion, Versioning},
};

type StoredObject = crate::store::Object;

/// An error about a delete marker, with the headers S3 adds to it.
pub(crate) fn marker_error(code: S3ErrorCode, id: &str) -> S3Error {
    let mut err = S3Error::new(code);
    let mut headers = http::HeaderMap::new();
    headers.insert(
        "x-amz-delete-marker",
        http::HeaderValue::from_static("true"),
    );
    if let Ok(v) = http::HeaderValue::from_str(id) {
        headers.insert("x-amz-version-id", v);
    }
    err.set_headers(headers);
    err
}

/// The current object at `key`, or its version `version_id`.
pub(crate) fn object(
    b: &Bucket,
    key: &str,
    version_id: Option<&str>,
) -> Result<StoredObject, StoreError> {
    match version_id {
        Some(v) => b.version(key, v),
        None => b.head(key),
    }
}

/// The version and lock headers of a GET or HEAD.
#[derive(Default)]
pub(crate) struct ReadHeaders {
    pub version_id: Option<String>,
    pub mode: Option<ObjectLockMode>,
    pub until: Option<Timestamp>,
    pub hold: Option<ObjectLockLegalHoldStatus>,
}

fn date(secs: u64) -> Option<Timestamp> {
    time::OffsetDateTime::from_unix_timestamp(i64::try_from(secs).ok()?)
        .ok()
        .map(Timestamp::from)
}

fn hold_status(on: bool) -> ObjectLockLegalHoldStatus {
    ObjectLockLegalHoldStatus::from_static(if on {
        ObjectLockLegalHoldStatus::ON
    } else {
        ObjectLockLegalHoldStatus::OFF
    })
}

/// The object a GET or HEAD reads.
pub(crate) async fn read(
    b: &Arc<Bucket>,
    key: String,
    version_id: Option<String>,
) -> S3Result<(StoredObject, ReadHeaders)> {
    let b = b.clone();
    let read = blocking(move || {
        let o = match object(&b, &key, version_id.as_deref()) {
            Ok(o) => o,
            // A key hidden by a delete marker says so.
            Err(StoreError::NoSuchKey) => return Ok(Err(b.delete_marker(&key)?)),
            Err(e) => return Err(e),
        };
        let mut h = ReadHeaders::default();
        if b.versioning()? != Versioning::Never {
            h.version_id = Some(b.version_id_of(o.ino)?);
            if b.object_lock()?.is_some() {
                let until = b.retained_until(o.ino)?;
                if until > 0 {
                    h.mode = Some(ObjectLockMode::from_static(ObjectLockMode::COMPLIANCE));
                    h.until = date(until);
                }
                h.hold = b.hold_of(o.ino)?.map(hold_status);
            }
        }
        Ok(Ok((o, h)))
    })
    .await?;
    read.map_err(|marker| match marker {
        Some(id) => marker_error(S3ErrorCode::NoSuchKey, &id),
        None => s3_err(StoreError::NoSuchKey),
    })
}

/// The `x-amz-object-lock-*` headers of a write.
pub(crate) fn lock_request(
    mode: Option<&str>,
    until: Option<Timestamp>,
    hold: Option<&ObjectLockLegalHoldStatus>,
) -> S3Result<LockRequest> {
    let retain_until = match (mode, until) {
        (None, None) => None,
        (Some(ObjectLockMode::COMPLIANCE), Some(t)) => {
            let secs = time::OffsetDateTime::from(t).unix_timestamp();
            Some(
                u64::try_from(secs)
                    .ok()
                    .filter(|s| *s > unix_now())
                    .ok_or_else(|| {
                        s3_error!(
                            InvalidArgument,
                            "the retain-until date must be in the future"
                        )
                    })?,
            )
        }
        (Some(ObjectLockMode::COMPLIANCE), None) | (None, Some(_)) => {
            return Err(s3_error!(
                InvalidArgument,
                "a retention needs both the mode and the retain-until date"
            ))
        }
        _ => {
            return Err(s3_error!(
                InvalidArgument,
                "only Mode=COMPLIANCE retention is supported"
            ))
        }
    };
    let legal_hold = hold
        .map(|h| match h.as_str() {
            ObjectLockLegalHoldStatus::ON => Ok(true),
            ObjectLockLegalHoldStatus::OFF => Ok(false),
            _ => Err(s3_error!(InvalidArgument, "a legal hold is ON or OFF")),
        })
        .transpose()?;
    Ok(LockRequest {
        retain_until,
        legal_hold,
    })
}

/// What a copy writes; `None` keeps the source's headers or tags.
pub(crate) struct CopySpec {
    pub headers: Option<Headers>,
    pub tags: Option<Tags>,
    pub condition: Condition,
    pub lock: LockRequest,
    pub sse: Sse,
    /// The key of an SSE-C source.
    pub source_key: Option<CustomerKey>,
    /// The encryption asked of the copy.
    pub choice: Choice,
}

/// Copies an object, or one of its versions, to `key` of `dst`. Returns what was written and how
/// it was encrypted.
pub(crate) fn copy(
    src: &Bucket,
    src_key: &str,
    src_version: Option<&str>,
    dst: &Bucket,
    key: &str,
    spec: CopySpec,
) -> Result<(StoredObject, Choice), StoreError> {
    let s = object(src, src_key, src_version)?;
    dst.check_lock_request(&spec.lock)?;
    dst.check(key, &spec.condition)?;
    let from = src.open_sealed(&s, &spec.sse, spec.source_key.as_ref())?;
    // A copy of an encrypted object is never stored in the clear.
    let choice = match (spec.choice, &from) {
        (Choice::Plain, Some(_)) if spec.sse.offers_s3() => Choice::S3,
        (Choice::Plain, Some(_)) => {
            return Err(StoreError::Invalid(
                "the source is encrypted: the copy must ask for encryption".into(),
            ))
        }
        (choice, _) => choice,
    };
    let choice = dst.write_choice(key, choice, &spec.sse)?;
    let object_key = spec.sse.new_key(&choice)?;
    let mut out = ObjectSpec {
        headers: spec.headers.unwrap_or_else(|| s.headers.clone()),
        tags: match spec.tags {
            Some(t) => t,
            None => src.tags_of(s.ino)?,
        },
        condition: spec.condition,
        lock: spec.lock,
        sse: None,
    };
    if key.ends_with('/') && object_key.is_some() {
        return Err(StoreError::Invalid(
            "a directory marker has no content to encrypt".into(),
        ));
    }
    let Some((parent, name)) = dst.prepare_put(key, &out)? else {
        return Ok((dst.head(key)?, choice));
    };
    let mut w = dst.writer(parent)?;
    let size = from.as_ref().map_or(s.size, |f| f.size);
    let copied = (|| -> Result<_, StoreError> {
        let mut sink = object_key.map(|k| dst.seal_object(&mut w, k)).transpose()?;
        dst.copy_content(src, &s, from.as_ref(), 0, size, &mut w, sink.as_mut())?;
        sink.map(|k| dst.finish_sink(&mut w, k)).transpose()
    })();
    let mut tag = None;
    match copied {
        Ok(Some(done)) => {
            tag = (done.record.mode == Mode::S3).then(|| hex(&done.md5));
            out.sse = Some(done.record);
        }
        Ok(None) => {}
        Err(e) => {
            dst.discard(w);
            return Err(e);
        }
    }
    Ok((dst.commit(w, key, &name, None, tag, out)?, choice))
}

/// The `x-amz-copy-source-version-id` to report.
pub(crate) fn source_version(
    src: &Bucket,
    key: &str,
    asked: Option<String>,
) -> Result<Option<String>, StoreError> {
    if src.versioning()? == Versioning::Never {
        return Ok(None);
    }
    Ok(match asked {
        Some(v) => Some(v),
        None => Some(src.version_id_of(src.head(key)?.ino)?),
    })
}

pub(crate) async fn delete_many(
    b: Arc<Bucket>,
    objects: Vec<(ObjectIdentifier, Option<Notice>)>,
    quiet: bool,
) -> S3Result<S3Response<DeleteObjectsOutput>> {
    let results = blocking(move || {
        Ok(objects
            .into_iter()
            .map(|(o, note)| {
                // In the request body `*` arrives as an ETag of that value.
                let condition = match &o.e_tag {
                    None => Ok(None),
                    Some(ETag::Strong(t)) if t == "*" => Ok(Some(DeleteCondition::Exists)),
                    Some(ETag::Strong(t)) => Ok(Some(DeleteCondition::Match(t.clone()))),
                    Some(ETag::Weak(_)) => Err(StoreError::PreconditionFailed(
                        "a weak ETag never matches".into(),
                    )),
                };
                let r = condition
                    .and_then(|c| delete(&b, &o.key, o.version_id.as_deref(), c.as_ref(), note));
                (r, o)
            })
            .collect::<Vec<_>>())
    })
    .await?;
    let (mut deleted, mut errors) = (Vec::new(), Vec::new());
    for (r, o) in results {
        match r {
            Ok(d) if !quiet => {
                let marker = d.delete_marker.then_some(true);
                deleted.push(DeletedObject {
                    delete_marker: marker,
                    delete_marker_version_id: d.version_id.filter(|_| d.delete_marker),
                    key: Some(o.key),
                    version_id: o.version_id,
                });
            }
            Ok(_) => {}
            Err(e) => {
                let e = s3_err(e);
                errors.push(Error {
                    code: Some(e.code().as_str().to_owned()),
                    key: Some(o.key),
                    message: e.message().map(str::to_owned),
                    version_id: o.version_id,
                });
            }
        }
    }
    Ok(S3Response::new(DeleteObjectsOutput {
        deleted: Some(deleted),
        errors: (!errors.is_empty()).then_some(errors),
        ..Default::default()
    }))
}

pub(crate) async fn get_versioning(
    b: Arc<Bucket>,
) -> S3Result<S3Response<GetBucketVersioningOutput>> {
    let status = match blocking(move || b.versioning()).await? {
        Versioning::Never => None,
        Versioning::Enabled => Some(BucketVersioningStatus::ENABLED),
        Versioning::Suspended => Some(BucketVersioningStatus::SUSPENDED),
    };
    Ok(S3Response::new(GetBucketVersioningOutput {
        status: status.map(BucketVersioningStatus::from_static),
        ..Default::default()
    }))
}

pub(crate) async fn put_versioning(
    b: Arc<Bucket>,
    input: PutBucketVersioningInput,
) -> S3Result<S3Response<PutBucketVersioningOutput>> {
    let config = input.versioning_configuration;
    if input.mfa.is_some() || config.mfa_delete.is_some_and(|m| m.as_str() != "Disabled") {
        return Err(s3_error!(NotImplemented, "MFA delete is not supported"));
    }
    let enabled = match config.status.as_ref().map(|s| s.as_str()) {
        Some(BucketVersioningStatus::ENABLED) => true,
        Some(BucketVersioningStatus::SUSPENDED) => false,
        _ => return Err(s3_error!(MalformedXML, "Status is Enabled or Suspended")),
    };
    blocking(move || b.set_versioning(enabled)).await?;
    Ok(S3Response::new(PutBucketVersioningOutput::default()))
}

pub(crate) async fn list_versions(
    b: Arc<Bucket>,
    input: ListObjectVersionsInput,
) -> S3Result<S3Response<ListObjectVersionsOutput>> {
    if input.version_id_marker.is_some() && input.key_marker.is_none() {
        return Err(s3_error!(
            InvalidArgument,
            "a version-id-marker needs a key-marker"
        ));
    }
    let max = input.max_keys.unwrap_or(1000).clamp(0, 1000) as usize;
    let url = input
        .encoding_type
        .as_ref()
        .is_some_and(|e| e.as_str() == EncodingType::URL);
    let enc = move |s: String| if url { url_encode(&s) } else { s };
    let (prefix, delimiter, key_marker, version_marker) = (
        input.prefix.clone().unwrap_or_default(),
        input.delimiter.clone(),
        input.key_marker.clone().filter(|k| !k.is_empty()),
        input.version_id_marker.clone().filter(|v| !v.is_empty()),
    );
    let page = blocking(move || {
        b.list_versions(
            &prefix,
            delimiter.as_deref(),
            key_marker.as_deref(),
            version_marker.as_deref(),
            max,
        )
    })
    .await?;
    let (mut versions, mut markers, mut prefixes) = (Vec::new(), Vec::new(), Vec::new());
    let (mut next_key, mut next_version) = (None, None);
    for entry in page.entries {
        match entry {
            ListedVersion::Prefix(p) => {
                next_key = Some(p.clone());
                next_version = None;
                prefixes.push(CommonPrefix {
                    prefix: Some(enc(p)),
                });
            }
            ListedVersion::Version {
                key,
                version,
                object,
            } => {
                next_key = Some(key.clone());
                next_version = Some(version.id.clone());
                match object {
                    Some(o) => versions.push(ObjectVersion {
                        key: Some(enc(key)),
                        version_id: Some(version.id),
                        is_latest: Some(version.latest),
                        size: Some(o.content_len() as i64),
                        e_tag: Some(etag(o.etag)),
                        last_modified: Some(timestamp(o.mtime_ns)),
                        ..Default::default()
                    }),
                    None => markers.push(DeleteMarkerEntry {
                        key: Some(enc(key)),
                        version_id: Some(version.id),
                        is_latest: Some(version.latest),
                        last_modified: Some(timestamp(version.mtime_ns)),
                        ..Default::default()
                    }),
                }
            }
        }
    }
    Ok(S3Response::new(ListObjectVersionsOutput {
        name: Some(input.bucket),
        prefix: input.prefix.map(enc),
        delimiter: input.delimiter.map(enc),
        key_marker: input.key_marker.map(enc),
        version_id_marker: input.version_id_marker,
        max_keys: Some(max as i32),
        encoding_type: input.encoding_type,
        is_truncated: Some(page.truncated),
        next_key_marker: next_key.filter(|_| page.truncated).map(enc),
        next_version_id_marker: next_version.filter(|_| page.truncated),
        versions: (!versions.is_empty()).then_some(versions),
        delete_markers: (!markers.is_empty()).then_some(markers),
        common_prefixes: (!prefixes.is_empty()).then_some(prefixes),
        ..Default::default()
    }))
}

fn no_configuration(code: &'static str, message: &str) -> S3Error {
    let mut err = S3Error::with_message(S3ErrorCode::Custom(code.into()), message.to_string());
    err.set_status_code(http::StatusCode::NOT_FOUND);
    err
}

pub(crate) async fn get_lock_config(
    b: Arc<Bucket>,
) -> S3Result<S3Response<GetObjectLockConfigurationOutput>> {
    let Some(config) = blocking(move || b.object_lock()).await? else {
        return Err(no_configuration(
            "ObjectLockConfigurationNotFoundError",
            "the bucket has no Object Lock configuration",
        ));
    };
    let rule = config.default.map(|p| {
        let (days, years) = match p {
            Period::Days(d) => (Some(d as i32), None),
            Period::Years(y) => (None, Some(y as i32)),
        };
        ObjectLockRule {
            default_retention: Some(DefaultRetention {
                mode: Some(ObjectLockRetentionMode::from_static(
                    ObjectLockRetentionMode::COMPLIANCE,
                )),
                days,
                years,
            }),
        }
    });
    Ok(S3Response::new(GetObjectLockConfigurationOutput {
        object_lock_configuration: Some(ObjectLockConfiguration {
            object_lock_enabled: Some(ObjectLockEnabled::from_static(ObjectLockEnabled::ENABLED)),
            rule,
        }),
    }))
}

pub(crate) async fn put_lock_config(
    b: Arc<Bucket>,
    input: PutObjectLockConfigurationInput,
) -> S3Result<S3Response<PutObjectLockConfigurationOutput>> {
    let malformed = || s3_error!(MalformedXML);
    let config = input.object_lock_configuration.ok_or_else(malformed)?;
    if config.object_lock_enabled.as_ref().map(|e| e.as_str()) != Some(ObjectLockEnabled::ENABLED) {
        return Err(malformed());
    }
    let default = match config.rule {
        None => None,
        Some(rule) => {
            let r = rule.default_retention.ok_or_else(malformed)?;
            if r.mode.as_ref().map(|m| m.as_str()) != Some(ObjectLockRetentionMode::COMPLIANCE) {
                return Err(s3_error!(
                    InvalidArgument,
                    "only Mode=COMPLIANCE retention is supported"
                ));
            }
            let positive = |v: i32| u32::try_from(v).unwrap_or(0);
            Some(match (r.days, r.years) {
                (Some(d), None) => Period::Days(positive(d)),
                (None, Some(y)) => Period::Years(positive(y)),
                _ => return Err(malformed()),
            })
        }
    };
    blocking(move || b.set_object_lock(&LockConfig { default })).await?;
    Ok(S3Response::new(PutObjectLockConfigurationOutput::default()))
}

pub(crate) async fn get_legal_hold(
    b: Arc<Bucket>,
    input: GetObjectLegalHoldInput,
) -> S3Result<S3Response<GetObjectLegalHoldOutput>> {
    let (key, version) = (input.key, input.version_id);
    let hold = blocking(move || b.legal_hold(&key, version.as_deref())).await?;
    let Some(on) = hold else {
        return Err(no_configuration(
            "NoSuchObjectLockConfiguration",
            "the object has no legal hold",
        ));
    };
    Ok(S3Response::new(GetObjectLegalHoldOutput {
        legal_hold: Some(ObjectLockLegalHold {
            status: Some(hold_status(on)),
        }),
    }))
}

pub(crate) async fn put_legal_hold(
    b: Arc<Bucket>,
    input: PutObjectLegalHoldInput,
) -> S3Result<S3Response<PutObjectLegalHoldOutput>> {
    let on = match input
        .legal_hold
        .and_then(|h| h.status)
        .as_ref()
        .map(|s| s.as_str())
    {
        Some(ObjectLockLegalHoldStatus::ON) => true,
        Some(ObjectLockLegalHoldStatus::OFF) => false,
        _ => return Err(s3_error!(MalformedXML, "a legal hold is ON or OFF")),
    };
    let (key, version) = (input.key, input.version_id);
    blocking(move || b.set_legal_hold(&key, version.as_deref(), on)).await?;
    Ok(S3Response::new(PutObjectLegalHoldOutput::default()))
}
