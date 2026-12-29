// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! The S3 API over [`Bucket`]s, served by s3s. Store calls block, so each runs on Tokio's blocking
//! pool; object bodies stream through in [`CHUNK`]-sized pieces.

use crate::versioning::Deleted;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use futures_util::StreamExt;
use s3s::{
    auth::Credentials, checksum::ChecksumHasher, dto::*, s3_error, S3Error, S3ErrorCode, S3Request,
    S3Response, S3Result, S3,
};

mod rdma;

use crate::{
    audit, checksum, encryption,
    iam::Iam,
    lifecycle::Lifecycle,
    notify::{Event, Notice, Notifier},
    policy,
    rdma::{declined_headers, declined_upload, token as rdma_token, ObjectTransfer},
    sse::{
        Choice, CustomerHeaders, CustomerKey, Mode, ObjectKey, Sealed, SecureTransport, Sink, Sse,
        AES256,
    },
    store::{
        hex, Bucket, Condition, DeleteCondition, Headers, Listed, ObjectSpec, StoreError, Writer,
        CHUNK, EMPTY_ETAG,
    },
    tagging::{self, Tags},
    versioning::Versioning,
    versioning_api::{self as versions, lock_request},
};

/// What one access key may do.
#[derive(Debug, Clone, Default)]
pub struct Grant {
    /// `None`: every bucket.
    pub buckets: Option<BTreeSet<String>>,
    pub read_only: bool,
}

/// Cheap to clone: clones share the buckets.
#[derive(Clone)]
pub struct Gateway {
    buckets: BTreeMap<String, Arc<Bucket>>,
    /// Access key → grant. `None` serves every request without authentication (tests only; the
    /// binary always configures credentials).
    grants: Option<HashMap<String, Grant>>,
    /// `None` (always, in the binary): requests for RDMA are declined.
    transfer: Option<Arc<dyn ObjectTransfer>>,
    notifier: Option<Arc<Notifier>>,
    /// Server-side encryption; all off by default.
    sse: Sse,
    /// Access policies, if any.
    iam: Option<Arc<Iam>>,
}

/// The customer-key headers of an input, under the field prefix `$p`.
macro_rules! customer {
    ($self:ident, $input:ident, $secure:ident) => {
        $self.sse.customer_key(
            CustomerHeaders {
                algorithm: $input.sse_customer_algorithm.as_deref(),
                key: $input.sse_customer_key.as_deref(),
                md5: $input.sse_customer_key_md5.as_deref(),
            },
            $secure,
        )?
    };
    (copy_source $self:ident, $input:ident, $secure:ident) => {
        $self.sse.customer_key(
            CustomerHeaders {
                algorithm: $input.copy_source_sse_customer_algorithm.as_deref(),
                key: $input.copy_source_sse_customer_key.as_deref(),
                md5: $input.copy_source_sse_customer_key_md5.as_deref(),
            },
            $secure,
        )?
    };
}

/// What a write's headers ask for.
macro_rules! choice {
    ($self:ident, $input:ident, $secure:ident) => {{
        let customer = customer!($self, $input, $secure);
        let kms = $input.ssekms_key_id.is_some()
            || $input.ssekms_encryption_context.is_some()
            || $input.bucket_key_enabled == Some(true);
        $self.sse.choose(
            $input.server_side_encryption.as_ref().map(|a| a.as_str()),
            kms,
            customer,
        )?
    }};
}

fn secure<T>(req: &S3Request<T>) -> bool {
    req.extensions.get::<SecureTransport>().is_some()
}

/// The `x-amz-server-side-encryption*` headers of a response.
#[derive(Default)]
struct Answer {
    server_side: Option<ServerSideEncryption>,
    customer_algorithm: Option<String>,
    customer_md5: Option<String>,
}

fn answer(mode: Option<Mode>, customer_md5: Option<String>) -> Answer {
    match mode {
        None => Answer::default(),
        Some(Mode::S3) => Answer {
            server_side: Some(ServerSideEncryption::from_static(AES256)),
            ..Default::default()
        },
        Some(Mode::Customer) => Answer {
            customer_algorithm: Some(AES256.into()),
            customer_md5,
            ..Default::default()
        },
    }
}

fn chosen(c: &Choice) -> Answer {
    match c {
        Choice::Plain => Answer::default(),
        Choice::S3 => answer(Some(Mode::S3), None),
        Choice::Customer(k) => answer(Some(Mode::Customer), Some(k.md5.clone())),
    }
}

impl Gateway {
    pub fn new(buckets: Vec<Bucket>, grants: Option<HashMap<String, Grant>>) -> Self {
        Self {
            buckets: buckets
                .into_iter()
                .map(|b| (b.name.clone(), Arc::new(b)))
                .collect(),
            grants,
            transfer: None,
            notifier: None,
            sse: Sse::default(),
            iam: None,
        }
    }

    /// Serves `x-amz-rdma-token` requests through `transfer` (see [`crate::rdma`]).
    pub fn with_object_transfer(mut self, transfer: Arc<dyn ObjectTransfer>) -> Self {
        self.transfer = Some(transfer);
        self
    }

    /// Sends event notifications for the changes made through this gateway.
    pub fn with_notifications(mut self, notifier: Arc<Notifier>) -> Self {
        self.notifier = Some(notifier);
        self
    }

    fn watch(
        &self,
        creds: Option<&Credentials>,
        bucket: &str,
        key: &str,
        event: Event,
    ) -> Option<Notice> {
        let principal = creds.map_or("", |c| c.access_key.as_str());
        self.notifier.as_ref()?.watch(bucket, key, event, principal)
    }

    /// Offers server-side encryption.
    pub fn with_sse(mut self, sse: Sse) -> Self {
        self.sse = sse;
        self
    }

    /// Narrows the grants with access policies; serve with [`crate::iam::service_builder`].
    pub fn with_iam(mut self, iam: Iam) -> Self {
        self.iam = Some(Arc::new(iam));
        self
    }

    pub(crate) fn iam(&self) -> Option<&Arc<Iam>> {
        self.iam.as_ref()
    }

    pub fn buckets(&self) -> impl Iterator<Item = &Arc<Bucket>> {
        self.buckets.values()
    }

    fn grant(&self, creds: Option<&Credentials>) -> S3Result<Option<&Grant>> {
        let Some(grants) = &self.grants else {
            return Ok(None);
        };
        let key = creds
            .map(|c| c.access_key.as_str())
            .ok_or_else(|| s3_error!(AccessDenied))?;
        grants
            .get(key)
            .or_else(|| self.iam.as_ref().and_then(|i| i.role_grant(key)))
            .map(Some)
            .ok_or_else(|| s3_error!(AccessDenied))
    }

    /// The bucket, if the caller may read it (or, with `write`, change it).
    pub(crate) fn bucket(
        &self,
        creds: Option<&Credentials>,
        name: &str,
        write: bool,
    ) -> S3Result<Arc<Bucket>> {
        if let Some(g) = self.grant(creds)? {
            if g.buckets.as_ref().is_some_and(|b| !b.contains(name)) || (write && g.read_only) {
                return Err(s3_error!(AccessDenied));
            }
        }
        let b = self
            .buckets
            .get(name)
            .ok_or_else(|| s3_error!(NoSuchBucket))?;
        if write && b.is_read_only() {
            return Err(s3_error!(AccessDenied, "the bucket is read-only"));
        }
        Ok(b.clone())
    }
}

pub(crate) fn s3_err(e: StoreError) -> S3Error {
    let custom = |code: &'static str, status: u16, msg: String| {
        let mut err = S3Error::with_message(S3ErrorCode::Custom(code.into()), msg);
        if let Ok(s) = http::StatusCode::from_u16(status) {
            err.set_status_code(s);
        }
        err
    };
    match e {
        StoreError::NoSuchKey => s3_error!(NoSuchKey),
        StoreError::NoSuchUpload => s3_error!(NoSuchUpload),
        StoreError::NoSuchVersion => custom("NoSuchVersion", 404, e.to_string()),
        StoreError::DeleteMarker(id) => versions::marker_error(S3ErrorCode::MethodNotAllowed, &id),
        StoreError::BucketState(m) => custom("InvalidBucketState", 409, m),
        StoreError::InvalidRequest(m) => S3Error::with_message(S3ErrorCode::InvalidRequest, m),
        StoreError::InvalidKey(m) | StoreError::Invalid(m) => {
            S3Error::with_message(S3ErrorCode::InvalidArgument, m)
        }
        StoreError::Conflict(m) => custom("ObjectConflict", 409, m),
        StoreError::ReadOnly => s3_error!(AccessDenied, "the bucket is read-only"),
        StoreError::EncryptionUnavailable => {
            S3Error::with_message(S3ErrorCode::NotImplemented, e.to_string())
        }
        StoreError::Locked(m) => S3Error::with_message(S3ErrorCode::AccessDenied, m),
        StoreError::Quota => custom("QuotaExceeded", 507, e.to_string()),
        StoreError::InvalidPart(m) => S3Error::with_message(S3ErrorCode::InvalidPart, m),
        StoreError::TooSmall(_) => {
            S3Error::with_message(S3ErrorCode::EntityTooSmall, e.to_string())
        }
        StoreError::BadDigest => s3_error!(BadDigest),
        StoreError::PreconditionFailed(m) => {
            S3Error::with_message(S3ErrorCode::PreconditionFailed, m)
        }
        StoreError::ConditionalConflict(m) => {
            S3Error::with_message(S3ErrorCode::ConditionalRequestConflict, m)
        }
        StoreError::InvalidTag(m) => S3Error::with_message(S3ErrorCode::InvalidTag, m),
        StoreError::Unsupported(m) => S3Error::with_message(S3ErrorCode::NotImplemented, m),
        StoreError::ConditionalUnsupported => {
            S3Error::with_message(S3ErrorCode::NotImplemented, e.to_string())
        }
        StoreError::ConditionalUnavailable => {
            S3Error::with_message(S3ErrorCode::ServiceUnavailable, e.to_string())
        }
        StoreError::Sse(ref why) => {
            use crate::sse::SseError as E;
            let code = match why {
                E::KeyRequired | E::NotEncrypted => S3ErrorCode::InvalidRequest,
                E::KeyMismatch => S3ErrorCode::AccessDenied,
                E::KeyService(_) => {
                    tracing::warn!(error = %why, "refused: the key service failed");
                    S3ErrorCode::ServiceUnavailable
                }
                E::Unavailable(_) | E::Corrupt(_) => {
                    tracing::warn!(error = %why, "refused an encrypted object");
                    S3ErrorCode::InvalidObjectState
                }
            };
            S3Error::with_message(code, e.to_string())
        }
        StoreError::Io(_) => S3Error::with_message(S3ErrorCode::InternalError, e.to_string()),
    }
}

