// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! The bytes of an encrypted object (`docs/NATIVE_S3_SSE.md`). No I/O here.
//!
//! An object file is a header followed by one stream per part (one for a single PUT). A stream is
//! its plaintext cut into [`SEGMENT`]-byte segments, each sealed with AES-256-GCM. A stream's key
//! is derived from the object's data key and a random salt of the stream's own, so a segment
//! counter is a unique nonce; the nonce also says whether the segment is the last, so a stream cut
//! short, or continued, does not open. The header records each stream's salt and length and is
//! authenticated with a MAC, so streams cannot be dropped, reordered or swapped.

use ring::{
    aead::{Aad, LessSafeKey, Nonce, NONCE_LEN},
    hkdf, hmac,
};
use s3s::crypto::{Checksum as _, Md5};
use zeroize::Zeroizing;

use super::{
    keys::{aead, Secret, KEY_LEN, MAX_KEY_ID},
    Mode, SseError,
};

/// Plaintext bytes per segment.
pub const SEGMENT: usize = 64 << 10;
/// Bytes of the authentication tag on each segment.
pub const TAG: usize = 16;
const SEALED_SEGMENT: u64 = (SEGMENT + TAG) as u64;
/// The first bytes of an encrypted object file.
pub const MAGIC: [u8; 16] = *b"\x89ATLAS-SSE\r\n\x1a\n\x00\x01";
/// The first bytes of an encrypted part, before its salt.
pub const PART_MAGIC: [u8; 8] = *b"\x89ASPART\x01";
pub const SALT_LEN: usize = 16;
pub const PART_PREFIX: usize = PART_MAGIC.len() + SALT_LEN;
const MAC_LEN: usize = 32;
/// [`MAGIC`] and the header's length.
pub const PREAMBLE: usize = MAGIC.len() + 4;
const MAX_WRAPPED: usize = 1024;
/// A header for 10 000 parts, and room to spare.
const MAX_HEADER: usize = 512 << 10;

fn corrupt<T>(why: &'static str) -> Result<T, SseError> {
    Err(SseError::Corrupt(why))
}

/// Bytes a stream of `plain` bytes takes. An empty stream still has one (empty) segment.
pub fn sealed_len(plain: u64) -> u64 {
    plain + plain.div_ceil(SEGMENT as u64).max(1) * TAG as u64
}

/// The reverse of [`sealed_len`]; `None` if no stream is `sealed` bytes long.
pub fn plain_len(sealed: u64) -> Option<u64> {
    let full = sealed / SEALED_SEGMENT;
    let plain = match sealed % SEALED_SEGMENT {
        0 => full * SEGMENT as u64,
        r => full * SEGMENT as u64 + r.checked_sub(TAG as u64)?,
    };
    (sealed_len(plain) == sealed).then_some(plain)
}

/// HKDF-SHA256 of `ikm` with `salt` for `purpose`.
pub(super) fn derive(ikm: &[u8; KEY_LEN], salt: &[u8], purpose: &[u8]) -> Zeroizing<[u8; KEY_LEN]> {
    let mut out = Zeroizing::new([0u8; KEY_LEN]);
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(ikm);
    // Cannot fail: SHA-256 output is well under HKDF's limit.
    let _ = prk
        .expand(&[purpose], hkdf::HKDF_SHA256)
        .and_then(|okm| okm.fill(out.as_mut()));
    out
}

pub fn stream_key(dek: &Secret, salt: &[u8; SALT_LEN]) -> Result<LessSafeKey, SseError> {
    aead(&derive(dek.bytes(), salt, b"atlas-sse segment v1"))
}

/// The key of an object's header MAC.
pub fn header_key(dek: &Secret) -> Secret {
    let key = hmac::Key::new(hmac::HMAC_SHA256, dek.bytes());
    let tag = hmac::sign(&key, b"atlas-sse header v1");
    // Cannot fail: an HMAC-SHA256 tag is a key's length.
    Secret::from_slice(tag.as_ref()).unwrap_or_else(|| dek.clone())
}

fn nonce(index: u64, last: bool) -> Nonce {
    let mut n = [0u8; NONCE_LEN];
    n[3..11].copy_from_slice(&index.to_be_bytes());
    n[11] = u8::from(last);
    Nonce::assume_unique_for_key(n)
}

