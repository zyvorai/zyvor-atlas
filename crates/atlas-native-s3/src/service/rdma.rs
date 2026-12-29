// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! GET and PUT through an [`ObjectTransfer`]. The caller has already verified the signature and
//! the access key's grant on the bucket (and, for a PUT, that it is writable).
//!
//! Data moves one [`CHUNK`] at a time, each on the blocking pool, so a request that is abandoned
//! stops at the next chunk: its temporary file is left for [`Bucket::remove_leftovers`] and
//! nothing is published.

use super::{created, Notice};
use crate::{versioning::Versioning, versioning_api::lock_request};
use std::{
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use futures_util::StreamExt;
use s3s::{dto::*, s3_error, S3Error, S3ErrorCode, S3Request, S3Response, S3Result};

use super::{
    blocking, content_md5, discard, etag, headers, read_stream, s3_err, tag_header,
    write_condition, Gateway,
};
use crate::{
    checksum,
    rdma::{
        declined_headers, declined_upload, ClientMemory, ObjectTransfer, RdmaToken, TransferError,
        BYTES_HEADER, MAX_PUT_BYTES, REPLY_HEADER,
    },
    store::{Bucket, ObjectSpec, StoreError, CHUNK},
};

fn transfer_err(e: TransferError) -> S3Error {
    let code = match e {
        TransferError::BadToken => S3ErrorCode::InvalidArgument,
        TransferError::Declined | TransferError::Failed(_) => S3ErrorCode::InternalError,
    };
    S3Error::with_message(code, e.to_string())
}

/// `None` when the transport declines.
async fn open(
    transfer: Arc<dyn ObjectTransfer>,
    token: RdmaToken,
) -> S3Result<Option<Box<dyn ClientMemory>>> {
    match tokio::task::spawn_blocking(move || transfer.open(&token)).await {
        Ok(Ok(memory)) => Ok(Some(memory)),
        Ok(Err(TransferError::Declined)) => Ok(None),
        Ok(Err(e)) => Err(transfer_err(e)),
        Err(_) => Err(s3_error!(InternalError, "a transfer task failed")),
    }
}

fn completed<T>(output: T, status: &'static str, bytes: u64) -> S3Response<T> {
    let mut resp = S3Response::new(output);
    resp.headers
        .insert(REPLY_HEADER, http::HeaderValue::from_static(status));
    resp.headers.insert(BYTES_HEADER, bytes.into());
    resp
}

/// Answers a GET of `len` bytes of file `ino` from `start`; `output` has everything but the body.
/// A declined GET is answered over HTTP, marked as declined.
pub(super) async fn get(
    gateway: &Gateway,
    token: RdmaToken,
    b: Arc<Bucket>,
    ino: u64,
    (start, len): (u64, u64),
    mut output: GetObjectOutput,
) -> S3Result<S3Response<GetObjectOutput>> {
    let status = if output.content_range.is_some() {
        "206"
    } else {
        "200"
    };
    // An empty object needs no memory, only a transport to say so.
    let memory = match gateway.transfer.clone() {
        None => None,
        Some(_) if len == 0 => {
            output.content_length = Some(0);
            return Ok(completed(output, status, 0));
        }
        Some(t) => open(t, token).await?,
    };
    let Some(mut memory) = memory else {
        output.body = Some(read_stream(b, ino, None, start, len));
        let mut resp = S3Response::new(output);
        declined_headers(&mut resp.headers);
        return Ok(resp);
    };
    if memory.len() < len {
        return Err(s3_error!(
            InvalidRequest,
            "the client memory is smaller than the {len} bytes requested"
        ));
    }
    let mut done = 0;
    while done < len {
        let n = (len - done).min(CHUNK as u64) as usize;
        let b = b.clone();
        memory = tokio::task::spawn_blocking(move || {
            let data = b.read(ino, start + done, n).map_err(s3_err)?;
            if data.len() != n {
                return Err(s3_error!(
                    InternalError,
                    "the object shrank while it was read"
                ));
            }
            memory.write(done, &data).map_err(transfer_err)?;
            Ok(memory)
        })
        .await
        .map_err(|_| s3_error!(InternalError, "a transfer task failed"))??;
        done += n as u64;
    }
    drop(memory);
    output.content_length = Some(0);
    Ok(completed(output, status, len))
}

/// Refuses an overwrite of a locked object before any data moves; the publish judges it again.
fn refuse_if_retained(b: &Bucket, key: &str) -> Result<(), StoreError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    // A versioned bucket keeps the locked version, so the key may take a new one.
    if b.versioning()? != Versioning::Never {
        return Ok(());
    }
    match b.retention(key, None) {
        Ok(until) if until > now => Err(StoreError::Locked(format!(
            "the object is retention-locked until {until} (unix seconds)"
        ))),
        Ok(_) | Err(StoreError::NoSuchKey) => Ok(()),
        Err(e) => Err(e),
    }
}

