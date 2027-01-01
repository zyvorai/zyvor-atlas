// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Where the server's key-encryption keys live. A provider only ever wraps and unwraps data keys,
//! so one backed by an external service (Vault Transit, a KMS) never has to release its key.

use std::{collections::BTreeMap, fmt, path::Path};

use ring::{
    aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_256_GCM, NONCE_LEN},
    rand::{SecureRandom, SystemRandom},
};
use serde::Deserialize;
use zeroize::Zeroizing;

use super::SseError;

pub const KEY_LEN: usize = 32;
/// Longest key id a provider may use: it is stored in every object's header.
pub const MAX_KEY_ID: usize = 128;

/// A 256-bit key, wiped when dropped. Its `Debug` output never shows it.
#[derive(Clone)]
pub struct Secret(Zeroizing<[u8; KEY_LEN]>);

impl Secret {
    pub fn from_slice(b: &[u8]) -> Option<Secret> {
        let mut k = Zeroizing::new([0u8; KEY_LEN]);
        if b.len() != KEY_LEN {
            return None;
        }
        k.copy_from_slice(b);
        Some(Secret(k))
    }

    pub fn random() -> Result<Secret, SseError> {
        let mut k = Zeroizing::new([0u8; KEY_LEN]);
        random(k.as_mut())?;
        Ok(Secret(k))
    }

    pub(super) fn bytes(&self) -> &[u8; KEY_LEN] {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

pub(super) fn random(out: &mut [u8]) -> Result<(), SseError> {
    SystemRandom::new()
        .fill(out)
        .map_err(|_| SseError::Unavailable("the system random generator failed".into()))
}

/// `N` bytes from the system's generator: salts and nonces.
pub(super) fn random_array<const N: usize>() -> Result<[u8; N], SseError> {
    ring::rand::generate(&SystemRandom::new())
        .map(ring::rand::Random::expose)
        .map_err(|_| SseError::Unavailable("the system random generator failed".into()))
}

pub(super) fn aead(key: &[u8; KEY_LEN]) -> Result<LessSafeKey, SseError> {
    UnboundKey::new(&AES_256_GCM, key)
        .map(LessSafeKey::new)
        .map_err(|_| SseError::Unavailable("the cipher rejected a key".into()))
}

/// Encrypts a data key under `kek` with `nonce`, bound to `aad`: ciphertext and tag.
pub(super) fn seal_key(
    kek: &[u8; KEY_LEN],
    nonce: [u8; NONCE_LEN],
    aad: &[u8],
    dek: &Secret,
) -> Result<Vec<u8>, SseError> {
    let mut out = dek.bytes().to_vec();
    aead(kek)?
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(aad),
            &mut out,
        )
        .map_err(|_| SseError::Unavailable("a data key could not be wrapped".into()))?;
    Ok(out)
}

/// The reverse of [`seal_key`]; `None` when the key, nonce, `aad` or bytes are not what sealed it.
pub(super) fn open_key(
    kek: &[u8; KEY_LEN],
    nonce: [u8; NONCE_LEN],
    aad: &[u8],
    sealed: &[u8],
) -> Option<Secret> {
    let mut buf = Zeroizing::new(sealed.to_vec());
    let plain = aead(kek)
        .ok()?
        .open_in_place(
            Nonce::assume_unique_for_key(nonce),
            Aad::from(aad),
            buf.as_mut_slice(),
        )
        .ok()?;
    Secret::from_slice(plain)
}

/// The server-side keys of SSE-S3. Calls block; the gateway makes them on its blocking pool.
pub trait KeyProvider: Send + Sync {
    /// Wraps a new object's data key: the id of the key used, and the wrapped bytes.
    fn wrap(&self, dek: &Secret) -> Result<(String, Vec<u8>), SseError>;

    /// Recovers a data key wrapped under `key_id`. Fails rather than guess.
    fn unwrap(&self, key_id: &str, wrapped: &[u8]) -> Result<Secret, SseError>;
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyFile {
    active: String,
    keys: BTreeMap<String, String>,
}

/// Keys from a local file, `{"active": "k2", "keys": {"k1": "<64 hex>", "k2": "<64 hex>"}}`:
/// new objects are wrapped under `active`, older keys stay to read what they wrapped. For
/// development and single-operator installs; the keys are as safe as the file.
pub struct LocalKeys {
    active: String,
    keys: BTreeMap<String, Secret>,
}

impl fmt::Debug for LocalKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LocalKeys")
            .field("active", &self.active)
            .field("ids", &self.keys.keys().collect::<Vec<_>>())
            .finish()
    }
}

fn from_hex(s: &str) -> Option<Secret> {
    if s.len() != 2 * KEY_LEN || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let mut out = Zeroizing::new([0u8; KEY_LEN]);
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Secret::from_slice(out.as_ref())
}