pub(crate) async fn blocking<T, F>(f: F) -> S3Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, StoreError> + Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|_| s3_error!(InternalError, "a storage task failed"))?
        .map_err(s3_err)
}

fn created(note: Option<Notice>, size: u64, etag: &str) {
    if let Some(n) = note {
        n.send(Some((size, etag)));
    }
}

/// Deletes `key`, or one of its versions. Deleting nothing succeeds but is not an event, so a
/// watched key of an unversioned bucket is looked at first; a change racing the delete can make
/// that answer wrong.
pub(crate) fn delete(
    b: &Bucket,
    key: &str,
    version: Option<&str>,
    condition: Option<&DeleteCondition>,
    note: Option<Notice>,
) -> Result<Deleted, StoreError> {
    if let Some(c) = condition {
        // Judging the current object while removing another version would not be one step.
        if version.is_some() {
            return Err(StoreError::Unsupported(
                "a conditional delete cannot name a version",
            ));
        }
        let d = b.delete_object_if(key, c)?;
        if let Some(n) = note {
            n.send(None);
        }
        return Ok(d);
    }
    let existed = note.is_some()
        && !matches!(
            b.head(key),
            Err(StoreError::NoSuchKey | StoreError::InvalidKey(_))
        );
    let d = b.delete_object(key, version)?;
    let changed = match version {
        Some(_) => d.found.unwrap_or(existed),
        None => existed || d.delete_marker,
    };
    if let Some(n) = note.filter(|_| changed) {
        n.send(None);
    }
    Ok(d)
}

pub(crate) fn timestamp(ns: i64) -> Timestamp {
    Timestamp::from(UNIX_EPOCH + Duration::from_nanos(ns.max(0) as u64))
}

pub(crate) fn etag(v: String) -> ETag {
    ETag::Strong(v)
}

fn headers(
    content_type: Option<String>,
    content_encoding: Option<String>,
    content_disposition: Option<String>,
    content_language: Option<String>,
    cache_control: Option<String>,
    metadata: Option<Metadata>,
) -> Headers {
    Headers {
        content_type,
        content_encoding,
        content_disposition,
        content_language,
        cache_control,
        metadata: metadata.unwrap_or_default().into_iter().collect(),
    }
}

fn metadata(h: &Headers) -> Option<Metadata> {
    (!h.metadata.is_empty()).then(|| h.metadata.clone().into_iter().collect())
}

/// Decodes a base64 `Content-MD5`.
fn content_md5(v: Option<&str>) -> S3Result<Option<[u8; 16]>> {
    let Some(v) = v else { return Ok(None) };
    let bytes = base64_decode(v).ok_or_else(|| s3_error!(InvalidDigest))?;
    bytes
        .try_into()
        .map(Some)
        .map_err(|_| s3_error!(InvalidDigest))
}

pub(crate) fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let s = s.trim().trim_end_matches('=').as_bytes();
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for chunk in s.chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= val(*c)? << (18 - 6 * i);
        }
        let bytes = n.to_be_bytes();
        match chunk.len() {
            4 => out.extend_from_slice(&bytes[1..4]),
            3 => out.extend_from_slice(&bytes[1..3]),
            2 => out.push(bytes[1]),
            _ => return None,
        }
    }
    Some(out)
}

/// Percent-encodes a key for `encoding-type=url` listings (`/` and unreserved bytes pass).
pub(crate) fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~/".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Continuation tokens are the hex of the last key returned: opaque and XML-safe.
fn decode_token(t: &str) -> S3Result<String> {
    let bad = || s3_error!(InvalidArgument, "the continuation token is not valid");
    if !t.len().is_multiple_of(2) {
        return Err(bad());
    }
    let bytes = (0..t.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(t.get(i..i + 2).unwrap_or("zz"), 16))
        .collect::<Result<Vec<u8>, _>>()
        .map_err(|_| bad())?;
    String::from_utf8(bytes).map_err(|_| bad())
}

/// Streams a request body into `w`, hashing it with `hasher` and encrypting it into `sink`;
/// removes the file on failure.
async fn write_body(
    b: &Arc<Bucket>,
    mut w: Writer,
    mut hasher: ChecksumHasher,
    body: Option<StreamingBlob>,
    mut sink: Option<Sink>,
) -> S3Result<(Writer, ChecksumHasher, Option<Sink>)> {
    let Some(mut body) = body else {
        return Ok((w, hasher, sink));
    };
    let mut buf: Vec<u8> = Vec::with_capacity(CHUNK);
    loop {
        let done = match body.next().await {
            None => true,
            Some(Ok(bytes)) => {
                buf.extend_from_slice(&bytes);
                false
            }
            Some(Err(e)) => {
                tracing::debug!(error = %e, "request body failed");
                discard(b, w).await;
                return Err(s3_error!(IncompleteBody));
            }
        };
        if buf.len() >= CHUNK || (done && !buf.is_empty()) {
            let data = std::mem::replace(&mut buf, Vec::with_capacity(CHUNK));
            let bucket = b.clone();
            let joined = tokio::task::spawn_blocking(move || {
                hasher.update(&data);
                let r = match &mut sink {
                    Some(s) => bucket.write_sealed(&mut w, s, &data),
                    None => bucket.write(&mut w, &data),
                };
                (w, hasher, sink, r)
            })
            .await;
            match joined {
                Ok((w2, h2, s2, Ok(()))) => {
                    w = w2;
                    hasher = h2;
                    sink = s2;
                }
                Ok((w2, _, _, Err(e))) => {
                    discard(b, w2).await;
                    return Err(s3_err(e));
                }
                Err(_) => return Err(s3_error!(InternalError, "a storage task failed")),
            }
        }
        if done {
            return Ok((w, hasher, sink));
        }
    }
}

/// Completes a write's encryption: the record to publish, the plaintext's MD5 checked against
/// `expected`, and the ETag. As in S3, SSE-S3 keeps the content's MD5 and SSE-C does not.
async fn finish_sink(
    b: &Arc<Bucket>,
    mut w: Writer,
    sink: Sink,
    expected: Option<[u8; 16]>,
) -> S3Result<(Writer, crate::sse::Record, Option<String>)> {
    let bucket = b.clone();
    let (w, done) = tokio::task::spawn_blocking(move || {
        let done = bucket.finish_sink(&mut w, sink);
        (w, done)
    })
    .await
    .map_err(|_| s3_error!(InternalError, "a storage task failed"))?;
    let error = match done {
        Ok(d) if expected.is_none_or(|m| m == d.md5) => {
            let tag = (d.record.mode == Mode::S3).then(|| hex(&d.md5));
            return Ok((w, d.record, tag));
        }
        Ok(_) => s3_err(StoreError::BadDigest),
        Err(e) => s3_err(e),
    };
    discard(b, w).await;
    Err(error)
}

async fn discard(b: &Arc<Bucket>, w: Writer) {
    let b = b.clone();
    let _ = tokio::task::spawn_blocking(move || b.discard(w)).await;
}

/// Streams `len` bytes of the content of file `ino` from `start`, reading ahead one chunk and
/// decrypting with `sealed`.
fn read_stream(
    b: Arc<Bucket>,
    ino: u64,
    sealed: Option<Sealed>,
    start: u64,
    len: u64,
) -> StreamingBlob {
    let sealed = sealed.map(Arc::new);
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(2);
    tokio::spawn(async move {
        let (mut pos, end) = (start, start + len);
        while pos < end {
            let n = (end - pos).min(CHUNK as u64) as usize;
            let (bucket, sealed) = (b.clone(), sealed.clone());
            let read = move || match &sealed {
                Some(s) => s.read(&bucket, pos, n),
                None => bucket.read(ino, pos, n),
            };
            let item = match tokio::task::spawn_blocking(read).await {
                Ok(Ok(d)) if !d.is_empty() => {
                    pos += d.len() as u64;
                    Ok(Bytes::from(d))
                }
                Ok(Ok(_)) => Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "the object shrank while it was read",
                )),
                Ok(Err(e)) => Err(std::io::Error::other(e.to_string())),
                Err(_) => Err(std::io::Error::other("a storage task failed")),
            };
            let failed = item.is_err();
            if tx.send(item).await.is_err() || failed {
                break;
            }
        }
    });
    StreamingBlob::wrap(futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx)))
}

/// A writer for part `number`, encrypting as the upload does, with the upload's mode.
fn part_sink(
    b: &Bucket,
    sse: &Sse,
    id: &str,
    key: &str,
    number: i32,
    customer: Option<&CustomerKey>,
) -> Result<(Writer, Option<(Mode, Sink)>), StoreError> {
    let object_key: Option<ObjectKey> = match b.upload_sse(id, key)? {
        Some(r) => Some(sse.upload_key(&r, customer)?),
        None if customer.is_some() => return Err(crate::sse::SseError::NotEncrypted.into()),
        None if b.default_encryption()? => return Err(encryption::unencrypted_upload()),
        None => None,
    };
    let mut w = b.part_writer(id, key, number)?;
    match object_key
        .map(|k| b.seal_part(&mut w, &k).map(|s| (k.mode, s)))
        .transpose()
    {
        Ok(sink) => Ok((w, sink)),
        Err(e) => {
            b.discard(w);
            Err(e)
        }
    }
}

