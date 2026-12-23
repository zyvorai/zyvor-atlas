// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

use std::{
    fs::{File, OpenOptions},
    io,
    os::unix::fs::FileExt,
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    durable,
    engine::NativeError,
    metrics::{Histogram, HistogramSnapshot},
    prealloc::{PreallocConfig, PreallocStats, Preparer, Tail},
    sync_guard::SyncGuard,
};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DeviceId(pub String);

/// Byte-addressed extent storage the engine writes replicas to: a local [`FileDevice`] or a
/// [`crate::data_node::RemoteDevice`].
///
/// `fence` is the writer's Raft term. Remote data nodes reject writes whose fence is below the
/// highest they have accepted; local files ignore it.
pub trait BlockStore: std::fmt::Debug + Send + Sync {
    /// Appends `data` at the end of the device and returns its offset.
    fn append(&self, fence: u64, data: &[u8]) -> Result<u64, NativeError>;
    /// Overwrites `data.len()` bytes at `offset`. Never extends the device.
    fn write_at(&self, fence: u64, offset: u64, data: &[u8]) -> Result<(), NativeError>;
    fn read_exact_at(&self, offset: u64, len: usize) -> Result<Vec<u8>, NativeError>;
    fn len(&self) -> Result<u64, NativeError>;
    fn is_empty(&self) -> Result<bool, NativeError> {
        Ok(self.len()? == 0)
    }
    /// Whether a write takes exactly the space it asks for. Block-aligned devices round it up,
    /// so they hold no deltas.
    fn byte_granular(&self) -> Result<bool, NativeError> {
        Ok(false)
    }
    /// Count and latency of the device's data syncs, for a device that syncs with a call of its
    /// own. `None` otherwise: remote devices, and those that write through with `O_DSYNC`.
    fn sync_latency(&self) -> Option<HistogramSnapshot> {
        None
    }
    /// Network address a client can read this device at directly, if it is remote.
    fn endpoint(&self) -> Option<&str> {
        None
    }
    /// Why this device refuses writes until it is reopened, if a local device does: making
    /// data durable failed. `None` for a remote device, whose node knows.
    fn failure(&self) -> Option<String> {
        None
    }
    /// Asks the device why it refuses writes until reopened, if it does: for a remote device a
    /// request to its node. An error means the device could not be asked.
    fn probe(&self) -> Result<Option<String>, NativeError> {
        self.len()?;
        Ok(self.failure())
    }
    /// Counters of a local device that prepares its space ahead of appends
    /// (`crate::prealloc`); `None` for any other.
    fn prealloc_stats(&self) -> Option<PreallocStats> {
        None
    }
    /// The room left for new data under this device; `None` if it cannot tell. For a remote
    /// device a request to its node.
    fn space(&self) -> Result<Option<Space>, NativeError> {
        Ok(None)
    }
    /// Called before the process exits: a device that prepares ahead stops taking appends and
    /// gives the unused space back. Nothing for any other.
    fn seal(&self) {}
    /// Makes the device at least `len` bytes long, durably, so that appends land past that and
    /// writes below it are allowed. What is added reads as zeros; nothing present changes.
    /// For a device that lost space being accepted back
    /// ([`crate::engine::NativeEngine::rejoin_device`]).
    fn extend(&self, _fence: u64, _len: u64) -> Result<(), NativeError> {
        Err(NativeError::Invalid(
            "this device cannot be lengthened".into(),
        ))
    }
}

/// Room left for appends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Space {
    pub free: u64,
    /// The size `free` is out of: what an unprivileged writer has used plus `free`. 0 if the
    /// device cannot tell (a data node of an older build).
    #[serde(default)]
    pub total: u64,
    /// Devices of one node with the same value draw on the same room.
    pub pool: u64,
}

