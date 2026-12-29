// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Encrypted objects in a [`Bucket`]: writing them through a [`Sink`], reading them through a
//! [`Sealed`], and assembling one from parts. Every call blocks.

use super::{
    format::{
        self, plain_len, sealed_len, Encryptor, Header, Stream, MAGIC, PART_MAGIC, PART_PREFIX,
        PREAMBLE, SALT_LEN, SEGMENT, TAG,
    },
    keys, CustomerKey, Mode, ObjectKey, Record, Secret, Sse, SseError, UploadRecord,
};
use crate::store::{Bucket, Object, StoreError, Writer, CHUNK};

/// Where a write's plaintext goes to be encrypted.
pub struct Sink {
    enc: Encryptor,
    salt: [u8; SALT_LEN],
    /// `None` for a part, whose header is written when the upload completes.
    object: Option<ObjectKey>,
    mode: Mode,
}

/// What [`Bucket::finish_sink`] has written.
pub struct Sealing {
    pub record: Record,
    /// Of the plaintext.
    pub md5: [u8; 16],
}

/// An encrypted object opened for reading: its key is recovered and its header verified.
pub struct Sealed {
    ino: u64,
    dek: Secret,
    pub mode: Mode,
    /// Plaintext bytes.
    pub size: u64,
    /// Each stream with where it starts in the file and in the plaintext.
    streams: Vec<(Stream, u64, u64)>,
}

fn salt() -> Result<[u8; SALT_LEN], SseError> {
    let mut s = [0u8; SALT_LEN];
    keys::random(&mut s)?;
    Ok(s)
}

impl Bucket {
    /// Exactly `len` bytes of file `ino` at `offset`; a shorter file has been cut.
    fn read_exact(&self, ino: u64, offset: u64, len: usize) -> Result<Vec<u8>, StoreError> {
        let mut out = self.read(ino, offset, len)?;
        while out.len() < len {
            let more = self.read(ino, offset + out.len() as u64, len - out.len())?;
            if more.is_empty() {
                return Err(SseError::Corrupt("the object's content is cut short").into());
            }
            out.extend(more);
        }
        out.truncate(len);
        Ok(out)
    }

    /// Whether `o`'s content is encrypted. An object the gateway recorded says so itself; a file
    /// written or copied through a mount is told by its first bytes, so that a copy of an
    /// encrypted object is never served as if it were the content.
    pub fn is_sealed(&self, o: &Object) -> Result<bool, StoreError> {
        if o.sse.is_some() {
            return Ok(true);
        }
        if o.recorded || o.size < MAGIC.len() as u64 {
            return Ok(false);
        }
        Ok(self.read_exact(o.ino, 0, MAGIC.len())? == MAGIC)
    }

    /// Opens `o` if it is encrypted; `None` if it is plaintext.
    pub fn open_sealed(
        &self,
        o: &Object,
        sse: &Sse,
        customer: Option<&CustomerKey>,
    ) -> Result<Option<Sealed>, StoreError> {
        if !self.is_sealed(o)? {
            return match customer {
                Some(_) => Err(SseError::NotEncrypted.into()),
                None => Ok(None),
            };
        }
        if o.size < PREAMBLE as u64 {
            return Err(SseError::Corrupt("the object's content is cut short").into());
        }
        let len = Header::len_from(&self.read_exact(o.ino, 0, PREAMBLE)?)?;
        if o.size < len as u64 {
            return Err(SseError::Corrupt("the header is cut short").into());
        }
        let bytes = self.read_exact(o.ino, 0, len)?;
        let header = Header::parse(&bytes)?;
        // The mode the gateway recorded: a file replaced by one of the other mode is refused.
        if o.sse.is_some_and(|r| r.mode != header.mode) {
            return Err(SseError::Corrupt("the encryption mode was changed").into());
        }
        let dek = sse.unwrap(header.mode, &header.key_id, &header.wrapped, customer)?;
        Header::verify(&bytes, &format::header_key(&dek))?;
        let (mut at, mut size) = (len as u64, 0u64);
        let mut streams = Vec::with_capacity(header.streams.len());
        for s in header.streams {
            streams.push((s, at, size));
            at += sealed_len(s.len);
            size += s.len;
        }
        if at != o.size || (o.recorded && o.sse.is_some_and(|r| r.size != size)) {
            return Err(SseError::Corrupt("the file's length is not what was written").into());
        }
        Ok(Some(Sealed {
            ino: o.ino,
            dek,
            mode: header.mode,
            size,
            streams,
        }))
    }

