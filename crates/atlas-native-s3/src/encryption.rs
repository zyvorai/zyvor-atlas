// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Default bucket encryption (`docs/NATIVE_S3_SSE.md`): the setting on the bucket's root, what it
//! asks of a write, and the S3 requests that change it. SSE-S3 only.
//!
//! With a default set nothing is stored in the clear: a setting that cannot be read, or a gateway
//! without the keys, refuses the write.

use std::sync::Arc;

use atlas_native::ROOT_INO;
use s3s::{dto::*, s3_error, S3Error, S3ErrorCode, S3Response, S3Result};

use crate::{
    service::blocking,
    sse::{Choice, Sse, AES256},
    store::{io, Bucket, StoreError},
};

const ENCRYPTION_XATTR: &str = "user.atlas.s3.encryption";

impl Bucket {
    /// Whether new objects are encrypted with SSE-S3 when the request does not say. A setting
    /// that cannot be read (damaged, or written by a newer build) is an error, never "none".
    pub fn default_encryption(&self) -> Result<bool, StoreError> {
        match self.ops.getxattr(ROOT_INO, ENCRYPTION_XATTR) {
            Ok(v) if v == AES256.as_bytes() => Ok(true),
            Ok(_) => Err(StoreError::Io(libc::EINVAL)),
            Err(libc::ENODATA) => Ok(false),
            Err(e) => Err(io(e)),
        }
    }

    pub fn set_default_encryption(&self) -> Result<(), StoreError> {
        self.writable()?;
        self.ops
            .setxattr(ROOT_INO, ENCRYPTION_XATTR, AES256.as_bytes(), false, false)
            .map_err(io)
    }

    pub fn delete_default_encryption(&self) -> Result<(), StoreError> {
        self.writable()?;
        match self.ops.removexattr(ROOT_INO, ENCRYPTION_XATTR) {
            Ok(()) | Err(libc::ENODATA) => Ok(()),
            Err(e) => Err(io(e)),
        }
    }

    /// The encryption of a new object at `key` whose request asked for `asked`. A key ending in
    /// `/` holds no content, so the default does not apply to it.
    pub(crate) fn write_choice(
        &self,
        key: &str,
        asked: Choice,
        sse: &Sse,
    ) -> Result<Choice, StoreError> {
        if !matches!(asked, Choice::Plain) || key.ends_with('/') || !self.default_encryption()? {
            return Ok(asked);
        }
        if !sse.offers_s3() {
            return Err(StoreError::EncryptionUnavailable);
        }
        Ok(Choice::S3)
    }

    /// Whether the object at `key` is in the clear although the bucket encrypts by default, so
    /// that a copy onto itself must write it again.
    pub(crate) fn needs_sealing(&self, key: &str) -> Result<bool, StoreError> {
        if key.ends_with('/') || !self.default_encryption()? {
            return Ok(false);
        }
        let o = self.head(key)?;
        Ok(!self.is_sealed(&o)?)
    }
}

/// The refusal of a multipart upload that was created, in the clear, before the default was set.
pub(crate) fn unencrypted_upload() -> StoreError {
    StoreError::InvalidRequest(
        "the bucket encrypts by default and this upload is not encrypted: abort it and start again"
            .into(),
    )
}

fn unsupported(what: &'static str) -> S3Error {
    S3Error::with_message(S3ErrorCode::NotImplemented, what)
}

/// Accepts exactly what [`get`] reports: one rule, SSE-S3. Anything that would be ignored is
/// refused.
fn check(config: &ServerSideEncryptionConfiguration) -> S3Result<()> {
    let [rule] = config.rules.as_slice() else {
        return Err(s3_error!(
            MalformedXML,
            "a configuration has exactly one rule"
        ));
    };
    let blocks = rule
        .blocked_encryption_types
        .as_ref()
        .and_then(|b| b.encryption_type.as_ref())
        .is_some_and(|t| t.iter().any(|t| t.as_str() != "NONE"));
    if blocks {
        return Err(unsupported("blocking encryption types is not supported"));
    }
    if rule.bucket_key_enabled == Some(true) {
        return Err(unsupported("SSE-KMS is not supported"));
    }
    let Some(by_default) = &rule.apply_server_side_encryption_by_default else {
        return Err(s3_error!(
            MalformedXML,
            "a rule needs ApplyServerSideEncryptionByDefault"
        ));
    };
    match by_default.sse_algorithm.as_str() {
        AES256 if by_default.kms_master_key_id.is_none() => Ok(()),
        AES256 => Err(s3_error!(InvalidArgument, "AES256 takes no KMSMasterKeyID")),
        "aws:kms" | "aws:kms:dsse" => Err(unsupported("SSE-KMS is not supported")),
        _ => Err(s3_error!(MalformedXML, "the only SSEAlgorithm is AES256")),
    }
}

pub(crate) async fn put(
    b: Arc<Bucket>,
    sse: &Sse,
    input: PutBucketEncryptionInput,
) -> S3Result<S3Response<PutBucketEncryptionOutput>> {
    check(&input.server_side_encryption_configuration)?;
    // A default this gateway cannot honour would refuse every write.
    if !sse.offers_s3() {
        return Err(unsupported("SSE-S3 is not enabled"));
    }
    blocking(move || b.set_default_encryption()).await?;
    Ok(S3Response::new(PutBucketEncryptionOutput::default()))
}

pub(crate) async fn get(b: Arc<Bucket>) -> S3Result<S3Response<GetBucketEncryptionOutput>> {
    if !blocking(move || b.default_encryption()).await? {
        let mut err = S3Error::with_message(
            S3ErrorCode::Custom("ServerSideEncryptionConfigurationNotFoundError".into()),
            "the bucket has no default encryption",
        );
        err.set_status_code(http::StatusCode::NOT_FOUND);
        return Err(err);
    }
    let rule = ServerSideEncryptionRule {
        apply_server_side_encryption_by_default: Some(ServerSideEncryptionByDefault {
            sse_algorithm: ServerSideEncryption::from_static(AES256),
            kms_master_key_id: None,
        }),
        blocked_encryption_types: None,
        bucket_key_enabled: Some(false),
    };
    Ok(S3Response::new(GetBucketEncryptionOutput {
        server_side_encryption_configuration: Some(ServerSideEncryptionConfiguration {
            rules: vec![rule],
        }),
    }))
}

pub(crate) async fn delete(b: Arc<Bucket>) -> S3Result<S3Response<DeleteBucketEncryptionOutput>> {
    blocking(move || b.delete_default_encryption()).await?;
    Ok(S3Response::new(DeleteBucketEncryptionOutput::default()))
}