/// The room left on the filesystem holding `file`, for an unprivileged writer.
fn filesystem_space(file: &File) -> io::Result<Space> {
    use std::os::{fd::AsRawFd, unix::fs::MetadataExt};
    // SAFETY: `statvfs` is plain data, so all zeros is a value of it.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: the descriptor is open and `stat` is writable for the duration of the call.
    if unsafe { libc::fstatvfs(file.as_raw_fd(), &mut stat) } != 0 {
        return Err(io::Error::last_os_error());
    }
    #[allow(clippy::unnecessary_cast)] // the field types differ between systems
    let bytes = |blocks: u64| blocks.saturating_mul(stat.f_frsize as u64);
    #[allow(clippy::unnecessary_cast)]
    let used = (stat.f_blocks as u64).saturating_sub(stat.f_bfree as u64);
    #[allow(clippy::unnecessary_cast)]
    let avail = stat.f_bavail as u64;
    Ok(Space {
        free: bytes(avail),
        total: bytes(used.saturating_add(avail)),
        pool: file.metadata()?.dev(),
    })
}

/// Stands in for a device that could not be opened, so that its node still starts and serves its
/// other devices. It keeps the position (replicas record their device index), refuses every
/// access and reports why through [`BlockStore::failure`].
#[derive(Debug)]
pub(crate) struct FailedDevice {
    cause: String,
}

impl FailedDevice {
    pub fn new(path: &Path, error: &io::Error) -> Self {
        let cause = format!("{} could not be opened: {error}", path.display());
        crate::log_line!("atlas-native: device {cause}");
        Self { cause }
    }

    fn refuse<T>(&self) -> Result<T, NativeError> {
        Err(io::Error::other(format!("device {}", self.cause)).into())
    }
}

impl BlockStore for FailedDevice {
    fn append(&self, _fence: u64, _data: &[u8]) -> Result<u64, NativeError> {
        self.refuse()
    }
    fn write_at(&self, _fence: u64, _offset: u64, _data: &[u8]) -> Result<(), NativeError> {
        self.refuse()
    }
    fn read_exact_at(&self, _offset: u64, _len: usize) -> Result<Vec<u8>, NativeError> {
        self.refuse()
    }
    /// Nothing is known to be in use.
    fn len(&self) -> Result<u64, NativeError> {
        Ok(0)
    }
    fn failure(&self) -> Option<String> {
        Some(self.cause.clone())
    }
    fn extend(&self, _fence: u64, _len: u64) -> Result<(), NativeError> {
        self.refuse()
    }
}

/// Makes the data written to a file durable. [`DataSync`] is what devices and the metadata log
/// use; tests substitute one that stalls or fails.
pub trait DeviceSync: std::fmt::Debug + Send + Sync {
    fn sync_data(&self, file: &File) -> io::Result<()>;
}

/// `fdatasync` ([`File::sync_data`]).
#[derive(Debug, Default, Clone, Copy)]
pub struct DataSync;

impl DeviceSync for DataSync {
    fn sync_data(&self, file: &File) -> io::Result<()> {
        file.sync_data()
    }
}

impl BlockStore for FileDevice {
    fn space(&self) -> Result<Option<Space>, NativeError> {
        Ok(Some(filesystem_space(&self.positional)?))
    }

    fn byte_granular(&self) -> Result<bool, NativeError> {
        Ok(true)
    }
    fn append(&self, _fence: u64, data: &[u8]) -> Result<u64, NativeError> {
        FileDevice::append(self, data)
    }
    fn write_at(&self, _fence: u64, offset: u64, data: &[u8]) -> Result<(), NativeError> {
        FileDevice::write_at(self, offset, data)
    }
    fn read_exact_at(&self, offset: u64, len: usize) -> Result<Vec<u8>, NativeError> {
        FileDevice::read_exact_at(self, offset, len)
    }
    fn len(&self) -> Result<u64, NativeError> {
        FileDevice::len(self)
    }
    fn sync_latency(&self) -> Option<HistogramSnapshot> {
        Some(self.syncs.snapshot())
    }
    fn failure(&self) -> Option<String> {
        self.guard.failure()
    }
    fn prealloc_stats(&self) -> Option<PreallocStats> {
        self.preparer.as_ref().map(Preparer::stats)
    }
    fn seal(&self) {
        self.cut_to_used_length();
    }
    fn extend(&self, _fence: u64, len: u64) -> Result<(), NativeError> {
        FileDevice::extend(self, len)
    }
}