/// Opens segment `index` in place and returns its plaintext.
pub fn open_segment<'a>(
    key: &LessSafeKey,
    index: u64,
    last: bool,
    sealed: &'a mut [u8],
) -> Result<&'a [u8], SseError> {
    match key.open_in_place(nonce(index, last), Aad::empty(), sealed) {
        Ok(p) => Ok(p),
        Err(_) => corrupt("the object's content does not authenticate"),
    }
}

/// Seals one stream as its plaintext arrives.
pub struct Encryptor {
    key: LessSafeKey,
    index: u64,
    /// Plaintext not yet sealed: kept until more follows it, as the last segment is marked.
    pending: Zeroizing<Vec<u8>>,
    len: u64,
    md5: Md5,
}

impl Encryptor {
    pub fn new(dek: &Secret, salt: &[u8; SALT_LEN]) -> Result<Self, SseError> {
        Ok(Self {
            key: stream_key(dek, salt)?,
            index: 0,
            pending: Zeroizing::new(Vec::with_capacity(SEGMENT)),
            len: 0,
            md5: Md5::new(),
        })
    }

    fn seal(&mut self, last: bool, out: &mut Vec<u8>) -> Result<(), SseError> {
        let start = out.len();
        out.extend_from_slice(&self.pending);
        self.pending.clear();
        let tag = self
            .key
            .seal_in_place_separate_tag(nonce(self.index, last), Aad::empty(), &mut out[start..])
            .map_err(|_| SseError::Unavailable("a segment could not be encrypted".into()))?;
        out.extend_from_slice(tag.as_ref());
        self.index += 1;
        Ok(())
    }

    /// The segments completed by `data`.
    pub fn update(&mut self, mut data: &[u8]) -> Result<Vec<u8>, SseError> {
        self.md5.update(data);
        self.len += data.len() as u64;
        let mut out = Vec::with_capacity(data.len() + (data.len() / SEGMENT + 2) * TAG + SEGMENT);
        while !data.is_empty() {
            if self.pending.len() == SEGMENT {
                self.seal(false, &mut out)?;
            }
            let n = (SEGMENT - self.pending.len()).min(data.len());
            self.pending.extend_from_slice(&data[..n]);
            data = &data[n..];
        }
        Ok(out)
    }

    /// The last segment, the plaintext's length and its MD5.
    pub fn finish(mut self) -> Result<(Vec<u8>, u64, [u8; 16]), SseError> {
        let mut out = Vec::with_capacity(self.pending.len() + TAG);
        self.seal(true, &mut out)?;
        Ok((out, self.len, self.md5.finalize()))
    }
}

/// One stream as the header records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stream {
    pub salt: [u8; SALT_LEN],
    /// Plaintext bytes.
    pub len: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub mode: Mode,
    /// SSE-S3: the provider's key. Empty for SSE-C.
    pub key_id: String,
    /// The data key, wrapped.
    pub wrapped: Vec<u8>,
    pub streams: Vec<Stream>,
}

impl Header {
    /// The header's length in bytes, which does not depend on the streams' lengths.
    pub fn encoded_len(key_id: &str, wrapped: &[u8], streams: usize) -> usize {
        PREAMBLE + 1 + 1 + key_id.len() + 2 + wrapped.len() + 4 + streams * (SALT_LEN + 8) + MAC_LEN
    }

