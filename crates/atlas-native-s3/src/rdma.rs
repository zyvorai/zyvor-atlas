// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! The transport-independent half of S3 over RDMA: how a request asks for it, what a transport
//! must do, and when the gateway declines.
//!
//! A client registers memory, describes it in [`TOKEN_HEADER`] and sends an ordinary signed S3
//! request with no object data in its body (PUT) or expecting none in the response's (GET). The
//! gateway moves the bytes through an [`ObjectTransfer`] and answers with [`REPLY_HEADER`].
//!
//! **There is no transport in this crate**, and the `atlas-native-s3` binary has no setting that
//! adds one: it always declines. Only code that passes its own [`ObjectTransfer`] to
//! [`crate::service::Gateway::with_object_transfer`] enables transfers, and the only one that
//! exists is the in-memory fake in this crate's tests.
//!
//! The header names are those of NVIDIA's cuObject documentation. The reply values (200, 206,
//! 501) and the fallback rules come from a draft "S3 RDMA Protocol Specification" that vendors
//! follow, not from a published AWS standard.

use std::fmt;

use http::{HeaderMap, Uri};
use s3s::{s3_error, S3Error, S3Result};

/// Request header describing the client's registered memory.
pub const TOKEN_HEADER: &str = "x-amz-rdma-token";
/// Response header: [`REPLY_DECLINED`], or the status of a completed transfer (200 or 206).
pub const REPLY_HEADER: &str = "x-amz-rdma-reply";
/// Response header: object bytes moved by a completed transfer. A vendor convention.
pub const BYTES_HEADER: &str = "x-amz-rdma-bytes-transferred";
/// The reply when the gateway did not use RDMA.
pub const REPLY_DECLINED: &str = "501";
/// Longest token accepted.
pub const MAX_TOKEN_BYTES: usize = 4096;
/// Largest object one PUT may move (S3's limit for a single PUT).
pub const MAX_PUT_BYTES: u64 = 5 << 30;

/// A token as the client sent it. It can carry the keys to the client's memory, so it is never
/// part of `Debug` output, an error or a log line.
pub struct RdmaToken(String);

impl RdmaToken {
    /// The value, for a transport to parse.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for RdmaToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RdmaToken(<redacted>)")
    }
}

/// Why a transport did not move data. It carries only fixed text, so a token cannot reach an
/// error message through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TransferError {
    /// This transport cannot serve the request (another RDMA stack, no capacity left): the client
    /// falls back to HTTP. Only [`ObjectTransfer::open`] may return it.
    #[error("the RDMA transfer was declined")]
    Declined,
    #[error("the RDMA token is not valid")]
    BadToken,
    #[error("the RDMA transfer failed: {0}")]
    Failed(&'static str),
}

/// An RDMA stack.
pub trait ObjectTransfer: Send + Sync + fmt::Debug {
    /// Binds to the memory `token` describes without moving any data. Blocks.
    fn open(&self, token: &RdmaToken) -> Result<Box<dyn ClientMemory>, TransferError>;
}

/// One request's view of the client's memory, at offsets from its start.
///
/// Calls block. Each must have finished touching the client's memory when it returns, must give
/// up after a bounded time, and must move the whole slice or fail. Dropping the value releases
/// whatever `open` bound; nothing may touch the client's memory afterwards. A request that is
/// cancelled drops it after at most the call in progress.
pub trait ClientMemory: Send {
    /// Bytes the token describes. On PUT this is exactly the object's length.
    fn len(&self) -> u64;

    fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Copies `data` into the client's memory (RDMA WRITE).
    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), TransferError>;

    /// Fills `buf` from the client's memory (RDMA READ).
    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), TransferError>;
}

/// The request's token, if it has one. A token must be covered by the request's signature.
pub(crate) fn token(
    headers: &HeaderMap,
    uri: &Uri,
    authenticated: bool,
) -> S3Result<Option<RdmaToken>> {
    let mut values = headers.get_all(TOKEN_HEADER).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err(s3_error!(InvalidArgument, "{TOKEN_HEADER} is repeated"));
    }
    // s3s already refuses unsigned `x-amz-*` headers; this does not depend on its configuration.
    if !authenticated || !is_signed(headers, uri) {
        return Err(s3_error!(AccessDenied, "{TOKEN_HEADER} must be signed"));
    }
    match value.to_str() {
        Ok(v) if !v.is_empty() && v.len() <= MAX_TOKEN_BYTES => Ok(Some(RdmaToken(v.to_owned()))),
        _ => Err(s3_error!(InvalidArgument, "{TOKEN_HEADER} is not valid")),
    }
}