/// Positional I/O on one file. An append only reserves its offset under a lock, then writes and
/// syncs like an in-place write, so concurrent appends (and their syncs) overlap.
///
/// A write returns only once its data is durable. After a failed sync the device refuses writes
/// until it is reopened, and a write is not acknowledged while a sync that could have been told
/// about its data is still running (see `sync_guard.rs`). Reads go on: ranges acknowledged
/// before the failure are unaffected, and nothing may refer to the others.
///
/// Nothing at or beyond the file's length was ever handed out, so a reopened device appends from
/// there. With preallocation (`crate::prealloc`) the length runs ahead of the space in use while
/// the device is open, and after an unclean stop.
#[derive(Debug)]
pub struct FileDevice {
    id: DeviceId,
    path: PathBuf,
    /// End of the space handed out to appends, including ones still being written.
    tail: Arc<Tail>,
    positional: File,
    /// The `sync_data` calls of appends and overwrites.
    syncs: Histogram,
    sync: Arc<dyn DeviceSync>,
    guard: Arc<SyncGuard>,
    /// Zeroes the file ahead of appends, when preallocation is on.
    preparer: Option<Preparer>,
}

impl FileDevice {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, NativeError> {
        Self::open_with_sync(path, Box::new(DataSync))
    }

    /// [`Self::open`] with `sync` in place of `fdatasync`.
    #[doc(hidden)]
    pub fn open_with_sync(
        path: impl AsRef<Path>,
        sync: Box<dyn DeviceSync>,
    ) -> Result<Self, NativeError> {
        // `sync` is for writers; what the `prealloc-test` feature adds syncs for real.
        Self::open_inner(
            path.as_ref(),
            Arc::from(sync),
            Arc::new(DataSync),
            PreallocConfig::implicit(),
        )
    }

    /// [`Self::open_with_sync`] with preallocation as `prealloc` says; `sync` is also what the
    /// preparer syncs with.
    #[doc(hidden)]
    pub fn open_with_config(
        path: impl AsRef<Path>,
        sync: Box<dyn DeviceSync>,
        prealloc: PreallocConfig,
    ) -> Result<Self, NativeError> {
        let sync: Arc<dyn DeviceSync> = Arc::from(sync);
        Self::open_inner(path.as_ref(), sync.clone(), sync, prealloc)
    }

