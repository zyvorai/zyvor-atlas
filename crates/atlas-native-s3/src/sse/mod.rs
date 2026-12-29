// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Server-side encryption (`docs/NATIVE_S3_SSE.md`): SSE-S3, under keys from a [`KeyProvider`],
//! and SSE-C, under a key the client sends with each request. Off unless configured.
//!
//! Every object has a data key of its own, stored wrapped in the object's header; [`format`] is
//! the file layout and `object` reads and writes it. Nothing here ever logs a key, and every
//! failure refuses the request: no ciphertext or unauthenticated byte is served as content.

pub mod format;
pub mod keys;
mod object;
mod transport;
mod vault;

use std::{fmt, sync::Arc};

use s3s::{
    crypto::{Checksum as _, Md5},
    s3_error, S3Result,
};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

pub use keys::{KeyProvider, LocalKeys, Secret};
pub use object::{Sealed, Sink};
pub use transport::{SecureTransport, Secured};
pub use vault::{VaultArgs, VaultConfig, VaultKeys};

/// The only algorithm S3 names for SSE-S3 and SSE-C.
pub const AES256: &str = "AES256";
const CUSTOMER_SALT: usize = 32;
const NONCE: usize = ring::aead::NONCE_LEN;
const CUSTOMER_AAD: &[u8] = b"atlas-sse-c v1";

#[derive(Debug, thiserror::Error)]
pub enum SseError {
    #[error("the object is encrypted with a customer key, which the request must send")]
    KeyRequired,
    #[error("the customer key is not the one the object was encrypted with")]
    KeyMismatch,
    #[error("the object is not encrypted with a customer key")]
    NotEncrypted,
    /// An external key service failed or answered wrongly; the request may be tried again.
    #[error("the key service could not be used: {0}")]
    KeyService(String),
    #[error("the encrypted object cannot be served: {0}")]
    Unavailable(String),
    #[error("the encrypted object failed verification: {0}")]
    Corrupt(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mode {
    #[serde(rename = "SSE-S3")]
    S3,
    #[serde(rename = "SSE-C")]
    Customer,
}

impl Mode {
    fn code(self) -> u8 {
        match self {
            Mode::S3 => 1,
            Mode::Customer => 2,
        }
    }

    fn from_code(c: u8) -> Result<Mode, SseError> {
        match c {
            1 => Ok(Mode::S3),
            2 => Ok(Mode::Customer),
            _ => Err(SseError::Corrupt("the header names an unknown mode")),
        }
    }
}

/// What an encrypted object's metadata records. The object's own header is what decrypts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    pub mode: Mode,
    /// Plaintext bytes.
    pub size: u64,
}

/// What an encrypted multipart upload's metadata records.
#[derive(Clone, Serialize, Deserialize)]
pub struct UploadRecord {
    pub mode: Mode,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    key_id: String,
    wrapped: Vec<u8>,
    /// SSE-C only: the key of the finished object's header MAC, since a completion need not send
    /// the customer key. It opens no content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    header_key: Option<Vec<u8>>,
}

impl fmt::Debug for UploadRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UploadRecord")
            .field("mode", &self.mode)
            .field("key_id", &self.key_id)
            .finish_non_exhaustive()
    }
}

/// A new object's (or upload's) data key.
#[derive(Debug, Clone)]
pub struct ObjectKey {
    pub mode: Mode,
    dek: Secret,
    key_id: String,
    wrapped: Vec<u8>,
}

impl ObjectKey {
    pub fn upload_record(&self) -> UploadRecord {
        UploadRecord {
            mode: self.mode,
            key_id: self.key_id.clone(),
            wrapped: self.wrapped.clone(),
            header_key: (self.mode == Mode::Customer)
                .then(|| format::header_key(&self.dek).bytes().to_vec()),
        }
    }
}

/// An SSE-C key, as one request sent it.
#[derive(Debug, Clone)]
pub struct CustomerKey {
    key: Secret,
    /// The request's `...-customer-key-MD5`, echoed in the response.
    pub md5: String,
}

/// The `x-amz-[copy-source-]server-side-encryption-customer-*` headers of a request.
pub struct CustomerHeaders<'a> {
    pub algorithm: Option<&'a str>,
    pub key: Option<&'a str>,
    pub md5: Option<&'a str>,
}

/// The encryption a write asks for.
#[derive(Debug, Clone)]
pub enum Choice {
    Plain,
    S3,
    Customer(CustomerKey),
}

/// What the gateway was configured with. The default is everything off.
#[derive(Clone, Default)]
pub struct Sse {
    provider: Option<Arc<dyn KeyProvider>>,
    customer: bool,
}

impl Sse {
    /// SSE-S3 is offered with a `provider`, SSE-C with `customer`.
    pub fn new(provider: Option<Arc<dyn KeyProvider>>, customer: bool) -> Sse {
        Sse { provider, customer }
    }

    pub fn offers_s3(&self) -> bool {
        self.provider.is_some()
    }