/// Whether the SigV4 signed-header list, of the `Authorization` header or of a presigned URL,
/// names the token.
fn is_signed(headers: &HeaderMap, uri: &Uri) -> bool {
    let listed = |list: &str| {
        list.split(';')
            .any(|n| n.eq_ignore_ascii_case(TOKEN_HEADER))
    };
    if let Some(auth) = headers.get(http::header::AUTHORIZATION) {
        return auth.to_str().is_ok_and(|a| {
            a.split([',', ' '])
                .filter_map(|p| p.trim().strip_prefix("SignedHeaders="))
                .any(listed)
        });
    }
    uri.query().is_some_and(|q| {
        q.split('&')
            .filter_map(|p| p.strip_prefix("X-Amz-SignedHeaders="))
            .any(|v| listed(&v.replace("%3B", ";").replace("%3b", ";")))
    })
}

/// Marks a response or error with the reply that tells the client to use HTTP.
pub(crate) fn declined_headers(headers: &mut HeaderMap) {
    headers.insert(REPLY_HEADER, http::HeaderValue::from_static(REPLY_DECLINED));
}

/// The answer to an upload the gateway will not take over RDMA. Its body was empty, so nothing
/// may be stored: the client sends the request again with the data and without the token.
pub(crate) fn declined_upload() -> S3Error {
    let mut err = s3_error!(
        NotImplemented,
        "RDMA was declined; send the data in the request body, without x-amz-rdma-token"
    );
    // These replace the response's headers, so the body's type is repeated.
    let mut headers = HeaderMap::new();
    headers.insert(
        http::header::CONTENT_TYPE,
        http::HeaderValue::from_static("application/xml"),
    );
    declined_headers(&mut headers);
    err.set_headers(headers);
    err
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::HeaderValue;

    const SECRET: &str = "7f3a00001000:400000:1a2b3c";

    fn headers(auth: Option<&str>) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(TOKEN_HEADER, HeaderValue::from_static(SECRET));
        if let Some(a) = auth {
            h.insert(http::header::AUTHORIZATION, a.parse().unwrap());
        }
        h
    }

    #[test]
    fn a_token_must_be_among_the_signed_headers() {
        let plain: Uri = "/b/k".parse().unwrap();
        let signed = "AWS4-HMAC-SHA256 Credential=a/20261229/r/s3/aws4_request, \
                      SignedHeaders=host;x-amz-date;x-amz-rdma-token, Signature=00";
        let t = token(&headers(Some(signed)), &plain, true)
            .unwrap()
            .unwrap();
        assert_eq!(t.expose(), SECRET);
        assert_eq!(format!("{t:?}"), "RdmaToken(<redacted>)");
        let unsigned = signed.replace(";x-amz-rdma-token", "");
        let presigned: Uri = "/b/k?X-Amz-SignedHeaders=host%3Bx-amz-rdma-token&X-Amz-Signature=0"
            .parse()
            .unwrap();
        assert!(token(&headers(None), &presigned, true).unwrap().is_some());
        for (h, uri, authenticated) in [
            (headers(Some(&unsigned)), &plain, true),
            // An Authorization header is what is verified, whatever the query says.
            (headers(Some(&unsigned)), &presigned, true),
            (headers(None), &plain, true),
            (headers(Some(signed)), &plain, false),
        ] {
            let err = token(&h, uri, authenticated).unwrap_err();
            assert!(!format!("{err:?}").contains(SECRET), "{err:?}");
        }
        assert!(token(&HeaderMap::new(), &plain, false).unwrap().is_none());
    }

    #[test]
    fn malformed_tokens_are_refused_without_being_echoed() {
        let uri: Uri = "/b/k?X-Amz-SignedHeaders=x-amz-rdma-token".parse().unwrap();
        let long = "a".repeat(MAX_TOKEN_BYTES + 1);
        for bad in ["", long.as_str()] {
            let mut h = HeaderMap::new();
            h.insert(TOKEN_HEADER, bad.parse().unwrap());
            assert!(token(&h, &uri, true).is_err());
        }
        let mut twice = headers(None);
        twice.append(TOKEN_HEADER, HeaderValue::from_static("other"));
        let err = token(&twice, &uri, true).unwrap_err();
        assert!(!format!("{err:?}").contains(SECRET));
    }
}