    fn open_inner(
        path: &Path,
        sync: Arc<dyn DeviceSync>,
        prepare_sync: Arc<dyn DeviceSync>,
        prealloc: PreallocConfig,
    ) -> Result<Self, NativeError> {
        let path = path.to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)?;
        // After a failed sync, in this process or an earlier one, the page cache can hold data
        // the disk never got. Read from the disk.
        durable::drop_cached(&path);
        let tail = Arc::new(Tail::new(file.metadata()?.len()));
        let guard = Arc::new(SyncGuard::new(format!("device {}", path.display())));
        let preparer = prealloc
            .enabled
            .then(|| Preparer::start(&path, tail.clone(), prepare_sync, guard.clone(), prealloc))
            .transpose()?;
        Ok(Self {
            id: DeviceId(Uuid::new_v4().to_string()),
            guard,
            path,
            tail,
            positional: file,
            syncs: Histogram::default(),
            sync,
            preparer,
        })
    }

    pub fn id(&self) -> &DeviceId {
        &self.id
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Returns once the data this thread has written is durable.
    fn make_durable(&self) -> Result<(), NativeError> {
        self.guard.run(|| self.sync_data())?;
        Ok(())
    }

    pub fn append(&self, data: &[u8]) -> Result<u64, NativeError> {
        self.guard.check()?;
        let off = self.tail.reserve(data.len() as u64)?;
        if let Err(e) = self.positional.write_all_at(data, off) {
            // Give the space back unless a later append already took the space after it; an
            // unacknowledged append is referenced by nothing either way.
            self.tail.unreserve(off, data.len() as u64);
            return Err(e.into());
        }
        // After a failed sync the space stays handed out: what the disk holds there is unknown.
        self.make_durable()?;
        Ok(off)
    }

    /// Overwrites `data.len()` bytes at `offset` (reuse of a freed range). Never extends the
    /// space in use.
    pub fn write_at(&self, offset: u64, data: &[u8]) -> Result<(), NativeError> {
        self.guard.check()?;
        let end = self.len()?;
        if offset + data.len() as u64 > end {
            return Err(NativeError::Invalid(format!(
                "write_at {offset}+{} past device end {end}",
                data.len()
            )));
        }
        self.positional.write_all_at(data, offset)?;
        self.make_durable()
    }

    /// See [`BlockStore::extend`]. The new space is a hole but for its last byte.
    pub fn extend(&self, len: u64) -> Result<(), NativeError> {
        self.guard.check()?;
        let used = self.len()?;
        if len <= used {
            return Ok(());
        }
        let more = len - used;
        let off = self.tail.reserve(more)?;
        if let Err(e) = self.positional.write_all_at(&[0], off + more - 1) {
            self.tail.unreserve(off, more);
            return Err(e.into());
        }
        self.make_durable()
    }

    fn cut_to_used_length(&self) {
        let keep_length = self.guard.failure().is_some();
        if let Err(e) = self.tail.seal(&self.positional, keep_length) {
            crate::log_line!(
                "atlas-native: could not cut {} back to its used length: {e}",
                self.path.display()
            );
        }
    }

    fn sync_data(&self) -> std::io::Result<()> {
        self.syncs.time(|| self.sync.sync_data(&self.positional))
    }

    /// Bytes of the device in use: the file's length, or the append position while the file is
    /// prepared ahead of it.
    pub fn len(&self) -> Result<u64, NativeError> {
        if self.preparer.is_some() {
            return self.tail.end();
        }
        Ok(self.positional.metadata()?.len())
    }

    pub fn is_empty(&self) -> Result<bool, NativeError> {
        Ok(self.len()? == 0)
    }

    pub fn read_exact_at(&self, offset: u64, len: usize) -> Result<Vec<u8>, NativeError> {
        // Prepared space past the append position must not read as data.
        if self.preparer.is_some() {
            let end = self.tail.end()?;
            if offset.checked_add(len as u64).is_none_or(|stop| stop > end) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!("read {offset}+{len} past device end {end}"),
                )
                .into());
            }
        }
        let mut buf = vec![0u8; len];
        self.positional.read_exact_at(&mut buf, offset)?;
        Ok(buf)
    }
}

impl Drop for FileDevice {
    fn drop(&mut self) {
        if let Some(preparer) = self.preparer.take() {
            // Joined first, so that a failure of its last sync is known.
            drop(preparer);
            self.cut_to_used_length();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_appends_get_disjoint_space() {
        let td = tempfile::tempdir().unwrap();
        let d = FileDevice::open(td.path().join("dev")).unwrap();
        d.append(b"existing").unwrap();
        let offsets: Vec<(u8, u64)> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..8u8)
                .map(|i| {
                    let d = &d;
                    s.spawn(move || (i, d.append(&vec![i; 1000 + i as usize]).unwrap()))
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for (i, off) in &offsets {
            assert!(*off >= 8);
            let got = d.read_exact_at(*off, 1000 + *i as usize).unwrap();
            assert!(got.iter().all(|b| b == i), "append {i} was overwritten");
        }
        let total: u64 = (0..8).map(|i| 1000 + i).sum::<u64>() + 8;
        assert_eq!(d.len().unwrap(), total);
        // A reopened device appends after everything.
        drop(d);
        let d = FileDevice::open(td.path().join("dev")).unwrap();
        assert_eq!(d.append(b"x").unwrap(), total);
    }
}