/// A PUT whose data is in the client's memory. The request body is empty, so every way out other
/// than a verified, complete transfer must leave the key as it was.
pub(super) async fn put(
    gateway: &Gateway,
    token: RdmaToken,
    b: Arc<Bucket>,
    req: S3Request<PutObjectInput>,
    note: Option<Notice>,
) -> S3Result<S3Response<PutObjectOutput>> {
    let Some(transfer) = gateway.transfer.clone() else {
        return Err(declined_upload());
    };
    let input = req.input;
    // Nothing here encrypts: a client that asked for it sends the data over HTTP.
    if input.server_side_encryption.is_some()
        || input.sse_customer_algorithm.is_some()
        || input.sse_customer_key.is_some()
        || input.ssekms_key_id.is_some()
    {
        return Err(declined_upload());
    }
    if input.key.ends_with('/') {
        return Err(s3_error!(
            InvalidArgument,
            "a key ending in `/` holds no data, so it cannot be written over RDMA"
        ));
    }
    // Nor here where the bucket encrypts by default: the data comes over HTTP instead.
    let encrypted = {
        let b = b.clone();
        blocking(move || b.default_encryption()).await?
    };
    if encrypted {
        return Err(declined_upload());
    }
    let condition = write_condition(input.if_match.as_ref(), input.if_none_match.as_ref())?;
    let tags = tag_header(input.tagging.as_deref())?;
    let lock = lock_request(
        input.object_lock_mode.as_ref().map(|m| m.as_str()),
        input.object_lock_retain_until_date.clone(),
        input.object_lock_legal_hold_status.as_ref(),
    )?;
    let expected = Checksum {
        checksum_crc32: input.checksum_crc32,
        checksum_crc32c: input.checksum_crc32c,
        checksum_crc64nvme: input.checksum_crc64nvme,
        checksum_sha1: input.checksum_sha1,
        checksum_sha256: input.checksum_sha256,
        ..Default::default()
    };
    // The signature does not cover the data, so the client's checksum is what protects it.
    if expected == Checksum::default() {
        return Err(s3_error!(
            InvalidRequest,
            "a PUT over RDMA needs an x-amz-checksum-* header"
        ));
    }
    let mut hasher = checksum::hasher(
        &expected,
        input.checksum_algorithm.as_ref().map(|a| a.as_str()),
    )?;
    let md5 = content_md5(input.content_md5.as_deref())?;
    if let Some(mut body) = input.body {
        while let Some(chunk) = body.next().await {
            if !chunk.map_err(|_| s3_error!(IncompleteBody))?.is_empty() {
                return Err(s3_error!(
                    InvalidArgument,
                    "a request with x-amz-rdma-token has an empty body"
                ));
            }
        }
    }
    {
        let (b, key, c) = (b.clone(), input.key.clone(), condition.clone());
        blocking(move || {
            b.check_lock_request(&lock)?;
            b.check(&key, &c)?;
            refuse_if_retained(&b, &key)
        })
        .await?;
    }
    let Some(mut memory) = open(transfer, token).await? else {
        return Err(declined_upload());
    };
    let len = memory.len();
    if len == 0 {
        return Err(s3_error!(
            InvalidArgument,
            "a PUT over RDMA moves at least one byte; write an empty object over HTTP"
        ));
    }
    if len > MAX_PUT_BYTES {
        return Err(s3_error!(EntityTooLarge));
    }
    let spec = ObjectSpec {
        headers: headers(
            input.content_type,
            input.content_encoding,
            input.content_disposition,
            input.content_language,
            input.cache_control,
            input.metadata,
        ),
        tags,
        condition,
        lock,
        sse: None,
    };
    let target = {
        let (b, key, spec) = (b.clone(), input.key.clone(), spec.clone());
        blocking(move || b.prepare_put(&key, &spec)).await?
    };
    let Some((parent, name)) = target else {
        return Err(s3_error!(InternalError, "the key has no file name"));
    };
    let mut w = {
        let b = b.clone();
        blocking(move || b.writer(parent)).await?
    };
    let mut done = 0;
    while done < len {
        let n = (len - done).min(CHUNK as u64) as usize;
        let bucket = b.clone();
        let joined = tokio::task::spawn_blocking(move || {
            let mut data = vec![0; n];
            let r = memory
                .read(done, &mut data)
                .map_err(transfer_err)
                .and_then(|()| {
                    hasher.update(&data);
                    bucket.write(&mut w, &data).map_err(s3_err)
                });
            (memory, w, hasher, r)
        })
        .await
        .map_err(|_| s3_error!(InternalError, "a transfer task failed"))?;
        let r;
        (memory, w, hasher, r) = joined;
        if let Err(e) = r {
            discard(&b, w).await;
            return Err(e);
        }
        done += n as u64;
    }
    // The client's memory is released before the object becomes visible.
    drop(memory);
    let actual = hasher.finalize();
    if let Err(e) = checksum::verify(&actual, &expected) {
        discard(&b, w).await;
        return Err(e);
    }
    let key = input.key;
    let o = blocking(move || {
        let o = b.commit(w, &key, &name, md5, None, spec)?;
        created(note, o.size, &o.etag);
        Ok(o)
    })
    .await?;
    Ok(completed(
        PutObjectOutput {
            e_tag: Some(etag(o.etag)),
            version_id: o.version_id,
            checksum_crc32: actual.checksum_crc32,
            checksum_crc32c: actual.checksum_crc32c,
            checksum_crc64nvme: actual.checksum_crc64nvme,
            checksum_sha1: actual.checksum_sha1,
            checksum_sha256: actual.checksum_sha256,
            ..Default::default()
        },
        "200",
        len,
    ))
}