    pub fn encode(&self, header_key: &Secret) -> Result<Vec<u8>, SseError> {
        let len = Self::encoded_len(&self.key_id, &self.wrapped, self.streams.len());
        if len > MAX_HEADER || self.key_id.len() > MAX_KEY_ID || self.wrapped.len() > MAX_WRAPPED {
            return Err(SseError::Unavailable(
                "the object's header is too large".into(),
            ));
        }
        let mut out = Vec::with_capacity(len);
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&(len as u32).to_be_bytes());
        out.push(self.mode.code());
        out.push(self.key_id.len() as u8);
        out.extend_from_slice(self.key_id.as_bytes());
        out.extend_from_slice(&(self.wrapped.len() as u16).to_be_bytes());
        out.extend_from_slice(&self.wrapped);
        out.extend_from_slice(&(self.streams.len() as u32).to_be_bytes());
        for s in &self.streams {
            out.extend_from_slice(&s.salt);
            out.extend_from_slice(&s.len.to_be_bytes());
        }
        let key = hmac::Key::new(hmac::HMAC_SHA256, header_key.bytes());
        let tag = hmac::sign(&key, &out);
        out.extend_from_slice(tag.as_ref());
        Ok(out)
    }

    /// The header's length, from the first [`PREAMBLE`] bytes of a file.
    pub fn len_from(preamble: &[u8]) -> Result<usize, SseError> {
        let Some(rest) = preamble.strip_prefix(&MAGIC) else {
            return corrupt("the object was recorded as encrypted but its content is not");
        };
        let Some(len) = rest.first_chunk::<4>() else {
            return corrupt("the header is cut short");
        };
        let len = u32::from_be_bytes(*len) as usize;
        if !(PREAMBLE + MAC_LEN..=MAX_HEADER).contains(&len) {
            return corrupt("the header's length is not valid");
        }
        Ok(len)
    }

    /// Parses a whole header. Nothing in it is trusted until [`Header::verify`] has passed.
    pub fn parse(bytes: &[u8]) -> Result<Header, SseError> {
        fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8], SseError> {
            let Some((head, tail)) = b.split_at_checked(n) else {
                return corrupt("the header is cut short");
            };
            *b = tail;
            Ok(head)
        }
        fn array<const N: usize>(b: &mut &[u8]) -> Result<[u8; N], SseError> {
            let mut out = [0u8; N];
            out.copy_from_slice(take(b, N)?);
            Ok(out)
        }
        if Self::len_from(bytes)? != bytes.len() {
            return corrupt("the header is cut short");
        }
        let mut b = &bytes[PREAMBLE..bytes.len() - MAC_LEN];
        let mode = Mode::from_code(take(&mut b, 1)?[0])?;
        let n = take(&mut b, 1)?[0] as usize;
        let Ok(key_id) = String::from_utf8(take(&mut b, n)?.to_vec()) else {
            return corrupt("the header's key id is not text");
        };
        let n = u16::from_be_bytes(array(&mut b)?) as usize;
        let wrapped = take(&mut b, n)?.to_vec();
        let n = u32::from_be_bytes(array(&mut b)?) as usize;
        if n == 0 || n.checked_mul(SALT_LEN + 8) != Some(b.len()) {
            return corrupt("the header's part table is not valid");
        }
        let mut streams = Vec::with_capacity(n);
        for _ in 0..n {
            let salt = array(&mut b)?;
            let len = u64::from_be_bytes(array(&mut b)?);
            if len > 1 << 50 {
                return corrupt("a part's length is not valid");
            }
            streams.push(Stream { salt, len });
        }
        Ok(Header {
            mode,
            key_id,
            wrapped,
            streams,
        })
    }

    /// Checks the MAC of the header's bytes.
    pub fn verify(bytes: &[u8], header_key: &Secret) -> Result<(), SseError> {
        let Some(at) = bytes.len().checked_sub(MAC_LEN) else {
            return corrupt("the header is cut short");
        };
        let key = hmac::Key::new(hmac::HMAC_SHA256, header_key.bytes());
        match hmac::verify(&key, &bytes[..at], &bytes[at..]) {
            Ok(()) => Ok(()),
            Err(_) => corrupt("the object's header does not authenticate"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn salt() -> [u8; SALT_LEN] {
        crate::sse::keys::random_array().unwrap()
    }

    fn seal(dek: &Secret, salt: &[u8; SALT_LEN], data: &[u8], step: usize) -> Vec<u8> {
        let mut e = Encryptor::new(dek, salt).unwrap();
        let mut out = Vec::new();
        for c in data.chunks(step.max(1)) {
            out.extend(e.update(c).unwrap());
        }
        let (last, len, md5) = e.finish().unwrap();
        out.extend(last);
        assert_eq!(len, data.len() as u64);
        assert_eq!(md5, Md5::checksum(data));
        out
    }

    fn open(dek: &Secret, salt: &[u8; SALT_LEN], sealed: &[u8]) -> Result<Vec<u8>, SseError> {
        let key = stream_key(dek, salt)?;
        let mut out = Vec::new();
        let chunks: Vec<_> = sealed.chunks(SEGMENT + TAG).collect();
        for (i, c) in chunks.iter().enumerate() {
            let mut c = c.to_vec();
            out.extend_from_slice(open_segment(&key, i as u64, i + 1 == chunks.len(), &mut c)?);
        }
        Ok(out)
    }

    #[test]
    fn streams_round_trip_at_the_segment_boundaries() {
        let dek = Secret::random().unwrap();
        let salt = salt();
        for n in [
            0,
            1,
            SEGMENT - 1,
            SEGMENT,
            SEGMENT + 1,
            3 * SEGMENT,
            3 * SEGMENT + 9,
        ] {
            let data: Vec<u8> = (0..n).map(|i| i as u8).collect();
            for step in [n, 1000, SEGMENT, SEGMENT + 3] {
                let sealed = seal(&dek, &salt, &data, step);
                assert_eq!(sealed.len() as u64, sealed_len(n as u64), "{n}");
                assert_eq!(plain_len(sealed.len() as u64), Some(n as u64), "{n}");
                assert_eq!(open(&dek, &salt, &sealed).unwrap(), data, "{n}/{step}");
            }
        }
        assert_eq!(plain_len(0), None);
        assert_eq!(plain_len(15), None);
        assert_eq!(plain_len(SEALED_SEGMENT + 16), None);
    }

    #[test]
    fn tampered_truncated_extended_or_reordered_streams_do_not_open() {
        let dek = Secret::random().unwrap();
        let (salt, other) = (self::salt(), self::salt());
        let data = vec![5u8; 2 * SEGMENT + 100];
        let sealed = seal(&dek, &salt, &data, data.len());
        let s = SEGMENT + TAG;
        for at in [0, s - 1, s, 2 * s + 100, sealed.len() - 1] {
            let mut bad = sealed.clone();
            bad[at] ^= 0x80;
            assert!(open(&dek, &salt, &bad).is_err(), "{at}");
        }
        // Cut at a segment boundary: the new end is not marked as the last.
        assert!(open(&dek, &salt, &sealed[..2 * s]).is_err());
        assert!(open(&dek, &salt, &sealed[..s]).is_err());
        assert!(open(&dek, &salt, &sealed[..sealed.len() - 1]).is_err());
        let mut longer = sealed.clone();
        longer.extend_from_slice(&sealed[..s]);
        assert!(open(&dek, &salt, &longer).is_err());
        let mut swapped = sealed.clone();
        swapped[..s].copy_from_slice(&sealed[s..2 * s]);
        swapped[s..2 * s].copy_from_slice(&sealed[..s]);
        assert!(open(&dek, &salt, &swapped).is_err());
        assert!(open(&Secret::random().unwrap(), &salt, &sealed).is_err());
        assert!(open(&dek, &other, &sealed).is_err());
    }

    #[test]
    fn the_same_plaintext_never_seals_the_same_under_another_salt() {
        let dek = Secret::random().unwrap();
        assert_ne!(
            seal(&dek, &salt(), b"same", 4),
            seal(&dek, &salt(), b"same", 4)
        );
    }

    #[test]
    fn headers_round_trip_and_refuse_every_change() {
        let dek = Secret::random().unwrap();
        let key = header_key(&dek);
        let h = Header {
            mode: Mode::S3,
            key_id: "k1".into(),
            wrapped: vec![9; 60],
            streams: vec![
                Stream {
                    salt: salt(),
                    len: 5 << 20,
                },
                Stream {
                    salt: salt(),
                    len: 3,
                },
            ],
        };
        let bytes = h.encode(&key).unwrap();
        assert_eq!(bytes.len(), Header::encoded_len("k1", &h.wrapped, 2));
        assert_eq!(Header::len_from(&bytes).unwrap(), bytes.len());
        assert_eq!(Header::parse(&bytes).unwrap(), h);
        Header::verify(&bytes, &key).unwrap();
        for i in 0..bytes.len() {
            let mut bad = bytes.clone();
            bad[i] ^= 1;
            assert!(
                Header::parse(&bad)
                    .and_then(|_| Header::verify(&bad, &key))
                    .is_err(),
                "byte {i}"
            );
        }
        for n in 0..bytes.len() {
            assert!(Header::parse(&bytes[..n]).is_err(), "{n} bytes");
        }
        assert!(Header::verify(&bytes, &header_key(&Secret::random().unwrap())).is_err());
    }
}