    /// The request's customer key, if it sent one. `secure` says it arrived over TLS.
    pub fn customer_key(
        &self,
        h: CustomerHeaders<'_>,
        secure: bool,
    ) -> S3Result<Option<CustomerKey>> {
        if h.algorithm.is_none() && h.key.is_none() && h.md5.is_none() {
            return Ok(None);
        }
        if !secure {
            return Err(s3_error!(
                InvalidRequest,
                "requests with a customer encryption key must use HTTPS"
            ));
        }
        if !self.customer {
            return Err(s3_error!(NotImplemented, "SSE-C is not enabled"));
        }
        let (Some(algorithm), Some(key), Some(md5)) = (h.algorithm, h.key, h.md5) else {
            return Err(s3_error!(
                InvalidArgument,
                "SSE-C needs the algorithm, key and key MD5 headers together"
            ));
        };
        if algorithm != AES256 {
            return Err(s3_error!(
                InvalidEncryptionAlgorithmError,
                "the only algorithm is AES256"
            ));
        }
        let raw = Zeroizing::new(crate::service::base64_decode(key).unwrap_or_default());
        let key = Secret::from_slice(&raw).ok_or_else(|| {
            s3_error!(InvalidArgument, "the customer key must be 256 bits, base64")
        })?;
        if crate::service::base64_decode(md5).as_deref() != Some(&Md5::checksum(&raw)[..]) {
            return Err(s3_error!(
                InvalidArgument,
                "the customer key does not match its MD5"
            ));
        }
        Ok(Some(CustomerKey {
            key,
            md5: md5.to_string(),
        }))
    }

    /// What a write asks for, from `x-amz-server-side-encryption`, the KMS headers (`kms`: any
    /// was sent) and the customer key. A request for encryption that is not offered is refused,
    /// never stored in the clear.
    pub fn choose(
        &self,
        server_side: Option<&str>,
        kms: bool,
        customer: Option<CustomerKey>,
    ) -> S3Result<Choice> {
        if kms || server_side.is_some_and(|a| a != AES256) {
            return Err(s3_error!(NotImplemented, "SSE-KMS is not supported"));
        }
        match (server_side, customer) {
            (Some(_), Some(_)) => Err(s3_error!(
                InvalidArgument,
                "a request takes SSE-S3 or SSE-C, not both"
            )),
            (Some(_), None) if !self.offers_s3() => {
                Err(s3_error!(NotImplemented, "SSE-S3 is not enabled"))
            }
            (Some(_), None) => Ok(Choice::S3),
            (None, Some(k)) => Ok(Choice::Customer(k)),
            (None, None) => Ok(Choice::Plain),
        }
    }

    /// A fresh data key for `choice`; `None` for plaintext. Blocks.
    pub fn new_key(&self, choice: &Choice) -> Result<Option<ObjectKey>, SseError> {
        let (mode, dek, key_id, wrapped) = match choice {
            Choice::Plain => return Ok(None),
            Choice::S3 => {
                let dek = Secret::random()?;
                let (id, wrapped) = self.provider()?.wrap(&dek)?;
                (Mode::S3, dek, id, wrapped)
            }
            Choice::Customer(c) => {
                let dek = Secret::random()?;
                let salt: [u8; CUSTOMER_SALT] = keys::random_array()?;
                let nonce: [u8; NONCE] = keys::random_array()?;
                let kek = format::derive(c.key.bytes(), &salt, b"atlas-sse-c kek v1");
                let sealed = keys::seal_key(&kek, nonce, CUSTOMER_AAD, &dek)?;
                (
                    Mode::Customer,
                    dek,
                    String::new(),
                    [&salt[..], &nonce, &sealed].concat(),
                )
            }
        };
        Ok(Some(ObjectKey {
            mode,
            dek,
            key_id,
            wrapped,
        }))
    }

    fn provider(&self) -> Result<&dyn KeyProvider, SseError> {
        self.provider
            .as_deref()
            .ok_or_else(|| SseError::Unavailable("SSE-S3 is not enabled on this gateway".into()))
    }

    /// Recovers a data key, with the customer key for SSE-C and without one for SSE-S3. Blocks.
    pub fn unwrap(
        &self,
        mode: Mode,
        key_id: &str,
        wrapped: &[u8],
        customer: Option<&CustomerKey>,
    ) -> Result<Secret, SseError> {
        match (mode, customer) {
            (Mode::S3, None) => self.provider()?.unwrap(key_id, wrapped),
            (Mode::S3, Some(_)) => Err(SseError::NotEncrypted),
            (Mode::Customer, None) => Err(SseError::KeyRequired),
            (Mode::Customer, Some(c)) => {
                let short = SseError::Corrupt("the wrapped key is too short");
                let Some((salt, rest)) = wrapped.split_first_chunk::<CUSTOMER_SALT>() else {
                    return Err(short);
                };
                let Some((nonce, sealed)) = rest.split_first_chunk::<NONCE>() else {
                    return Err(short);
                };
                let kek = format::derive(c.key.bytes(), salt, b"atlas-sse-c kek v1");
                // A wrong key and an altered header look the same here.
                keys::open_key(&kek, *nonce, CUSTOMER_AAD, sealed).ok_or(SseError::KeyMismatch)
            }
        }
    }

    /// The data key of an encrypted upload. Blocks.
    pub fn upload_key(
        &self,
        r: &UploadRecord,
        customer: Option<&CustomerKey>,
    ) -> Result<ObjectKey, SseError> {
        Ok(ObjectKey {
            mode: r.mode,
            dek: self.unwrap(r.mode, &r.key_id, &r.wrapped, customer)?,
            key_id: r.key_id.clone(),
            wrapped: r.wrapped.clone(),
        })
    }
}