/// `bytes=first-last` (inclusive) of a `size`-byte object, as `(offset, len)`.
fn copy_range(range: Option<&str>, size: u64) -> S3Result<(u64, u64)> {
    let Some(r) = range else { return Ok((0, size)) };
    let bad = || s3_error!(InvalidRange);
    let (first, last) = r
        .strip_prefix("bytes=")
        .and_then(|r| r.split_once('-'))
        .ok_or_else(bad)?;
    let first: u64 = first.parse().map_err(|_| bad())?;
    let last: u64 = last.parse().map_err(|_| bad())?;
    if first > last || last >= size {
        return Err(bad());
    }
    Ok((first, last - first + 1))
}

/// GET and HEAD preconditions (RFC 7232 order; times compare at whole seconds, like
/// `Last-Modified`).
fn preconditions(
    etag: &str,
    mtime_ns: i64,
    if_match: Option<&ETagCondition>,
    if_none_match: Option<&ETagCondition>,
    if_modified_since: Option<&Timestamp>,
    if_unmodified_since: Option<&Timestamp>,
) -> S3Result<()> {
    let matches = |c: &ETagCondition| c.is_any() || c.as_etag().is_some_and(|e| e.value() == etag);
    let secs = mtime_ns.div_euclid(1_000_000_000);
    let since = |t: &Timestamp| time::OffsetDateTime::from(t.clone()).unix_timestamp();
    match if_match {
        Some(c) if !matches(c) => return Err(s3_error!(PreconditionFailed)),
        Some(_) => {}
        None => {
            if if_unmodified_since.is_some_and(|t| secs > since(t)) {
                return Err(s3_error!(PreconditionFailed));
            }
        }
    }
    match if_none_match {
        Some(c) if matches(c) => Err(s3_error!(NotModified)),
        Some(_) => Ok(()),
        None if if_modified_since.is_some_and(|t| secs <= since(t)) => Err(s3_error!(NotModified)),
        None => Ok(()),
    }
}

/// The condition of a write: `If-None-Match: *` or `If-Match: <etag>`. Any other form is
/// refused, so no condition is ever ignored.
fn write_condition(
    if_match: Option<&ETagCondition>,
    if_none_match: Option<&ETagCondition>,
) -> S3Result<Condition> {
    match (if_match, if_none_match) {
        (None, None) => Ok(Condition::Always),
        (None, Some(ETagCondition::Any)) => Ok(Condition::Absent),
        (Some(ETagCondition::ETag(ETag::Strong(tag))), None) => Ok(Condition::Match(tag.clone())),
        // A weak ETag never matches strongly.
        (Some(ETagCondition::ETag(ETag::Weak(_))), None) => Err(s3_error!(PreconditionFailed)),
        _ => Err(s3_error!(
            NotImplemented,
            "a write takes `If-None-Match: *` or `If-Match: <etag>`, not both"
        )),
    }
}

/// `If-Match` of a delete: `*` or a strong ETag.
fn delete_condition(if_match: Option<&ETagCondition>) -> S3Result<Option<DeleteCondition>> {
    Ok(match if_match {
        None => None,
        Some(ETagCondition::Any) => Some(DeleteCondition::Exists),
        Some(ETagCondition::ETag(ETag::Strong(tag))) => Some(DeleteCondition::Match(tag.clone())),
        // A weak ETag never matches strongly.
        Some(ETagCondition::ETag(ETag::Weak(_))) => return Err(s3_error!(PreconditionFailed)),
    })
}

/// A request's tag set, every tag with a key and a value.
fn tag_set(set: Vec<Tag>) -> S3Result<Tags> {
    set.into_iter()
        .map(|t| {
            t.key
                .zip(t.value)
                .ok_or_else(|| s3_error!(InvalidTag, "a tag needs a Key and a Value"))
        })
        .collect()
}

fn tag_list(tags: Tags) -> Vec<Tag> {
    tags.into_iter()
        .map(|(k, v)| Tag {
            key: Some(k),
            value: Some(v),
        })
        .collect()
}

/// The tags of an `x-amz-tagging` header (none without one).
fn tag_header(header: Option<&str>) -> S3Result<Tags> {
    header.map_or(Ok(Tags::new()), |h| {
        tagging::parse_header(h).map_err(s3_err)
    })
}

/// `x-amz-copy-source-if-*`: every failed condition is 412 for a copy.
async fn copy_preconditions(
    src: &Arc<Bucket>,
    key: &str,
    version_id: Option<&str>,
    if_match: Option<ETagCondition>,
    if_none_match: Option<ETagCondition>,
    if_modified_since: Option<Timestamp>,
    if_unmodified_since: Option<Timestamp>,
) -> S3Result<()> {
    if if_match.is_none()
        && if_none_match.is_none()
        && if_modified_since.is_none()
        && if_unmodified_since.is_none()
    {
        return Ok(());
    }
    let (b, k) = (src.clone(), key.to_string());
    let v = version_id.map(str::to_string);
    let o = blocking(move || versions::object(&b, &k, v.as_deref())).await?;
    preconditions(
        &o.etag,
        o.mtime_ns,
        if_match.as_ref(),
        if_none_match.as_ref(),
        if_modified_since.as_ref(),
        if_unmodified_since.as_ref(),
    )
    .map_err(|e| {
        if *e.code() == S3ErrorCode::NotModified {
            s3_error!(PreconditionFailed)
        } else {
            e
        }
    })
}

fn source(cs: &CopySource) -> S3Result<(String, String, Option<String>)> {
    match cs {
        CopySource::Bucket {
            bucket,
            key,
            version_id,
        } => Ok((
            bucket.to_string(),
            key.to_string(),
            version_id.as_deref().map(str::to_string),
        )),
        _ => Err(s3_error!(
            NotImplemented,
            "only bucket copy sources are supported"
        )),
    }
}

/// The action that reads a copy source.
fn source_action(version_id: Option<&str>) -> &'static str {
    match version_id {
        Some(_) => policy::GET_VERSION,
        None => policy::GET_OBJECT,
    }
}

/// A directory marker (a key ending in `/`) holds no data.
async fn require_empty(body: Option<StreamingBlob>) -> S3Result<()> {
    if let Some(mut body) = body {
        while let Some(chunk) = body.next().await {
            if !chunk.map_err(|_| s3_error!(IncompleteBody))?.is_empty() {
                return Err(s3_error!(
                    InvalidArgument,
                    "a key ending in `/` cannot have a body"
                ));
            }
        }
    }
    Ok(())
}

#[async_trait::async_trait]
impl S3 for Gateway {
    async fn list_buckets(
        &self,
        req: S3Request<ListBucketsInput>,
    ) -> S3Result<S3Response<ListBucketsOutput>> {
        let grant = self.grant(req.credentials.as_ref())?.cloned();
        let visible: Vec<Arc<Bucket>> = self
            .buckets
            .values()
            .filter(|b| {
                grant
                    .as_ref()
                    .is_none_or(|g| g.buckets.as_ref().is_none_or(|s| s.contains(&b.name)))
            })
            .cloned()
            .collect();
        let listed = blocking(move || {
            Ok(visible
                .iter()
                .map(|b| (b.name.clone(), b.created_ns().unwrap_or(0)))
                .collect::<Vec<_>>())
        })
        .await?;
        Ok(S3Response::new(ListBucketsOutput {
            buckets: Some(
                listed
                    .into_iter()
                    .map(|(name, ns)| s3s::dto::Bucket {
                        name: Some(name),
                        creation_date: Some(timestamp(ns)),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        }))
    }

    async fn head_bucket(
        &self,
        req: S3Request<HeadBucketInput>,
    ) -> S3Result<S3Response<HeadBucketOutput>> {
        self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        Ok(S3Response::new(HeadBucketOutput::default()))
    }

    async fn get_bucket_location(
        &self,
        req: S3Request<GetBucketLocationInput>,
    ) -> S3Result<S3Response<GetBucketLocationOutput>> {
        self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        Ok(S3Response::new(GetBucketLocationOutput::default()))
    }

    async fn create_bucket(
        &self,
        req: S3Request<CreateBucketInput>,
    ) -> S3Result<S3Response<CreateBucketOutput>> {
        if self
            .bucket(req.credentials.as_ref(), &req.input.bucket, false)
            .is_ok()
        {
            return Err(s3_error!(BucketAlreadyOwnedByYou));
        }
        Err(s3_error!(
            NotImplemented,
            "buckets are atlas-native filesystems; add one to the gateway's bucket list"
        ))
    }

    async fn delete_bucket(
        &self,
        req: S3Request<DeleteBucketInput>,
    ) -> S3Result<S3Response<DeleteBucketOutput>> {
        self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        Err(s3_error!(
            NotImplemented,
            "buckets are atlas-native filesystems; remove one from the gateway's bucket list"
        ))
    }

    async fn put_bucket_lifecycle_configuration(
        &self,
        req: S3Request<PutBucketLifecycleConfigurationInput>,
    ) -> S3Result<S3Response<PutBucketLifecycleConfigurationOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        let rules = Lifecycle::from_s3(
            req.input
                .lifecycle_configuration
                .ok_or_else(|| s3_error!(MalformedXML, "a configuration is required"))?,
        )?;
        blocking(move || b.set_lifecycle(&rules)).await?;
        Ok(S3Response::new(
            PutBucketLifecycleConfigurationOutput::default(),
        ))
    }

    async fn get_bucket_lifecycle_configuration(
        &self,
        req: S3Request<GetBucketLifecycleConfigurationInput>,
    ) -> S3Result<S3Response<GetBucketLifecycleConfigurationOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        let rules = blocking(move || b.lifecycle()).await?.ok_or_else(|| {
            s3_error!(
                NoSuchLifecycleConfiguration,
                "the bucket has no lifecycle rules"
            )
        })?;
        Ok(S3Response::new(GetBucketLifecycleConfigurationOutput {
            rules: Some(rules.to_s3()?),
            ..Default::default()
        }))
    }

    async fn delete_bucket_lifecycle(
        &self,
        req: S3Request<DeleteBucketLifecycleInput>,
    ) -> S3Result<S3Response<DeleteBucketLifecycleOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        blocking(move || b.delete_lifecycle()).await?;
        Ok(S3Response::new(DeleteBucketLifecycleOutput::default()))
    }

