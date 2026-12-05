// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Appends. Only the leader knows where a file ends, so it chooses the offset: under the write
//! lock, with every earlier command applied, and nothing that changes a size can be proposed
//! until this one has applied ([`crate::namespace::AppendExtents`] checks that again).

use super::{delta::is_rejected, files::writable, is_stale_share, now_ns, Meta, NativeEngine};
use super::{files::Attr, NativeError, Target};
use crate::{
    metadata::{MetaCommand, MetaError},
    namespace::{AppendExtents, FsOp, InodeKind},
    raft::CAP_APPEND,
};

/// Where an append went, and the file after it (or, for a repeated request, now).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct Appended {
    pub offset: u64,
    pub attr: Attr,
}

impl NativeEngine {
    /// Writes `data` at the end of a file. `writer` and `seq` name the request: repeated, it is
    /// answered without being applied again, so a client that lost the reply may ask again. A
    /// writer sends one append of a file at a time, each with a larger `seq`.
    ///
    /// Refused as unsupported until every metadata replica is known to decode the command.
    pub fn append_file(
        &self,
        fs: &str,
        ino: u64,
        data: &[u8],
        writer: &str,
        seq: u64,
    ) -> Result<Appended, NativeError> {
        writable(fs)?;
        if data.is_empty() || writer.is_empty() || writer.len() > 64 {
            return Err(NativeError::Invalid(
                "an append needs bytes and a writer id of 1 to 64 bytes".into(),
            ));
        }
        let _write = self
            .write_lock
            .lock()
            .map_err(|_| NativeError::Poisoned("write"))?;
        // As in `fs_rename_if`: on a follower this fails as "not the leader", and on the leader
        // the catalog below includes every command proposed so far, so also the earlier attempt
        // of a repeated request.
        let fence = self.write_fence()?;
        if let Meta::Raft { server, .. } = &self.meta {
            if !self.with_catalog(|c| c.features & CAP_APPEND != 0)?
                && !server.peers_support(CAP_APPEND)?
            {
                return Err(MetaError::Unsupported(
                    "append: not every metadata node is known to support it".into(),
                )
                .into());
            }
        }
        let (size, mark) = self.with_fs(fs, |_, f| {
            let inode = f.inode(ino)?;
            let InodeKind::File { size, .. } = &inode.kind else {
                return Err(NativeError::Invalid(format!(
                    "inode {ino} is not a regular file"
                )));
            };
            let mark = inode.appends.iter().find(|m| m.writer == writer).cloned();
            Ok((*size, mark))
        })?;
        if let Some(m) = mark.filter(|m| m.seq >= seq) {
            return Ok(Appended {
                offset: m.offset,
                attr: self.fs_getattr(fs, ino)?,
            });
        }
        let end = size
            .checked_add(data.len() as u64)
            .ok_or_else(|| NativeError::Invalid("append overflows the file size".into()))?;
        let target = Target::File {
            fs,
            ino,
            replica: false,
        };
        let cells = self.merged_cells(&target, size, data)?;
        let mut dedup = true;
        loop {
            let alloc = self.lease(fence)?;
            let (placed, shared) = self.place_cells(&cells, fence, &alloc, dedup)?;
            let (written, existing) = (placed.clone(), shared.clone());
            let bytes: usize = placed.iter().map(|e| e.len()).sum();
            let op = FsOp::AppendExtents(AppendExtents {
                fs: fs.into(),
                ino,
                offset: size,
                size: end,
                extents: placed,
                shared,
                writer: writer.into(),
                seq,
                now_ns: now_ns(),
            });
            match self.commit(MetaCommand::Fs { op }, Some(fence)) {
                Ok(()) => {
                    self.telemetry.record_write(bytes);
                    break;
                }
                Err(e) => {
                    alloc.settle(&e);
                    if is_rejected(&e) {
                        Self::take_back(&alloc, &written, &existing);
                    }
                    // An extent to be shared was freed meanwhile: place the data afresh.
                    if !(dedup && is_stale_share(&e)) {
                        return Err(e);
                    }
                    dedup = false;
                }
            }
        }
        self.fs_activity.record_write(fs, ino, data);
        Ok(Appended {
            offset: size,
            attr: self.fs_getattr(fs, ino)?,
        })
    }
}
