// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! An append: data placed at the end of a file, as the log has it. The command names the size it
//! was built on and the request it answers, so it is refused if the file has another size, and
//! applied at most once however often the request is repeated.

use serde::{Deserialize, Serialize};

use super::{FsId, FsOp, InodeKind};
use crate::{
    metadata::{Catalog, ExtentId, ExtentRef, MetaError},
    raft::CAP_APPEND,
};

/// Writers whose last append an inode remembers. A request repeated after this many others have
/// appended to the same file is no longer recognised, and would be applied again.
pub const APPEND_MARKS: usize = 64;

/// The last append a writer made to a file.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AppendMark {
    /// Chosen by the client; one per mount.
    pub writer: String,
    /// Grows with every append of that writer.
    pub seq: u64,
    /// Where those bytes went.
    pub offset: u64,
}

/// Installs the extents holding a file's old last cell and the appended bytes, and records who
/// appended them.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AppendExtents {
    pub fs: FsId,
    pub ino: u64,
    /// The file's size before, where the appended bytes start.
    pub offset: u64,
    /// Its size after.
    pub size: u64,
    pub extents: Vec<ExtentRef>,
    /// As [`FsOp::InstallFileExtents`]'s.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared: Vec<ExtentId>,
    pub writer: String,
    pub seq: u64,
    pub now_ns: i64,
}

impl Catalog {
    pub(super) fn append_extents(
        &mut self,
        a: &AppendExtents,
        gc: &mut Vec<ExtentId>,
    ) -> Result<(), MetaError> {
        let inode = self.filesystem(&a.fs)?.inode(a.ino)?;
        let InodeKind::File { size, .. } = &inode.kind else {
            return Err(MetaError::IsDir(format!(
                "inode {} is not a regular file",
                a.ino
            )));
        };
        if *size != a.offset || a.size <= a.offset {
            return Err(MetaError::Invalid(format!(
                "append to inode {}: built for {} bytes, the file has {size}",
                a.ino, a.offset
            )));
        }
        if inode
            .appends
            .iter()
            .any(|m| m.writer == a.writer && m.seq >= a.seq)
        {
            return Err(MetaError::Invalid(format!(
                "append {} of {} to inode {} was applied already",
                a.seq, a.writer, a.ino
            )));
        }
        // Refuses before it changes anything, and nothing after it can refuse.
        self.apply_fs(
            &FsOp::InstallFileExtents {
                fs: a.fs.clone(),
                ino: a.ino,
                extents: a.extents.clone(),
                size: a.size,
                now_ns: a.now_ns,
                replica: false,
                shared: a.shared.clone(),
            },
            gc,
        )?;
        let marks = &mut self.fs_mut(&a.fs)?.inode_mut(a.ino)?.appends;
        marks.retain(|m| m.writer != a.writer);
        marks.push(AppendMark {
            writer: a.writer.clone(),
            seq: a.seq,
            offset: a.offset,
        });
        if marks.len() > APPEND_MARKS {
            marks.remove(0);
        }
        // The log now holds a command only builds with this capability decode.
        self.features |= CAP_APPEND;
        Ok(())
    }
}