    async fn put_bucket_tagging(
        &self,
        req: S3Request<PutBucketTaggingInput>,
    ) -> S3Result<S3Response<PutBucketTaggingOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        let tags = tag_set(req.input.tagging.tag_set)?;
        blocking(move || b.set_bucket_tags(&tags)).await?;
        Ok(S3Response::new(PutBucketTaggingOutput::default()))
    }

    async fn get_bucket_tagging(
        &self,
        req: S3Request<GetBucketTaggingInput>,
    ) -> S3Result<S3Response<GetBucketTaggingOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        let tags = blocking(move || b.bucket_tags()).await?;
        if tags.is_empty() {
            return Err(s3_error!(NoSuchTagSet, "the bucket has no tags"));
        }
        Ok(S3Response::new(GetBucketTaggingOutput {
            tag_set: tag_list(tags),
        }))
    }

    async fn delete_bucket_tagging(
        &self,
        req: S3Request<DeleteBucketTaggingInput>,
    ) -> S3Result<S3Response<DeleteBucketTaggingOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        blocking(move || b.set_bucket_tags(&Tags::new())).await?;
        Ok(S3Response::new(DeleteBucketTaggingOutput::default()))
    }

    async fn put_bucket_encryption(
        &self,
        req: S3Request<PutBucketEncryptionInput>,
    ) -> S3Result<S3Response<PutBucketEncryptionOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        encryption::put(b, &self.sse, req.input).await
    }

    async fn get_bucket_encryption(
        &self,
        req: S3Request<GetBucketEncryptionInput>,
    ) -> S3Result<S3Response<GetBucketEncryptionOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        encryption::get(b).await
    }

    async fn delete_bucket_encryption(
        &self,
        req: S3Request<DeleteBucketEncryptionInput>,
    ) -> S3Result<S3Response<DeleteBucketEncryptionOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        encryption::delete(b).await
    }

    async fn head_object(
        &self,
        req: S3Request<HeadObjectInput>,
    ) -> S3Result<S3Response<HeadObjectOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        let secure = secure(&req);
        let input = req.input;
        let customer = customer!(self, input, secure);
        let md5 = customer.as_ref().map(|k| k.md5.clone());
        let (o, x) = versions::read(&b, input.key, input.version_id).await?;
        let sealed = {
            let (b, o, sse) = (b.clone(), o.clone(), self.sse.clone());
            blocking(move || b.open_sealed(&o, &sse, customer.as_ref())).await?
        };
        preconditions(
            &o.etag,
            o.mtime_ns,
            input.if_match.as_ref(),
            input.if_none_match.as_ref(),
            input.if_modified_since.as_ref(),
            input.if_unmodified_since.as_ref(),
        )?;
        let size = sealed.as_ref().map_or(o.size, |s| s.size);
        let a = answer(sealed.map(|s| s.mode), md5);
        Ok(S3Response::new(HeadObjectOutput {
            version_id: x.version_id,
            object_lock_mode: x.mode,
            object_lock_retain_until_date: x.until,
            object_lock_legal_hold_status: x.hold,
            server_side_encryption: a.server_side,
            sse_customer_algorithm: a.customer_algorithm,
            sse_customer_key_md5: a.customer_md5,
            content_length: Some(size as i64),
            e_tag: Some(etag(o.etag.clone())),
            last_modified: Some(timestamp(o.mtime_ns)),
            metadata: metadata(&o.headers),
            content_type: o.headers.content_type,
            content_encoding: o.headers.content_encoding,
            content_disposition: o.headers.content_disposition,
            content_language: o.headers.content_language,
            cache_control: o.headers.cache_control,
            ..Default::default()
        }))
    }

    async fn get_object(
        &self,
        req: S3Request<GetObjectInput>,
    ) -> S3Result<S3Response<GetObjectOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        let token = rdma_token(&req.headers, &req.uri, req.credentials.is_some())?;
        let secure = secure(&req);
        let input = req.input;
        let customer = customer!(self, input, secure);
        let md5 = customer.as_ref().map(|k| k.md5.clone());
        let (o, x) = versions::read(&b, input.key.clone(), input.version_id.clone()).await?;
        let sealed = {
            let (b, o, sse) = (b.clone(), o.clone(), self.sse.clone());
            blocking(move || b.open_sealed(&o, &sse, customer.as_ref())).await?
        };
        let size = sealed.as_ref().map_or(o.size, |s| s.size);
        preconditions(
            &o.etag,
            o.mtime_ns,
            input.if_match.as_ref(),
            input.if_none_match.as_ref(),
            input.if_modified_since.as_ref(),
            input.if_unmodified_since.as_ref(),
        )?;
        let (start, len, content_range) = match &input.range {
            None => (0, size, None),
            Some(r) => {
                let r = r.check(size)?;
                let len = r.end - r.start;
                (
                    r.start,
                    len,
                    Some(format!("bytes {}-{}/{}", r.start, r.end - 1, size)),
                )
            }
        };
        let a = answer(sealed.as_ref().map(|s| s.mode), md5);
        let sealed = match sealed {
            Some(s) => {
                let b = b.clone();
                Some(blocking(move || s.probe(&b, start).map(|()| s)).await?)
            }
            None => None,
        };
        let mut output = GetObjectOutput {
            server_side_encryption: a.server_side,
            sse_customer_algorithm: a.customer_algorithm,
            sse_customer_key_md5: a.customer_md5,
            content_length: Some(len as i64),
            content_range,
            version_id: x.version_id,
            object_lock_mode: x.mode,
            object_lock_retain_until_date: x.until,
            object_lock_legal_hold_status: x.hold,
            e_tag: Some(etag(o.etag.clone())),
            last_modified: Some(timestamp(o.mtime_ns)),
            metadata: metadata(&o.headers),
            content_type: o.headers.content_type,
            content_encoding: o.headers.content_encoding,
            content_disposition: o.headers.content_disposition,
            content_language: o.headers.content_language,
            cache_control: o.headers.cache_control,
            ..Default::default()
        };
        // RDMA moves the file's bytes as they are, so an encrypted object goes over HTTP.
        let declined = token.is_some() && sealed.is_some();
        if let Some(token) = token.filter(|_| !declined) {
            return rdma::get(self, token, b, o.ino, (start, len), output).await;
        }
        output.body = Some(read_stream(b, o.ino, sealed, start, len));
        let mut response = S3Response::new(output);
        if declined {
            declined_headers(&mut response.headers);
        }
        Ok(response)
    }

    async fn put_object(
        &self,
        req: S3Request<PutObjectInput>,
    ) -> S3Result<S3Response<PutObjectOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        let secure = secure(&req);
        let note = self.watch(
            req.credentials.as_ref(),
            &req.input.bucket,
            &req.input.key,
            Event::Put,
        );
        // The data is not in the body, so this must never reach the HTTP path below.
        if let Some(token) = rdma_token(&req.headers, &req.uri, req.credentials.is_some())? {
            return rdma::put(self, token, b, req, note).await;
        }
        let trailers = req.trailing_headers;
        let input = req.input;
        let choice = choice!(self, input, secure);
        let condition = write_condition(input.if_match.as_ref(), input.if_none_match.as_ref())?;
        let tags = tag_header(input.tagging.as_deref())?;
        let lock = lock_request(
            input.object_lock_mode.as_ref().map(|m| m.as_str()),
            input.object_lock_retain_until_date.clone(),
            input.object_lock_legal_hold_status.as_ref(),
        )?;
        let mut expected = Checksum {
            checksum_crc32: input.checksum_crc32,
            checksum_crc32c: input.checksum_crc32c,
            checksum_crc64nvme: input.checksum_crc64nvme,
            checksum_sha1: input.checksum_sha1,
            checksum_sha256: input.checksum_sha256,
            ..Default::default()
        };
        let hasher = checksum::hasher(
            &expected,
            input.checksum_algorithm.as_ref().map(|a| a.as_str()),
        )?;
        let md5 = content_md5(input.content_md5.as_deref())?;
        let h = headers(
            input.content_type,
            input.content_encoding,
            input.content_disposition,
            input.content_language,
            input.cache_control,
            input.metadata,
        );
        // Refused before the body is read; the publish judges the condition again.
        {
            let (b, key, c) = (b.clone(), input.key.clone(), condition.clone());
            blocking(move || {
                b.check_lock_request(&lock)?;
                if key.ends_with('/') && !lock.is_empty() {
                    return Err(StoreError::InvalidRequest(
                        "a directory marker cannot be locked".into(),
                    ));
                }
                b.check(&key, &c)
            })
            .await?;
        }
        let spec = ObjectSpec {
            headers: h,
            tags,
            condition,
            lock,
            sse: None,
        };
        let mut body = input.body;
        if input.key.ends_with('/') {
            if !matches!(choice, Choice::Plain) {
                return Err(s3_error!(
                    NotImplemented,
                    "a directory marker has no content to encrypt"
                ));
            }
            require_empty(body.take()).await?;
        }
        let (choice, object_key) = {
            let (b, key, sse) = (b.clone(), input.key.clone(), self.sse.clone());
            blocking(move || {
                let choice = b.write_choice(&key, choice, &sse)?;
                let object_key = sse.new_key(&choice)?;
                Ok((choice, object_key))
            })
            .await?
        };
        let target = {
            let (b, key, spec) = (b.clone(), input.key.clone(), spec.clone());
            blocking(move || b.prepare_put(&key, &spec)).await?
        };
        let Some((parent, name)) = target else {
            created(note, 0, EMPTY_ETAG);
            return Ok(S3Response::new(PutObjectOutput {
                e_tag: Some(etag(EMPTY_ETAG.into())),
                ..Default::default()
            }));
        };
        let (w, sink) = {
            let b = b.clone();
            blocking(move || {
                let mut w = b.writer(parent)?;
                let sink = match object_key.map(|k| b.seal_object(&mut w, k)) {
                    Some(Err(e)) => {
                        b.discard(w);
                        return Err(e);
                    }
                    sink => sink.transpose()?,
                };
                Ok((w, sink))
            })
            .await?
        };
        let (mut w, hasher, sink) = write_body(&b, w, hasher, body, sink).await?;
        let actual = hasher.finalize();
        if let Err(e) = checksum::add_trailers(&mut expected, trailers.as_ref())
            .and_then(|()| checksum::verify(&actual, &expected))
        {
            discard(&b, w).await;
            return Err(e);
        }
        let (mut spec, mut md5, mut tag) = (spec, md5, None);
        if let Some(sink) = sink {
            let (done, record, etag) = finish_sink(&b, w, sink, md5.take()).await?;
            (w, spec.sse, tag) = (done, Some(record), etag);
        }
        let key = input.key;
        // Queued where the commit happens: that task runs on even if the client goes away.
        let o = blocking(move || {
            let o = b.commit(w, &key, &name, md5, tag, spec)?;
            created(note, o.content_len(), &o.etag);
            Ok(o)
        })
        .await?;
        let a = chosen(&choice);
        Ok(S3Response::new(PutObjectOutput {
            version_id: o.version_id,
            server_side_encryption: a.server_side,
            sse_customer_algorithm: a.customer_algorithm,
            sse_customer_key_md5: a.customer_md5,
            e_tag: Some(etag(o.etag)),
            checksum_crc32: actual.checksum_crc32,
            checksum_crc32c: actual.checksum_crc32c,
            checksum_crc64nvme: actual.checksum_crc64nvme,
            checksum_sha1: actual.checksum_sha1,
            checksum_sha256: actual.checksum_sha256,
            ..Default::default()
        }))
    }

    async fn put_object_retention(
        &self,
        req: S3Request<PutObjectRetentionInput>,
    ) -> S3Result<S3Response<PutObjectRetentionOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        let (key, version) = (req.input.key, req.input.version_id);
        let Some(ObjectLockRetention {
            mode,
            retain_until_date: Some(date),
        }) = req.input.retention
        else {
            return Err(s3_error!(
                MalformedXML,
                "retention with a RetainUntilDate is required"
            ));
        };
        // Compliance mode only: no role can shorten or remove it, so GOVERNANCE (which the
        // caller could bypass) is refused rather than silently treated as weaker.
        if mode.as_ref().map(|m| m.as_str()) != Some(ObjectLockRetentionMode::COMPLIANCE) {
            return Err(s3_error!(
                InvalidArgument,
                "only Mode=COMPLIANCE retention is supported"
            ));
        }
        let until = time::OffsetDateTime::from(date).unix_timestamp();
        let until = u64::try_from(until)
            .map_err(|_| s3_error!(InvalidArgument, "RetainUntilDate is before 1970"))?;
        blocking(move || b.set_retention(&key, version.as_deref(), until)).await?;
        Ok(S3Response::new(PutObjectRetentionOutput::default()))
    }

    async fn get_object_retention(
        &self,
        req: S3Request<GetObjectRetentionInput>,
    ) -> S3Result<S3Response<GetObjectRetentionOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        let (key, version) = (req.input.key, req.input.version_id);
        let until = blocking(move || b.retention(&key, version.as_deref())).await?;
        if until == 0 {
            let mut err = S3Error::with_message(
                S3ErrorCode::Custom("NoSuchObjectLockConfiguration".into()),
                "the object has no retention".to_string(),
            );
            err.set_status_code(http::StatusCode::NOT_FOUND);
            return Err(err);
        }
        let when = time::OffsetDateTime::from_unix_timestamp(until as i64)
            .map_err(|_| s3_error!(InternalError, "bad retention timestamp"))?;
        Ok(S3Response::new(GetObjectRetentionOutput {
            retention: Some(ObjectLockRetention {
                mode: Some(ObjectLockRetentionMode::from_static(
                    ObjectLockRetentionMode::COMPLIANCE,
                )),
                retain_until_date: Some(Timestamp::from(when)),
            }),
        }))
    }

    async fn get_bucket_versioning(
        &self,
        req: S3Request<GetBucketVersioningInput>,
    ) -> S3Result<S3Response<GetBucketVersioningOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        versions::get_versioning(b).await
    }

    async fn put_bucket_versioning(
        &self,
        req: S3Request<PutBucketVersioningInput>,
    ) -> S3Result<S3Response<PutBucketVersioningOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        versions::put_versioning(b, req.input).await
    }

    async fn list_object_versions(
        &self,
        req: S3Request<ListObjectVersionsInput>,
    ) -> S3Result<S3Response<ListObjectVersionsOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        let prefix = req.input.prefix.as_deref().unwrap_or_default();
        audit::note(&req.extensions, |e| e.prefix = Some(prefix.to_string()));
        self.permit(
            req.credentials.as_ref().map(|c| c.access_key.as_str()),
            &req.extensions,
            Some(policy::LIST_VERSIONS),
            Some(&req.input.bucket),
            None,
            Some(prefix),
        )?;
        versions::list_versions(b, req.input).await
    }

    async fn get_object_lock_configuration(
        &self,
        req: S3Request<GetObjectLockConfigurationInput>,
    ) -> S3Result<S3Response<GetObjectLockConfigurationOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        versions::get_lock_config(b).await
    }

    async fn put_object_lock_configuration(
        &self,
        req: S3Request<PutObjectLockConfigurationInput>,
    ) -> S3Result<S3Response<PutObjectLockConfigurationOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        versions::put_lock_config(b, req.input).await
    }

    async fn get_object_legal_hold(
        &self,
        req: S3Request<GetObjectLegalHoldInput>,
    ) -> S3Result<S3Response<GetObjectLegalHoldOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        versions::get_legal_hold(b, req.input).await
    }

    async fn put_object_legal_hold(
        &self,
        req: S3Request<PutObjectLegalHoldInput>,
    ) -> S3Result<S3Response<PutObjectLegalHoldOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        versions::put_legal_hold(b, req.input).await
    }

    async fn put_object_tagging(
        &self,
        req: S3Request<PutObjectTaggingInput>,
    ) -> S3Result<S3Response<PutObjectTaggingOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        let input = req.input;
        let tags = tag_set(input.tagging.tag_set)?;
        let (key, version) = (input.key, input.version_id);
        let version_id = version.clone();
        blocking(move || b.set_tags(&key, version.as_deref(), &tags)).await?;
        Ok(S3Response::new(PutObjectTaggingOutput { version_id }))
    }

    async fn get_object_tagging(
        &self,
        req: S3Request<GetObjectTaggingInput>,
    ) -> S3Result<S3Response<GetObjectTaggingOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        let input = req.input;
        let (key, version) = (input.key, input.version_id);
        let version_id = version.clone();
        let tags = blocking(move || b.tags(&key, version.as_deref())).await?;
        Ok(S3Response::new(GetObjectTaggingOutput {
            version_id,
            tag_set: tag_list(tags),
        }))
    }

    async fn delete_object_tagging(
        &self,
        req: S3Request<DeleteObjectTaggingInput>,
    ) -> S3Result<S3Response<DeleteObjectTaggingOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        let input = req.input;
        let (key, version) = (input.key, input.version_id);
        let version_id = version.clone();
        blocking(move || b.set_tags(&key, version.as_deref(), &Tags::new())).await?;
        Ok(S3Response::new(DeleteObjectTaggingOutput { version_id }))
    }

    async fn delete_object(
        &self,
        req: S3Request<DeleteObjectInput>,
    ) -> S3Result<S3Response<DeleteObjectOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        let input = req.input;
        if input.if_match_size.is_some() || input.if_match_last_modified_time.is_some() {
            return Err(s3_error!(
                NotImplemented,
                "conditional deletes take `If-Match` only"
            ));
        }
        let condition = delete_condition(input.if_match.as_ref())?;
        let (key, version) = (input.key, input.version_id);
        let note = self.watch(req.credentials.as_ref(), &input.bucket, &key, Event::Delete);
        let d = blocking(move || delete(&b, &key, version.as_deref(), condition.as_ref(), note))
            .await?;
        Ok(S3Response::new(DeleteObjectOutput {
            delete_marker: d.delete_marker.then_some(true),
            version_id: d.version_id,
            ..Default::default()
        }))
    }

    async fn delete_objects(
        &self,
        req: S3Request<DeleteObjectsInput>,
    ) -> S3Result<S3Response<DeleteObjectsOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        if req
            .input
            .delete
            .objects
            .iter()
            .any(|o| o.size.is_some() || o.last_modified_time.is_some())
        {
            return Err(s3_error!(
                NotImplemented,
                "conditional deletes take `ETag` only"
            ));
        }
        let quiet = req.input.delete.quiet.unwrap_or(false);
        let objects = req.input.delete.objects;
        if objects.len() > 1000 {
            return Err(s3_error!(MalformedXML, "at most 1000 keys per request"));
        }
        // Each key is judged on its own; a refused one is reported in the response.
        let access_key = req.credentials.as_ref().map(|c| c.access_key.as_str());
        let (mut allowed, mut refusals) = (Vec::new(), Vec::new());
        for o in objects {
            let action = match o.version_id {
                Some(_) => policy::DELETE_VERSION,
                None => policy::DELETE_OBJECT,
            };
            let permit = |action| {
                self.permit(
                    access_key,
                    &req.extensions,
                    Some(action),
                    Some(&req.input.bucket),
                    Some(&o.key),
                    None,
                )
            };
            // Comparing an ETag tells something about the content: it takes reading too.
            let compares = o.e_tag.as_ref().is_some_and(|e| e.value() != "*");
            match permit(action).and_then(|()| match compares {
                true => permit(policy::GET_OBJECT),
                false => Ok(()),
            }) {
                Ok(()) => {
                    let note = self.watch(
                        req.credentials.as_ref(),
                        &req.input.bucket,
                        &o.key,
                        Event::Delete,
                    );
                    allowed.push((o, note));
                }
                Err(e) => refusals.push(Error {
                    code: Some(e.code().as_str().to_owned()),
                    key: Some(o.key),
                    message: e.message().map(str::to_owned),
                    version_id: o.version_id,
                }),
            }
        }
        let mut response = versions::delete_many(b, allowed, false).await?;
        let output = &mut response.output;
        output.errors.get_or_insert_with(Vec::new).extend(refusals);
        audit::note(&req.extensions, |entry| {
            let outcome =
                |key: Option<&String>, id: Option<&String>, result: &str| audit::ObjectOutcome {
                    key: key.cloned().unwrap_or_default(),
                    result: result.to_string(),
                    version_id: id.and_then(|v| audit::version_id(v)),
                    delete_marker: false,
                };
            let deleted = output.deleted.iter().flatten().map(|d| {
                let marker = d.version_id.is_none() && d.delete_marker == Some(true);
                let id = d
                    .version_id
                    .as_ref()
                    .or(d.delete_marker_version_id.as_ref());
                audit::ObjectOutcome {
                    delete_marker: marker,
                    ..outcome(d.key.as_ref(), id, "deleted")
                }
            });
            let errors = output.errors.iter().flatten().map(|e| {
                let result = e.code.as_deref().unwrap_or("error");
                outcome(e.key.as_ref(), e.version_id.as_ref(), result)
            });
            entry.objects = deleted.chain(errors).collect();
        });
        output.errors = output.errors.take().filter(|e| !e.is_empty());
        if quiet {
            output.deleted = Some(Vec::new());
        }
        Ok(response)
    }

    async fn copy_object(
        &self,
        req: S3Request<CopyObjectInput>,
    ) -> S3Result<S3Response<CopyObjectOutput>> {
        let secure = secure(&req);
        let creds = req.credentials.as_ref();
        let input = req.input;
        let (src_bucket, src_key, src_version) = source(&input.copy_source)?;
        let src = self.bucket(creds, &src_bucket, false)?;
        audit::note(&req.extensions, |e| {
            e.copy_source = Some(format!("{src_bucket}/{src_key}"));
        });
        self.permit(
            creds.map(|c| c.access_key.as_str()),
            &req.extensions,
            Some(source_action(src_version.as_deref())),
            Some(&src_bucket),
            Some(&src_key),
            None,
        )?;
        let dst = self.bucket(creds, &input.bucket, true)?;
        let source_key = customer!(copy_source self, input, secure);
        let choice = choice!(self, input, secure);
        let sse = self.sse.clone();
        copy_preconditions(
            &src,
            &src_key,
            src_version.as_deref(),
            input.copy_source_if_match,
            input.copy_source_if_none_match,
            input.copy_source_if_modified_since,
            input.copy_source_if_unmodified_since,
        )
        .await?;
        let replace = input
            .metadata_directive
            .as_ref()
            .is_some_and(|d| d.as_str() == MetadataDirective::REPLACE);
        let condition = write_condition(input.if_match.as_ref(), input.if_none_match.as_ref())?;
        // `None`: the copy keeps the source's tags.
        let new_tags = match input.tagging_directive.as_ref().map(|d| d.as_str()) {
            None | Some(TaggingDirective::COPY) => None,
            Some(TaggingDirective::REPLACE) => Some(tag_header(input.tagging.as_deref())?),
            Some(_) => {
                return Err(s3_error!(
                    InvalidArgument,
                    "the tagging directive is COPY or REPLACE"
                ))
            }
        };
        let new_headers = headers(
            input.content_type,
            input.content_encoding,
            input.content_disposition,
            input.content_language,
            input.cache_control,
            input.metadata,
        );
        let lock = lock_request(
            input.object_lock_mode.as_ref().map(|m| m.as_str()),
            input.object_lock_retain_until_date,
            input.object_lock_legal_hold_status.as_ref(),
        )?;
        let key = input.key;
        let note = self.watch(creds, &input.bucket, &key, Event::Copy);
        let onto_itself = src_bucket == input.bucket && src_key == key;
        // In a versioned bucket a copy onto itself is a new version like any other copy. So is
        // one of a plaintext object where the bucket encrypts by default: it is written again.
        let in_place = onto_itself && src_version.is_none() && {
            let (b, key) = (dst.clone(), key.clone());
            let customer = matches!(choice, Choice::Customer(_));
            blocking(move || {
                Ok(b.versioning()? == Versioning::Never && (customer || !b.needs_sealing(&key)?))
            })
            .await?
        };
        let copied_version = {
            let (b, k, v) = (src.clone(), src_key.clone(), src_version.clone());
            blocking(move || versions::source_version(&b, &k, v)).await?
        };
        let (o, choice) = if onto_itself && src_version.is_none() {
            if !replace {
                return Err(s3_error!(
                    InvalidRequest,
                    "copying an object onto itself needs the REPLACE metadata directive"
                ));
            }
            if condition != Condition::Always {
                return Err(s3_error!(
                    NotImplemented,
                    "a conditional copy of an object onto itself is not supported"
                ));
            }
            if in_place {
                blocking(move || {
                    dst.check_lock_request(&lock)?;
                    // Only headers change here: the content stays as it was encrypted.
                    let s = dst.head(&key)?;
                    let sealed = dst.is_sealed(&s)?;
                    let unchanged = match choice {
                        Choice::Plain => !sealed || s.sse.is_some_and(|r| r.mode == Mode::S3),
                        Choice::S3 => s.sse.is_some_and(|r| r.mode == Mode::S3),
                        Choice::Customer(_) => false,
                    };
                    if !unchanged || source_key.is_some() {
                        return Err(StoreError::Conflict(
                        "an object's encryption cannot be changed in place; copy it to a new key"
                            .into(),
                    ));
                    }
                    let o = dst.set_headers(&key, new_headers, new_tags.as_ref())?;
                    created(note, o.content_len(), &o.etag);
                    let choice = if sealed { Choice::S3 } else { Choice::Plain };
                    Ok((o, choice))
                })
                .await?
            } else {
                let spec = versions::CopySpec {
                    headers: Some(new_headers),
                    tags: new_tags,
                    condition,
                    lock,
                    sse,
                    source_key,
                    choice,
                };
                blocking(move || {
                    let done = versions::copy(&src, &src_key, None, &dst, &key, spec)?;
                    created(note, done.0.content_len(), &done.0.etag);
                    Ok(done)
                })
                .await?
            }
        } else {
            let spec = versions::CopySpec {
                headers: replace.then_some(new_headers),
                tags: new_tags,
                condition,
                lock,
                sse,
                source_key,
                choice,
            };
            blocking(move || {
                let done =
                    versions::copy(&src, &src_key, src_version.as_deref(), &dst, &key, spec)?;
                created(note, done.0.content_len(), &done.0.etag);
                Ok(done)
            })
            .await?
        };
        let a = chosen(&choice);
        Ok(S3Response::new(CopyObjectOutput {
            version_id: o.version_id,
            copy_source_version_id: copied_version,
            server_side_encryption: a.server_side,
            sse_customer_algorithm: a.customer_algorithm,
            sse_customer_key_md5: a.customer_md5,
            copy_object_result: Some(CopyObjectResult {
                e_tag: Some(etag(o.etag)),
                last_modified: Some(timestamp(o.mtime_ns)),
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    async fn list_objects(
        &self,
        req: S3Request<ListObjectsInput>,
    ) -> S3Result<S3Response<ListObjectsOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        let prefix = req.input.prefix.as_deref().unwrap_or_default();
        audit::note(&req.extensions, |e| e.prefix = Some(prefix.to_string()));
        self.permit(
            req.credentials.as_ref().map(|c| c.access_key.as_str()),
            &req.extensions,
            Some(policy::LIST_BUCKET),
            Some(&req.input.bucket),
            None,
            Some(prefix),
        )?;
        let input = req.input;
        let page = list(
            b,
            input.prefix.clone(),
            input.delimiter.clone(),
            input.marker.clone(),
            input.max_keys,
            &input.encoding_type,
        )
        .await?;
        Ok(S3Response::new(ListObjectsOutput {
            name: Some(input.bucket),
            prefix: input.prefix.map(|p| page.enc(p)),
            delimiter: input.delimiter.map(|d| page.enc(d)),
            marker: input.marker.map(|m| page.enc(m)),
            max_keys: Some(page.max as i32),
            encoding_type: input.encoding_type,
            is_truncated: Some(page.truncated),
            next_marker: page
                .next
                .as_ref()
                .filter(|_| page.truncated)
                .map(|k| page.enc(k.clone())),
            contents: page.contents,
            common_prefixes: page.prefixes,
            ..Default::default()
        }))
    }

    async fn list_objects_v2(
        &self,
        req: S3Request<ListObjectsV2Input>,
    ) -> S3Result<S3Response<ListObjectsV2Output>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        let prefix = req.input.prefix.as_deref().unwrap_or_default();
        audit::note(&req.extensions, |e| e.prefix = Some(prefix.to_string()));
        self.permit(
            req.credentials.as_ref().map(|c| c.access_key.as_str()),
            &req.extensions,
            Some(policy::LIST_BUCKET),
            Some(&req.input.bucket),
            None,
            Some(prefix),
        )?;
        let input = req.input;
        let token = input
            .continuation_token
            .as_deref()
            .map(decode_token)
            .transpose()?;
        let after = match (token, input.start_after.clone()) {
            (Some(t), Some(s)) => Some(t.max(s)),
            (t, s) => t.or(s),
        };
        let page = list(
            b,
            input.prefix.clone(),
            input.delimiter.clone(),
            after,
            input.max_keys,
            &input.encoding_type,
        )
        .await?;
        let key_count = (page.contents.as_ref().map_or(0, Vec::len)
            + page.prefixes.as_ref().map_or(0, Vec::len)) as i32;
        Ok(S3Response::new(ListObjectsV2Output {
            name: Some(input.bucket),
            prefix: input.prefix.map(|p| page.enc(p)),
            delimiter: input.delimiter.map(|d| page.enc(d)),
            start_after: input.start_after.map(|s| page.enc(s)),
            continuation_token: input.continuation_token,
            next_continuation_token: page
                .next
                .as_ref()
                .filter(|_| page.truncated)
                .map(|k| hex(k.as_bytes())),
            max_keys: Some(page.max as i32),
            key_count: Some(key_count),
            encoding_type: input.encoding_type,
            is_truncated: Some(page.truncated),
            contents: page.contents,
            common_prefixes: page.prefixes,
            ..Default::default()
        }))
    }

    async fn create_multipart_upload(
        &self,
        req: S3Request<CreateMultipartUploadInput>,
    ) -> S3Result<S3Response<CreateMultipartUploadOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        let secure = secure(&req);
        let input = req.input;
        let choice = choice!(self, input, secure);
        let h = headers(
            input.content_type,
            input.content_encoding,
            input.content_disposition,
            input.content_language,
            input.cache_control,
            input.metadata,
        );
        let tags = tag_header(input.tagging.as_deref())?;
        let lock = lock_request(
            input.object_lock_mode.as_ref().map(|m| m.as_str()),
            input.object_lock_retain_until_date,
            input.object_lock_legal_hold_status.as_ref(),
        )?;
        let key = input.key.clone();
        let sse = self.sse.clone();
        let (id, a) = blocking(move || {
            let choice = b.write_choice(&key, choice, &sse)?;
            let record = sse.new_key(&choice)?.map(|k| k.upload_record());
            let id = b.create_upload(&key, h, tags, lock, record)?;
            Ok((id, chosen(&choice)))
        })
        .await?;
        Ok(S3Response::new(CreateMultipartUploadOutput {
            server_side_encryption: a.server_side,
            sse_customer_algorithm: a.customer_algorithm,
            sse_customer_key_md5: a.customer_md5,
            bucket: Some(input.bucket),
            key: Some(input.key),
            upload_id: Some(id),
            ..Default::default()
        }))
    }

    async fn upload_part(
        &self,
        req: S3Request<UploadPartInput>,
    ) -> S3Result<S3Response<UploadPartOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        // Parts are not taken over RDMA; their empty body must not become an empty part.
        if rdma_token(&req.headers, &req.uri, req.credentials.is_some())?.is_some() {
            return Err(declined_upload());
        }
        let secure = secure(&req);
        let trailers = req.trailing_headers;
        let input = req.input;
        let customer = customer!(self, input, secure);
        let md5_of_key = customer.as_ref().map(|k| k.md5.clone());
        let mut expected = Checksum {
            checksum_crc32: input.checksum_crc32,
            checksum_crc32c: input.checksum_crc32c,
            checksum_crc64nvme: input.checksum_crc64nvme,
            checksum_sha1: input.checksum_sha1,
            checksum_sha256: input.checksum_sha256,
            ..Default::default()
        };
        let hasher = checksum::hasher(
            &expected,
            input.checksum_algorithm.as_ref().map(|a| a.as_str()),
        )?;
        let md5 = content_md5(input.content_md5.as_deref())?;
        let (id, key, number) = (input.upload_id, input.key, input.part_number);
        let (w, sink) = {
            let (b, sse) = (b.clone(), self.sse.clone());
            blocking(move || part_sink(&b, &sse, &id, &key, number, customer.as_ref())).await?
        };
        let mode = sink.as_ref().map(|(m, _)| *m);
        let (mut w, hasher, sink) =
            write_body(&b, w, hasher, input.body, sink.map(|(_, s)| s)).await?;
        let actual = hasher.finalize();
        if let Err(e) = checksum::add_trailers(&mut expected, trailers.as_ref())
            .and_then(|()| checksum::verify(&actual, &expected))
        {
            discard(&b, w).await;
            return Err(e);
        }
        let (mut md5, mut tag) = (md5, None);
        if let Some(sink) = sink {
            let (done, _, etag) = finish_sink(&b, w, sink, md5.take()).await?;
            (w, tag) = (done, etag);
        }
        let tag = blocking(move || b.commit_part(w, number, md5, tag)).await?;
        let a = answer(mode, md5_of_key);
        Ok(S3Response::new(UploadPartOutput {
            server_side_encryption: a.server_side,
            sse_customer_algorithm: a.customer_algorithm,
            sse_customer_key_md5: a.customer_md5,
            e_tag: Some(etag(tag)),
            checksum_crc32: actual.checksum_crc32,
            checksum_crc32c: actual.checksum_crc32c,
            checksum_crc64nvme: actual.checksum_crc64nvme,
            checksum_sha1: actual.checksum_sha1,
            checksum_sha256: actual.checksum_sha256,
            ..Default::default()
        }))
    }

    async fn upload_part_copy(
        &self,
        req: S3Request<UploadPartCopyInput>,
    ) -> S3Result<S3Response<UploadPartCopyOutput>> {
        let secure = secure(&req);
        let creds = req.credentials.as_ref();
        let input = req.input;
        let (src_bucket, src_key, src_version) = source(&input.copy_source)?;
        let src = self.bucket(creds, &src_bucket, false)?;
        audit::note(&req.extensions, |e| {
            e.copy_source = Some(format!("{src_bucket}/{src_key}"));
        });
        self.permit(
            creds.map(|c| c.access_key.as_str()),
            &req.extensions,
            Some(source_action(src_version.as_deref())),
            Some(&src_bucket),
            Some(&src_key),
            None,
        )?;
        let dst = self.bucket(creds, &input.bucket, true)?;
        let source_key = customer!(copy_source self, input, secure);
        let customer = customer!(self, input, secure);
        let md5_of_key = customer.as_ref().map(|k| k.md5.clone());
        let sse = self.sse.clone();
        copy_preconditions(
            &src,
            &src_key,
            src_version.as_deref(),
            input.copy_source_if_match,
            input.copy_source_if_none_match,
            input.copy_source_if_modified_since,
            input.copy_source_if_unmodified_since,
        )
        .await?;
        let (id, key, number, range) = (
            input.upload_id,
            input.key,
            input.part_number,
            input.copy_source_range,
        );
        let (tag, mtime, mode, copied_version) = blocking(move || {
            let s = versions::object(&src, &src_key, src_version.as_deref())?;
            let copied_version = match src.versioning()? {
                Versioning::Never => None,
                _ => Some(src.version_id_of(s.ino)?),
            };
            let from = src.open_sealed(&s, &sse, source_key.as_ref())?;
            if from.is_some() && dst.upload_sse(&id, &key)?.is_none() {
                return Err(StoreError::Invalid(
                    "the source is encrypted and the upload is not".into(),
                ));
            }
            let size = from.as_ref().map_or(s.size, |f| f.size);
            let (offset, len) = copy_range(range.as_deref(), size)
                .map_err(|e| StoreError::Invalid(e.to_string()))?;
            let (mut w, sink) = part_sink(&dst, &sse, &id, &key, number, customer.as_ref())?;
            let (mode, mut sink) = sink.unzip();
            let copied = dst
                .copy_content(&src, &s, from.as_ref(), offset, len, &mut w, sink.as_mut())
                .and_then(|()| sink.map(|k| dst.finish_sink(&mut w, k)).transpose());
            let tag = match copied {
                Ok(done) => done
                    .filter(|d| d.record.mode == Mode::S3)
                    .map(|d| hex(&d.md5)),
                Err(e) => {
                    dst.discard(w);
                    return Err(e);
                }
            };
            Ok((
                dst.commit_part(w, number, None, tag)?,
                SystemTime::now(),
                mode,
                copied_version,
            ))
        })
        .await?;
        let a = answer(mode, md5_of_key);
        Ok(S3Response::new(UploadPartCopyOutput {
            copy_source_version_id: copied_version,
            server_side_encryption: a.server_side,
            sse_customer_algorithm: a.customer_algorithm,
            sse_customer_key_md5: a.customer_md5,
            copy_part_result: Some(CopyPartResult {
                e_tag: Some(etag(tag)),
                last_modified: Some(Timestamp::from(mtime)),
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    async fn list_parts(
        &self,
        req: S3Request<ListPartsInput>,
    ) -> S3Result<S3Response<ListPartsOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        let input = req.input;
        let (id, key) = (input.upload_id.clone(), input.key.clone());
        let parts = blocking(move || b.list_parts(&id, &key)).await?;
        let after = input.part_number_marker.unwrap_or(0);
        let max = input.max_parts.unwrap_or(1000).clamp(0, 1000) as usize;
        let rest: Vec<_> = parts.into_iter().filter(|p| p.number > after).collect();
        let truncated = rest.len() > max;
        let page: Vec<_> = rest.into_iter().take(max).collect();
        Ok(S3Response::new(ListPartsOutput {
            bucket: Some(input.bucket),
            key: Some(input.key),
            upload_id: Some(input.upload_id),
            part_number_marker: input.part_number_marker,
            next_part_number_marker: page.last().map(|p| p.number).filter(|_| truncated),
            max_parts: Some(max as i32),
            is_truncated: Some(truncated),
            parts: Some(
                page.into_iter()
                    .map(|p| Part {
                        part_number: Some(p.number),
                        size: Some(p.size as i64),
                        e_tag: Some(etag(p.etag)),
                        last_modified: Some(timestamp(p.mtime_ns)),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        }))
    }

    async fn list_multipart_uploads(
        &self,
        req: S3Request<ListMultipartUploadsInput>,
    ) -> S3Result<S3Response<ListMultipartUploadsOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, false)?;
        let prefix = req.input.prefix.as_deref().unwrap_or_default();
        audit::note(&req.extensions, |e| e.prefix = Some(prefix.to_string()));
        self.permit(
            req.credentials.as_ref().map(|c| c.access_key.as_str()),
            &req.extensions,
            Some(policy::LIST_UPLOADS),
            Some(&req.input.bucket),
            None,
            Some(prefix),
        )?;
        let input = req.input;
        let prefix = input.prefix.clone().unwrap_or_default();
        let uploads = blocking(move || b.list_uploads(&prefix)).await?;
        let max = input.max_uploads.unwrap_or(1000).clamp(0, 1000) as usize;
        let truncated = uploads.len() > max;
        Ok(S3Response::new(ListMultipartUploadsOutput {
            bucket: Some(input.bucket),
            prefix: input.prefix,
            max_uploads: Some(max as i32),
            is_truncated: Some(truncated),
            uploads: Some(
                uploads
                    .into_iter()
                    .take(max)
                    .map(|u| MultipartUpload {
                        key: Some(u.key),
                        upload_id: Some(u.id),
                        initiated: Some(timestamp(u.initiated_ns)),
                        ..Default::default()
                    })
                    .collect(),
            ),
            ..Default::default()
        }))
    }

    async fn complete_multipart_upload(
        &self,
        req: S3Request<CompleteMultipartUploadInput>,
    ) -> S3Result<S3Response<CompleteMultipartUploadOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        let secure = secure(&req);
        let input = req.input;
        // Optional on a completion; a key that is sent must be the upload's.
        let customer = customer!(self, input, secure);
        let condition = write_condition(input.if_match.as_ref(), input.if_none_match.as_ref())?;
        let parts: Vec<(i32, String)> = input
            .multipart_upload
            .and_then(|m| m.parts)
            .unwrap_or_default()
            .into_iter()
            .map(|p| {
                Ok((
                    p.part_number
                        .ok_or_else(|| s3_error!(InvalidPart, "a part has no number"))?,
                    p.e_tag.map(|e| e.value().to_owned()).unwrap_or_default(),
                ))
            })
            .collect::<S3Result<_>>()?;
        let (bucket, key, id) = (input.bucket, input.key, input.upload_id);
        // A condition that fails now gets its status; one that fails at the publish is reported
        // in the body of the 200 below.
        if condition != Condition::Always {
            let (b, id, key, c) = (b.clone(), id.clone(), key.clone(), condition.clone());
            blocking(move || b.check_completion(&id, &key, &c)).await?;
        }
        let note = self.watch(
            req.credentials.as_ref(),
            &bucket,
            &key,
            Event::CompleteMultipartUpload,
        );
        let sse = self.sse.clone();
        let mode = {
            let (b, id, key, sse) = (b.clone(), id.clone(), key.clone(), sse.clone());
            blocking(move || {
                // A missing upload is reported by the completion itself, below.
                let record = match b.upload_sse(&id, &key) {
                    Ok(r) => r,
                    Err(_) => return Ok(None),
                };
                if let Some(c) = &customer {
                    let Some(r) = &record else {
                        return Err(crate::sse::SseError::NotEncrypted.into());
                    };
                    sse.upload_key(r, Some(c))?;
                }
                Ok(record.map(|r| r.mode))
            })
            .await?
        };
        let a = answer(mode, None);
        let server_side = a.server_side.clone();
        let versioned = {
            let b = b.clone();
            blocking(move || b.versioning()).await? != Versioning::Never
        };
        let completion = async move {
            let k = key.clone();
            let o = blocking(move || {
                let o = b.complete_upload(&id, &k, &parts, condition, &sse)?;
                created(note, o.content_len(), &o.etag);
                Ok(o)
            })
            .await?;
            Ok::<_, S3Error>(CompleteMultipartUploadOutput {
                version_id: o.version_id,
                server_side_encryption: a.server_side,
                bucket: Some(bucket),
                key: Some(key),
                e_tag: Some(etag(o.etag)),
                ..Default::default()
            })
        };
        // `x-amz-version-id` is a response header, so a versioned bucket is answered only once
        // the object is assembled.
        if versioned {
            return Ok(S3Response::new(completion.await?));
        }
        // Assembling a large object takes a while: s3s keeps the connection alive meanwhile.
        Ok(S3Response::new(CompleteMultipartUploadOutput {
            server_side_encryption: server_side,
            future: Some(Box::pin(completion)),
            ..Default::default()
        }))
    }

    async fn abort_multipart_upload(
        &self,
        req: S3Request<AbortMultipartUploadInput>,
    ) -> S3Result<S3Response<AbortMultipartUploadOutput>> {
        let b = self.bucket(req.credentials.as_ref(), &req.input.bucket, true)?;
        let (id, key) = (req.input.upload_id, req.input.key);
        blocking(move || b.abort_upload(&id, &key)).await?;
        Ok(S3Response::new(AbortMultipartUploadOutput::default()))
    }
}

/// One listing page, ready for either ListObjects version.
struct Page {
    contents: Option<Vec<Object>>,
    prefixes: Option<Vec<CommonPrefix>>,
    truncated: bool,
    /// The last key or prefix returned (raw).
    next: Option<String>,
    max: usize,
    url: bool,
}

impl Page {
    fn enc(&self, s: String) -> String {
        if self.url {
            url_encode(&s)
        } else {
            s
        }
    }
}

async fn list(
    b: Arc<Bucket>,
    prefix: Option<String>,
    delimiter: Option<String>,
    after: Option<String>,
    max_keys: Option<i32>,
    encoding: &Option<EncodingType>,
) -> S3Result<Page> {
    let max = max_keys.unwrap_or(1000).clamp(0, 1000) as usize;
    let url = encoding
        .as_ref()
        .is_some_and(|e| e.as_str() == EncodingType::URL);
    let prefix = prefix.unwrap_or_default();
    let (items, truncated) =
        blocking(move || b.list(&prefix, delimiter.as_deref(), after.as_deref(), max)).await?;
    let mut page = Page {
        contents: None,
        prefixes: None,
        truncated,
        next: None,
        max,
        url,
    };
    let (mut contents, mut prefixes) = (Vec::new(), Vec::new());
    for item in items {
        match item {
            Listed::Object { key, object } => {
                page.next = Some(key.clone());
                contents.push(Object {
                    key: Some(page.enc(key)),
                    size: Some(object.content_len() as i64),
                    last_modified: Some(timestamp(object.mtime_ns)),
                    e_tag: Some(etag(object.etag)),
                    ..Default::default()
                });
            }
            Listed::Prefix(p) => {
                page.next = Some(p.clone());
                prefixes.push(CommonPrefix {
                    prefix: Some(page.enc(p)),
                });
            }
        }
    }
    page.contents = (!contents.is_empty()).then_some(contents);
    page.prefixes = (!prefixes.is_empty()).then_some(prefixes);
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_base64_digests() {
        assert_eq!(
            content_md5(Some("kAFQmDzST7DWlj99KOF/cg=="))
                .unwrap()
                .map(|d| hex(&d)),
            Some("900150983cd24fb0d6963f7d28e17f72".to_string())
        );
        assert!(content_md5(Some("not base64!")).is_err());
        assert!(content_md5(Some("AAAA")).is_err());
        assert_eq!(base64_decode("aGk="), Some(b"hi".to_vec()));
    }

    #[test]
    fn encodes_listing_keys_and_tokens() {
        assert_eq!(url_encode("a b/c+d%é"), "a%20b/c%2Bd%25%C3%A9");
        let t = hex("photos/2024/x y".as_bytes());
        assert_eq!(decode_token(&t).unwrap(), "photos/2024/x y");
        assert!(decode_token("zz").is_err());
        assert!(decode_token("abc").is_err());
    }

    #[test]
    fn preconditions_follow_rfc_7232_order() {
        let tag = |s: &str| ETagCondition::ETag(ETag::Strong(s.into()));
        let at = |secs: u64| Timestamp::from(UNIX_EPOCH + Duration::from_secs(secs));
        /// The object: ETag `abc`, modified at 1000.5 s.
        fn check(
            m: Option<&ETagCondition>,
            nm: Option<&ETagCondition>,
            ms: Option<&Timestamp>,
            us: Option<&Timestamp>,
        ) -> Option<S3ErrorCode> {
            preconditions("abc", 1_000_500_000_000, m, nm, ms, us)
                .err()
                .map(|e| e.code().clone())
        }
        assert_eq!(check(None, None, None, None), None);
        assert_eq!(
            check(Some(&tag("x")), None, None, None),
            Some(S3ErrorCode::PreconditionFailed)
        );
        // A matching If-Match overrides If-Unmodified-Since.
        assert_eq!(check(Some(&tag("abc")), None, None, Some(&at(10))), None);
        assert_eq!(
            check(None, None, None, Some(&at(999))),
            Some(S3ErrorCode::PreconditionFailed)
        );
        // Whole seconds: modified at 1000.5 is not after 1000.
        assert_eq!(check(None, None, None, Some(&at(1_000))), None);
        assert_eq!(
            check(None, Some(&tag("abc")), None, None),
            Some(S3ErrorCode::NotModified)
        );
        assert_eq!(
            check(None, Some(&ETagCondition::Any), None, None),
            Some(S3ErrorCode::NotModified)
        );
        // A non-matching If-None-Match overrides If-Modified-Since.
        assert_eq!(check(None, Some(&tag("x")), Some(&at(2_000)), None), None);
        assert_eq!(
            check(None, None, Some(&at(1_000)), None),
            Some(S3ErrorCode::NotModified)
        );
        assert_eq!(check(None, None, Some(&at(999)), None), None);
    }

    #[test]
    fn parses_copy_ranges() {
        assert_eq!(copy_range(None, 10).unwrap(), (0, 10));
        assert_eq!(copy_range(Some("bytes=2-5"), 10).unwrap(), (2, 4));
        assert!(copy_range(Some("bytes=5-10"), 10).is_err());
        assert!(copy_range(Some("bytes=6-5"), 10).is_err());
        assert!(copy_range(Some("2-5"), 10).is_err());
    }
}
