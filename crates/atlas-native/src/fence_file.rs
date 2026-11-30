// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! The highest write fence a data node has accepted from one metadata group, on disk.
//!
//! The fence is normally replaced atomically: a new file, synced and renamed over `fence`. That
//! needs free space, and a data node that cannot record a new term refuses every write, so a full
//! disk could never be written again, not even into ranges that deleting files had freed. A
//! reserve beside it (`fence.reserve`), written out while there is space, takes the term in place
//! when the filesystem is full. It has two slots and a write goes to the one not holding the
//! newest term, so a torn write leaves the earlier one. The fence is the highest term found in
//! the file or a slot.

use std::{
    ffi::OsString,
    fs::{self, OpenOptions},
    io,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

use crate::{checksum, durable, engine::NativeError};

const SLOT: usize = 4096;
const SLOTS: usize = 2;
const MAGIC: &[u8; 8] = b"ATLFENCE";
/// The magic and the term, which the digest after them covers.
const BODY: usize = 16;
const RECORD: usize = BODY + 32;

pub(crate) struct FenceFile {
    path: PathBuf,
    reserve: PathBuf,
    /// The reserve slot the next write goes to; it moves only once a write there is durable.
    slot: AtomicUsize,
}

impl FenceFile {
    /// Opens the fence kept at `path` and returns it with its current value (0 if never
    /// written). Makes the reserve if there is none and the filesystem has room for it.
    pub fn open(path: PathBuf) -> Result<(Self, u64), NativeError> {
        let mut name = OsString::from(path.as_os_str());
        name.push(".reserve");
        let reserve = PathBuf::from(name);
        let main = read_main(&path)?;
        let reserved = read_reserve(&reserve)?;
        let slot = match reserved {
            Some((_, newest)) => (newest + 1) % SLOTS,
            None => 0,
        };
        let value = reserved.map_or(main, |(term, _)| term.max(main));
        let file = Self {
            path,
            reserve,
            slot: AtomicUsize::new(slot),
        };
        file.make_reserve();
        Ok((file, value))
    }

    /// Records `term` durably. Callers do not overlap and never pass a lower term than before.
    pub fn store(&self, term: u64) -> io::Result<()> {
        self.store_with(term, durable::write_atomic)
    }

    fn store_with(
        &self,
        term: u64,
        replace: impl FnOnce(&Path, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        match replace(&self.path, term.to_string().as_bytes()) {
            Ok(()) => {
                self.make_reserve();
                Ok(())
            }
            // Only a full filesystem: any other error is a disk that cannot be trusted.
            Err(e) if out_of_space(&e) => self.store_reserved(term).map_err(|_| e),
            Err(e) => Err(e),
        }
    }

    fn store_reserved(&self, term: u64) -> io::Result<()> {
        // Never creates or grows the file: that needs the space there is none of.
        let file = OpenOptions::new().write(true).open(&self.reserve)?;
        let slot = self.slot.load(Ordering::Relaxed);
        file.write_all_at(&encode(term), (slot * SLOT) as u64)?;
        file.sync_data()?;
        self.slot.store((slot + 1) % SLOTS, Ordering::Relaxed);
        Ok(())
    }

    /// Best effort: without room for it now, it is tried again after a later write.
    fn make_reserve(&self) {
        if !self.reserve.exists() {
            // Real zeros, not a hole or an unwritten extent: the blocks must be allocated.
            let _ = durable::write_atomic(&self.reserve, &[0u8; SLOT * SLOTS]);
        }
    }
}

fn out_of_space(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENOSPC | libc::EDQUOT))
}

fn read_main(path: &Path) -> Result<u64, NativeError> {
    match fs::read_to_string(path) {
        Ok(s) => s
            .trim()
            .parse()
            .map_err(|e| NativeError::Invalid(format!("corrupt fence file: {e}"))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e.into()),
    }
}

fn encode(term: u64) -> [u8; SLOT] {
    let mut slot = [0u8; SLOT];
    slot[..8].copy_from_slice(MAGIC);
    slot[8..BODY].copy_from_slice(&term.to_le_bytes());
    let digest = checksum::sha256(&slot[..BODY]);
    slot[BODY..RECORD].copy_from_slice(&digest);
    slot
}