    /// Starts an encrypted object in `w`, which must be empty.
    pub fn seal_object(&self, w: &mut Writer, key: ObjectKey) -> Result<Sink, StoreError> {
        let salt = salt()?;
        // Room for the header, which is written once the length is known.
        let room = Header::encoded_len(&key.key_id, &key.wrapped, 1);
        self.write(w, &vec![0; room])?;
        Ok(Sink {
            enc: Encryptor::new(&key.dek, &salt)?,
            salt,
            mode: key.mode,
            object: Some(key),
        })
    }

    /// Starts an encrypted part in `w`, which must be empty.
    pub fn seal_part(&self, w: &mut Writer, key: &ObjectKey) -> Result<Sink, StoreError> {
        let salt = salt()?;
        self.write(w, &[&PART_MAGIC[..], &salt].concat())?;
        Ok(Sink {
            enc: Encryptor::new(&key.dek, &salt)?,
            salt,
            mode: key.mode,
            object: None,
        })
    }

    pub fn write_sealed(
        &self,
        w: &mut Writer,
        sink: &mut Sink,
        data: &[u8],
    ) -> Result<(), StoreError> {
        let out = sink.enc.update(data)?;
        self.write(w, &out)
    }

    /// Writes the last segment and, for an object, its header.
    pub fn finish_sink(&self, w: &mut Writer, sink: Sink) -> Result<Sealing, StoreError> {
        let (last, size, md5) = sink.enc.finish()?;
        self.write(w, &last)?;
        if let Some(key) = sink.object {
            let header = Header {
                mode: key.mode,
                key_id: key.key_id,
                wrapped: key.wrapped,
                streams: vec![Stream {
                    salt: sink.salt,
                    len: size,
                }],
            };
            self.rewrite_start(w, &header.encode(&format::header_key(&key.dek))?)?;
        }
        Ok(Sealing {
            record: Record {
                mode: sink.mode,
                size,
            },
            md5,
        })
    }

    /// Appends `len` bytes of the content of `src`'s object `o` from `offset` to `w`, decrypting
    /// with `from` and encrypting into `to`.
    #[allow(clippy::too_many_arguments)]
    pub fn copy_content(
        &self,
        src: &Bucket,
        o: &Object,
        from: Option<&Sealed>,
        offset: u64,
        len: u64,
        w: &mut Writer,
        mut to: Option<&mut Sink>,
    ) -> Result<(), StoreError> {
        let mut done = 0u64;
        while done < len {
            let n = (len - done).min(CHUNK as u64) as usize;
            let data = match from {
                Some(s) => s.read(src, offset + done, n)?,
                None => src.read(o.ino, offset + done, n)?,
            };
            if data.is_empty() {
                return Err(StoreError::Invalid(
                    "the source object changed while it was copied".into(),
                ));
            }
            match to.as_deref_mut() {
                Some(sink) => self.write_sealed(w, sink, &data)?,
                None => self.write(w, &data)?,
            }
            done += data.len() as u64;
        }
        Ok(())
    }

    /// The salt and plaintext length of the encrypted part in file `ino` of `size` bytes.
    fn sealed_part(&self, ino: u64, size: u64) -> Result<Stream, StoreError> {
        let bad = || StoreError::InvalidPart("a part is not encrypted as the upload is".into());
        let len = size
            .checked_sub(PART_PREFIX as u64)
            .and_then(plain_len)
            .ok_or_else(bad)?;
        let prefix = self.read_exact(ino, 0, PART_PREFIX)?;
        let salt = prefix
            .strip_prefix(&PART_MAGIC)
            .and_then(|s| s.first_chunk::<SALT_LEN>())
            .ok_or_else(bad)?;
        Ok(Stream { salt: *salt, len })
    }