impl LocalKeys {
    /// Errors never quote the file.
    pub fn parse(json: &[u8]) -> Result<LocalKeys, String> {
        let file: KeyFile = serde_json::from_slice(json)
            .map_err(|e| format!("not a valid key file (line {})", e.line()))?;
        let mut keys = BTreeMap::new();
        for (i, (id, hex)) in file.keys.into_iter().enumerate() {
            let hex = Zeroizing::new(hex);
            if id.is_empty()
                || id.len() > MAX_KEY_ID
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return Err(format!(
                    "key {i}: ids are 1-128 letters, digits, `.`, `_` or `-`"
                ));
            }
            let key =
                from_hex(&hex).ok_or_else(|| format!("key {i}: a key is 64 hex characters"))?;
            keys.insert(id, key);
        }
        if !keys.contains_key(&file.active) {
            return Err("`active` names no key in `keys`".into());
        }
        Ok(LocalKeys {
            active: file.active,
            keys,
        })
    }

    pub fn load(path: &Path) -> Result<LocalKeys, String> {
        let bytes = Zeroizing::new(std::fs::read(path).map_err(|e| e.to_string())?);
        Self::parse(&bytes)
    }
}

pub(super) fn wrap_aad(key_id: &str) -> Vec<u8> {
    [b"atlas-sse-s3 v1\0", key_id.as_bytes()].concat()
}

impl KeyProvider for LocalKeys {
    fn wrap(&self, dek: &Secret) -> Result<(String, Vec<u8>), SseError> {
        let kek = self
            .keys
            .get(&self.active)
            .ok_or_else(|| SseError::Unavailable("there is no active key".into()))?;
        // Random 96-bit nonces: far from a collision below 2^32 objects per key (NIST SP
        // 800-38D); rotate `active` well before that.
        let nonce: [u8; NONCE_LEN] = random_array()?;
        let sealed = seal_key(kek.bytes(), nonce, &wrap_aad(&self.active), dek)?;
        Ok((self.active.clone(), [&nonce[..], &sealed].concat()))
    }

    fn unwrap(&self, key_id: &str, wrapped: &[u8]) -> Result<Secret, SseError> {
        let kek = self.keys.get(key_id).ok_or_else(|| {
            SseError::Unavailable("the key that wrapped this object is not configured".into())
        })?;
        let (nonce, sealed) = wrapped
            .split_first_chunk::<NONCE_LEN>()
            .ok_or(SseError::Corrupt("the wrapped key is too short"))?;
        open_key(kek.bytes(), *nonce, &wrap_aad(key_id), sealed)
            .ok_or(SseError::Corrupt("the wrapped key does not authenticate"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(active: &str) -> Vec<u8> {
        format!(
            r#"{{"active":"{active}","keys":{{"k1":"{}","k2":"{}"}}}}"#,
            "11".repeat(32),
            "22".repeat(32)
        )
        .into_bytes()
    }

    #[test]
    fn wraps_under_the_active_key_and_reads_older_ones() {
        let old = LocalKeys::parse(&file("k1")).unwrap();
        let new = LocalKeys::parse(&file("k2")).unwrap();
        let dek = Secret::random().unwrap();
        let (id, wrapped) = old.wrap(&dek).unwrap();
        assert_eq!(id, "k1");
        assert_eq!(new.unwrap(&id, &wrapped).unwrap().bytes(), dek.bytes());
        assert_eq!(new.wrap(&dek).unwrap().0, "k2");
        assert_ne!(old.wrap(&dek).unwrap().1, wrapped, "nonces repeat");
    }

    #[test]
    fn refuses_tampered_or_unknown_wrapped_keys() {
        let keys = LocalKeys::parse(&file("k1")).unwrap();
        let (id, wrapped) = keys.wrap(&Secret::random().unwrap()).unwrap();
        for i in 0..wrapped.len() {
            let mut bad = wrapped.clone();
            bad[i] ^= 1;
            assert!(keys.unwrap(&id, &bad).is_err(), "byte {i}");
        }
        // Bound to its key id.
        assert!(keys.unwrap("k2", &wrapped).is_err());
        assert!(keys.unwrap("gone", &wrapped).is_err());
        assert!(keys.unwrap(&id, &wrapped[..5]).is_err());
    }

    #[test]
    fn refuses_bad_files_without_quoting_them() {
        let secret = "ab".repeat(31);
        for bad in [
            format!(r#"{{"active":"k","keys":{{"k":"{secret}"}}}}"#),
            format!(r#"{{"active":"x","keys":{{"k":"{secret}cd"}}}}"#),
            format!(r#"{{"active":"k","keys":{{"k":"{secret}"#),
            r#"{"active":"k","keys":{}}"#.to_string(),
        ] {
            let e = LocalKeys::parse(bad.as_bytes()).unwrap_err();
            assert!(!e.contains(&secret), "{e}");
        }
        let keys = LocalKeys::parse(&file("k1")).unwrap();
        assert!(!format!("{keys:?}").contains("17, 17"));
    }
}