fn decode(slot: &[u8]) -> Option<u64> {
    let body = slot.get(..BODY)?;
    if !body.starts_with(MAGIC) || slot.get(BODY..RECORD)? != checksum::sha256(body) {
        return None;
    }
    Some(u64::from_le_bytes(body[8..].try_into().ok()?))
}

/// The newest term in the reserve and its slot, if any slot holds one. One unreadable slot is a
/// write cut short, which was never acted on; two mean the file is damaged.
fn read_reserve(path: &Path) -> Result<Option<(u64, usize)>, NativeError> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let corrupt = || NativeError::Invalid(format!("corrupt fence reserve {}", path.display()));
    if bytes.len() != SLOT * SLOTS {
        return Err(corrupt());
    }
    let mut newest = None;
    let mut damaged = 0;
    for (i, slot) in bytes.chunks(SLOT).enumerate() {
        match decode(slot) {
            Some(term) => {
                if newest.is_none_or(|(t, _)| term > t) {
                    newest = Some((term, i));
                }
            }
            None if slot.iter().any(|b| *b != 0) => damaged += 1,
            None => {}
        }
    }
    if damaged == SLOTS {
        return Err(corrupt());
    }
    Ok(newest)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full(_: &Path, _: &[u8]) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(libc::ENOSPC))
    }

    fn open(dir: &Path) -> (FenceFile, u64) {
        FenceFile::open(dir.join("fence")).unwrap()
    }

    fn damage(dir: &Path, slot: usize) {
        let file = OpenOptions::new()
            .write(true)
            .open(dir.join("fence.reserve"))
            .unwrap();
        file.write_all_at(b"torn", (slot * SLOT + BODY) as u64)
            .unwrap();
    }

    #[test]
    fn a_full_disk_records_the_term_in_the_reserve() {
        let td = tempfile::tempdir().unwrap();
        let (f, value) = open(td.path());
        assert_eq!(value, 0);
        f.store(3).unwrap();
        for term in 4..=8 {
            f.store_with(term, full).unwrap();
            assert_eq!(open(td.path()).1, term);
        }
        // The file still holds what it held when the disk filled up.
        assert_eq!(fs::read_to_string(td.path().join("fence")).unwrap(), "3");
        assert_eq!(
            fs::metadata(td.path().join("fence.reserve")).unwrap().len(),
            (SLOT * SLOTS) as u64
        );
        // Space is back: the file takes over again.
        open(td.path()).0.store(9).unwrap();
        assert_eq!(open(td.path()).1, 9);
    }

    #[test]
    fn a_torn_slot_leaves_the_term_before_it() {
        let td = tempfile::tempdir().unwrap();
        let (f, _) = open(td.path());
        f.store_with(5, full).unwrap();
        f.store_with(6, full).unwrap();
        damage(td.path(), 1);
        let (f, value) = open(td.path());
        assert_eq!(value, 5);
        // The next write replaces the torn slot, not the good one.
        f.store_with(7, full).unwrap();
        assert_eq!(open(td.path()).1, 7);
        damage(td.path(), 1);
        assert_eq!(open(td.path()).1, 5);
    }

    #[test]
    fn two_damaged_slots_are_an_error() {
        let td = tempfile::tempdir().unwrap();
        open(td.path());
        damage(td.path(), 0);
        damage(td.path(), 1);
        assert!(FenceFile::open(td.path().join("fence")).is_err());
    }

    #[test]
    fn other_errors_do_not_use_the_reserve() {
        let td = tempfile::tempdir().unwrap();
        let (f, _) = open(td.path());
        let broken = |_: &Path, _: &[u8]| Err(io::Error::from_raw_os_error(libc::EIO));
        let e = f.store_with(4, broken).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EIO));
        assert_eq!(open(td.path()).1, 0);
    }

    #[test]
    fn a_full_disk_without_a_reserve_is_still_an_error() {
        let td = tempfile::tempdir().unwrap();
        let (f, _) = open(td.path());
        fs::remove_file(td.path().join("fence.reserve")).unwrap();
        let e = f.store_with(4, full).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::ENOSPC));
        assert!(!td.path().join("fence.reserve").exists());
    }

    #[test]
    fn the_reserve_is_made_once_there_is_room() {
        let td = tempfile::tempdir().unwrap();
        let (f, _) = open(td.path());
        fs::remove_file(td.path().join("fence.reserve")).unwrap();
        f.store(2).unwrap();
        f.store_with(3, full).unwrap();
        assert_eq!(open(td.path()).1, 3);
    }
}