    /// Writes to `w` the object made of the encrypted parts `(inode, file size)`: a header, then
    /// each part's segments as they are. Nothing is decrypted.
    pub(crate) fn assemble_sealed(
        &self,
        upload: &UploadRecord,
        sse: &Sse,
        parts: &[(u64, u64)],
        w: &mut Writer,
    ) -> Result<Record, StoreError> {
        let header_key = match &upload.header_key {
            Some(k) => {
                Secret::from_slice(k).ok_or(SseError::Corrupt("the upload's key is not valid"))?
            }
            None => format::header_key(&sse.unwrap(
                upload.mode,
                &upload.key_id,
                &upload.wrapped,
                None,
            )?),
        };
        let streams = parts
            .iter()
            .map(|&(ino, size)| self.sealed_part(ino, size))
            .collect::<Result<Vec<_>, _>>()?;
        let size = streams.iter().map(|s| s.len).sum();
        let header = Header {
            mode: upload.mode,
            key_id: upload.key_id.clone(),
            wrapped: upload.wrapped.clone(),
            streams,
        };
        self.write(w, &header.encode(&header_key)?)?;
        for &(ino, size) in parts {
            let mut at = PART_PREFIX as u64;
            while at < size {
                let n = (size - at).min(CHUNK as u64) as usize;
                let data = self.read_exact(ino, at, n)?;
                self.write(w, &data)?;
                at += n as u64;
            }
        }
        Ok(Record {
            mode: upload.mode,
            size,
        })
    }
}

impl Sealed {
    /// `len` bytes of the plaintext from `offset` (fewer at its end). Each segment is verified
    /// before any of its bytes is returned.
    pub fn read(&self, b: &Bucket, offset: u64, len: usize) -> Result<Vec<u8>, StoreError> {
        let end = offset.saturating_add(len as u64).min(self.size);
        let mut out = Vec::with_capacity(end.saturating_sub(offset) as usize);
        let mut pos = offset;
        while pos < end {
            let i = self
                .streams
                .partition_point(|(s, _, start)| start + s.len <= pos);
            let Some(&(stream, at, start)) = self.streams.get(i) else {
                break;
            };
            let (from, to) = (pos - start, (end - start).min(stream.len));
            let (first, last) = (from / SEGMENT as u64, (to - 1) / SEGMENT as u64);
            let sealed_at = first * (SEGMENT + TAG) as u64;
            let sealed_end = ((last + 1) * (SEGMENT + TAG) as u64).min(sealed_len(stream.len));
            let mut data =
                b.read_exact(self.ino, at + sealed_at, (sealed_end - sealed_at) as usize)?;
            let key = format::stream_key(&self.dek, &stream.salt)?;
            let final_segment = stream.len.div_ceil(SEGMENT as u64).max(1) - 1;
            for (index, chunk) in (first..).zip(data.chunks_mut(SEGMENT + TAG)) {
                let plain = format::open_segment(&key, index, index == final_segment, chunk)?;
                let segment_at = index * SEGMENT as u64;
                let a = from.saturating_sub(segment_at) as usize;
                let z = (to - segment_at).min(plain.len() as u64) as usize;
                let Some(wanted) = plain.get(a..z) else {
                    return Err(SseError::Corrupt("a segment is shorter than recorded").into());
                };
                out.extend_from_slice(wanted);
            }
            pos = start + to;
        }
        Ok(out)
    }

    /// Verifies the segment a read from `offset` starts with, so that a damaged object is refused
    /// with a status rather than a broken body.
    pub fn probe(&self, b: &Bucket, offset: u64) -> Result<(), StoreError> {
        if self.size > 0 {
            self.read(b, offset.min(self.size - 1), 1)?;
            return Ok(());
        }
        for &(stream, at, _) in &self.streams {
            let mut data = b.read_exact(self.ino, at, sealed_len(stream.len) as usize)?;
            let key = format::stream_key(&self.dek, &stream.salt)?;
            format::open_segment(&key, 0, true, &mut data)?;
        }
        Ok(())
    }
}
