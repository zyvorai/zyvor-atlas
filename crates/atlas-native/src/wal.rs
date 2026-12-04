// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use serde::{
    de::{DeserializeOwned, IgnoredAny},
    Deserialize, Serialize,
};

use crate::{
    checksum,
    device::{DataSync, DeviceSync},
    durable::{self, sync_dir},
    metrics::{Histogram, HistogramSnapshot},
    sync_guard::SyncGuard,
};

#[derive(Debug, thiserror::Error)]
pub enum WalError {
    #[error("wal io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("wal decode error: {0}")]
    Decode(#[from] serde_json::Error),
    #[error("wal index regression: expected > {last}, got {next}")]
    IndexRegression { last: u64, next: u64 },
    #[error("wal corrupt at line {line}: {reason}")]
    Corrupt { line: usize, reason: String },
    #[error("wal failed earlier, refusing writes until it is reopened: {0}")]
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WalRecord<T> {
    pub term: u64,
    pub index: u64,
    pub command: T,
}

/// One line of the file, parsed strictly: a field it does not know, a missing one or a repeated
/// one rejects the line. The checksum is recognised by its key, so a line whose key was altered
/// must not pass as a line that never had one.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Frame {
    #[serde(rename = "term")]
    _term: u64,
    index: u64,
    #[serde(rename = "command")]
    _command: IgnoredAny,
    sum: Option<IgnoredAny>,
}

/// What introduces the checksum, the last member of a line: the SHA-256, in hex, of every byte
/// of the line before this.
const SUM_OPEN: &str = ",\"sum\":\"";
const SUM_CLOSE: &str = "\"}";
const SUM_HEX: usize = 64;

fn sum_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    checksum::sha256(bytes)
        .iter()
        .fold(String::with_capacity(SUM_HEX), |mut s, b| {
            // Writing to a String cannot fail.
            let _ = write!(s, "{b:02x}");
            s
        })
}

/// `record`, a JSON object without a checksum, as a line with one (no newline).
fn seal(record: &str) -> Option<String> {
    let body = record.trim_end().strip_suffix('}')?;
    Some(format!(
        "{body}{SUM_OPEN}{}{SUM_CLOSE}",
        sum_hex(body.as_bytes())
    ))
}

/// One record as read: its index and the line to keep for it, which carries a checksum.
///
/// A line written before records carried one is accepted as it is, since nothing could tell
/// whether it was altered; it is given one here, so that the next rewrite protects it.
fn parse_line(line: &[u8]) -> Result<(u64, String), String> {
    let line = std::str::from_utf8(line).map_err(|e| e.to_string())?;
    let frame: Frame = serde_json::from_str(line).map_err(|e| e.to_string())?;
    if frame.sum.is_none() {
        // `"sum":null` also ends up here and is refused when the line is sealed a second time.
        let sealed = seal(line).ok_or("not an object")?;
        serde_json::from_str::<Frame>(&sealed).map_err(|e| e.to_string())?;
        return Ok((frame.index, sealed));
    }
    let intact = line
        .strip_suffix(SUM_CLOSE)
        .filter(|l| l.len() >= SUM_HEX && l.is_char_boundary(l.len() - SUM_HEX))
        .map(|l| l.split_at(l.len() - SUM_HEX))
        .and_then(|(l, hex)| Some((l.strip_suffix(SUM_OPEN)?, hex)))
        .is_some_and(|(body, hex)| sum_hex(body.as_bytes()) == hex);
    if !intact {
        return Err("checksum mismatch".into());
    }
    Ok((frame.index, line.to_string()))
}

/// Whether the bytes after the last newline can be what an interrupted append left: part of a
/// line, never a whole JSON value (a record that is all there but wrong was altered), and
/// nothing but unwritten (zero) bytes after one.
fn may_be_torn(tail: &[u8]) -> bool {
    let mut values = serde_json::Deserializer::from_slice(tail).into_iter::<IgnoredAny>();
    match values.next() {
        Some(Ok(_)) => {
            let rest = &tail[values.byte_offset()..];
            !rest.is_empty() && rest.iter().all(|b| *b == 0 || b.is_ascii_whitespace())
        }
        _ => true,
    }
}

/// The log. After any failed write or sync it refuses every later one until it is reopened: a
/// failed `fdatasync` is reported once and leaves the unwritten records in the page cache marked
/// clean, so syncing again would succeed without them being on disk.
///
/// A sync may also run on another thread ([`Wal::begin_sync`]) while the log is appended to and
/// synced here. Every sync of the file goes through one [`SyncGuard`], because the kernel reports
/// a writeback error to only one of the calls on an open file.
#[derive(Debug)]
pub struct Wal {
    dir: PathBuf,
    path: PathBuf,
    file: Arc<File>,
    last_index: u64,
    /// Highest index known to be on disk (written by an fsynced append or a rewrite).
    synced_index: u64,
    records: u64,
    /// The fsyncs of appended records (rewrites of the file are not among them). Behind a
    /// pointer, which also keeps the log, which the engine holds in an enum, small.
    syncs: Arc<Histogram>,
    /// What `file` is flushed with.
    sync: Arc<dyn DeviceSync>,
    /// Orders the answers of syncs that overlap, and keeps the first one's failure.
    guard: Arc<SyncGuard>,
    /// Raised whenever the file is replaced, which cuts or renumbers what a sync begun earlier
    /// covered.
    generation: u64,
    /// The first failed write or sync.
    failed: Option<String>,
    /// Whether that was for lack of room.
    full: bool,
}

/// A sync of every record the log held when [`Wal::begin_sync`] made this, to be run without the
/// log: records may be appended meanwhile.
#[derive(Debug)]
pub struct LogSync {
    file: Arc<File>,
    syncs: Arc<Histogram>,
    sync: Arc<dyn DeviceSync>,
    guard: Arc<SyncGuard>,
    through: u64,
    generation: u64,
}

impl LogSync {
    /// The last index this sync covers.
    pub fn through(&self) -> u64 {
        self.through
    }

    /// Waits for the disk. The result goes to [`Wal::finish_sync`]; until then the log does not
    /// count anything this covered.
    pub fn run(self) -> LogSynced {
        let result = self
            .guard
            .run(|| self.syncs.time(|| self.sync.sync_data(&self.file)));
        LogSynced {
            through: self.through,
            generation: self.generation,
            result,
        }
    }
}

/// What a [`LogSync`] did.
#[derive(Debug)]
pub struct LogSynced {
    through: u64,
    generation: u64,
    result: io::Result<()>,
}

impl Wal {
    pub fn open(root: impl AsRef<Path>) -> Result<Self, WalError> {
        let dir = root.as_ref().to_path_buf();
        fs::create_dir_all(&dir)?;
        let path = dir.join("metadata.wal");
        let (lines, torn) = scan(&path)?;
        let file = Arc::new(open_append(&path)?);
        let mut wal = Self {
            dir,
            path,
            file,
            last_index: lines.last().map(|(i, _)| *i).unwrap_or(0),
            synced_index: lines.last().map(|(i, _)| *i).unwrap_or(0),
            records: lines.len() as u64,
            syncs: Arc::default(),
            sync: Arc::new(DataSync),
            guard: Arc::new(SyncGuard::new("metadata log")),
            generation: 0,
            failed: None,
            full: false,
        };
        // What was just read may exist only in the page cache: a sync that failed before a
        // restart leaves its records there. Writing them to a new file makes them durable, as
        // `synced_index` claims they are. A torn final line was never fsynced as a whole record,
        // so it was never acknowledged, and is dropped.
        if torn || wal.records > 0 {
            wal.rewrite(|_| true)?;
        }
        Ok(wal)
    }

    pub fn append<T: Serialize>(&mut self, record: &WalRecord<T>) -> Result<(), WalError> {
        self.append_unsynced(record)?;
        self.sync()
    }

    /// Writes the record without waiting for the disk; it is durable once [`Self::sync`] returns
    /// (or `synced_index()` covers it). A crash before that may lose it, never tear it.
    pub fn append_unsynced<T: Serialize>(&mut self, record: &WalRecord<T>) -> Result<(), WalError> {
        self.check()?;
        if record.index <= self.last_index {
            return Err(WalError::IndexRegression {
                last: self.last_index,
                next: record.index,
            });
        }
        let record_json = serde_json::to_string(record)?;
        let mut line = seal(&record_json)
            .ok_or_else(|| WalError::Io(io::Error::other("a record is not a JSON object")))?
            .into_bytes();
        line.push(b'\n');
        // A partial line must not end up in front of a later record.
        (&*self.file)
            .write_all(&line)
            .map_err(|e| self.fail(e.into()))?;
        self.last_index = record.index;
        self.records += 1;
        Ok(())
    }

    /// Flushes every unsynced append with one fsync; a no-op when there is none.
    pub fn sync(&mut self) -> Result<(), WalError> {
        self.check()?;
        if self.synced_index < self.last_index {
            self.guard
                .run(|| self.syncs.time(|| self.sync.sync_data(&self.file)))
                .map_err(|e| self.fail(e.into()))?;
            self.synced_index = self.last_index;
        }
        Ok(())
    }

    /// A sync of the unsynced appends for another thread to run, or `None` when there are none.
    pub fn begin_sync(&self) -> Result<Option<LogSync>, WalError> {
        self.check()?;
        Ok((self.synced_index < self.last_index).then(|| LogSync {
            file: self.file.clone(),
            syncs: self.syncs.clone(),
            sync: self.sync.clone(),
            guard: self.guard.clone(),
            through: self.last_index,
            generation: self.generation,
        }))
    }

    /// Counts what a [`LogSync`] of this log made durable. A failed one fails the log. One whose
    /// file has been replaced since counts for nothing: the records at those indexes may be
    /// others now.
    pub fn finish_sync(&mut self, synced: LogSynced) -> Result<(), WalError> {
        synced.result.map_err(|e| self.fail(e.into()))?;
        self.check()?;
        if synced.generation == self.generation {
            self.synced_index = self.synced_index.max(synced.through.min(self.last_index));
        }
        Ok(())
    }

    /// Errors once a write or sync of the log has failed, including one that ran elsewhere and
    /// has not been reported to [`Self::finish_sync`] yet.
    pub fn check(&self) -> Result<(), WalError> {
        match self.failed.clone().or_else(|| self.guard.failure()) {
            None => Ok(()),
            Some(cause) => Err(WalError::Failed(cause)),
        }
    }

    fn fail(&mut self, error: WalError) -> WalError {
        if self.failed.is_none() {
            self.full = matches!(&error, WalError::Io(e) if durable::lacked_space(e));
            self.failed = Some(error.to_string());
        }
        error
    }

    /// Why the log refuses writes, if lack of room is the reason.
    ///
    /// Like [`Self::check`], this sees a sync that failed elsewhere and is not reported yet.
    pub(crate) fn out_of_space(&self) -> Option<String> {
        match &self.failed {
            Some(cause) => self.full.then(|| cause.clone()),
            None => self.guard.out_of_space(),
        }
    }

    pub fn synced_index(&self) -> u64 {
        self.synced_index
    }

    /// Count and latency of the fsyncs of appended records since the log was opened.
    pub fn sync_latency(&self) -> HistogramSnapshot {
        self.syncs.snapshot()
    }

    #[cfg(test)]
    pub(crate) fn set_sync(&mut self, sync: Box<dyn DeviceSync>) {
        self.sync = Arc::from(sync);
    }

    pub fn replay<T: DeserializeOwned>(&self) -> Result<Vec<WalRecord<T>>, WalError> {
        let (lines, _) = scan(&self.path)?;
        lines
            .iter()
            .map(|(_, l)| serde_json::from_str(l).map_err(WalError::from))
            .collect()
    }

    pub fn last_index(&self) -> u64 {
        self.last_index
    }

    /// Number of records currently retained in the log file.
    pub fn len(&self) -> u64 {
        self.records
    }

    pub fn is_empty(&self) -> bool {
        self.records == 0
    }

    /// Keeps `last_index` at or above a checkpointed index, so indexes stay monotonic even when
    /// compaction has removed every record from the file.
    pub fn raise_floor(&mut self, index: u64) {
        self.last_index = self.last_index.max(index);
        self.synced_index = self.synced_index.max(index);
    }

    /// Drops every record with `index <= through`. Only safe once state covering `through` has
    /// been durably checkpointed.
    pub fn compact_through(&mut self, through: u64) -> Result<u64, WalError> {
        self.rewrite(|i| i > through)
    }

    /// Drops every record with `index > after` (Raft log-conflict resolution).
    pub fn truncate_after(&mut self, after: u64) -> Result<u64, WalError> {
        let removed = self.rewrite(|i| i <= after)?;
        self.last_index = after;
        self.synced_index = after;
        Ok(removed)
    }

    /// Empties the log and restarts indexing just above `floor` (snapshot installation).
    pub fn reset(&mut self, floor: u64) -> Result<(), WalError> {
        self.rewrite(|_| false)?;
        self.last_index = floor;
        self.synced_index = floor;
        Ok(())
    }

    /// Replaces the file with one holding the records `keep` selects. A failure part-way (the
    /// new file may be in place while `file` still names the old one) fails the log.
    fn rewrite(&mut self, keep: impl Fn(u64) -> bool) -> Result<u64, WalError> {
        // A sync running on the old file may be about to report that its data was lost.
        self.guard.drain().map_err(|e| self.fail(e.into()))?;
        self.check()?;
        self.replace_file(keep).map_err(|e| self.fail(e))
    }

    fn replace_file(&mut self, keep: impl Fn(u64) -> bool) -> Result<u64, WalError> {
        let (lines, _) = scan(&self.path)?;
        let tmp = self.dir.join("metadata.wal.tmp");
        let mut kept = 0u64;
        {
            let mut f = File::create(&tmp)?;
            for (i, l) in &lines {
                if keep(*i) {
                    f.write_all(l.as_bytes())?;
                    f.write_all(b"\n")?;
                    kept += 1;
                }
            }
            f.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;
        sync_dir(&self.dir)?;
        self.file = Arc::new(open_append(&self.path)?);
        self.generation += 1;
        self.synced_index = self.last_index;
        let removed = self.records.saturating_sub(kept);
        self.records = kept;
        Ok(removed)
    }
}

fn open_append(path: &Path) -> Result<File, WalError> {
    Ok(OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(path)?)
}

/// Returns every complete `(index, line)`, each line with its checksum ([`parse_line`]), and
/// whether the file ends in a torn one.
///
/// Only the end of the file can be torn: bytes after the last newline that do not make up a
/// record, or a last line holding zero bytes (which no record contains: the length of the file
/// reached the disk and part of the data did not). Anything else that does not read back as
/// written is corruption, and the log does not open.
fn scan(path: &Path) -> Result<(Vec<(u64, String)>, bool), WalError> {
    if !path.exists() {
        return Ok((Vec::new(), false));
    }
    let bytes = fs::read(path)?;
    let lines: Vec<&[u8]> = bytes.split(|b| *b == b'\n').collect();
    let blank = |l: &[u8]| l.iter().all(u8::is_ascii_whitespace);
    let last_non_empty = lines.iter().rposition(|l| !blank(l));
    let mut out: Vec<(u64, String)> = Vec::with_capacity(lines.len());
    let mut torn = false;
    for (n, line) in lines.iter().copied().enumerate() {
        if blank(line) {
            continue;
        }
        // `split` yields what follows the last newline as its last piece.
        let unterminated = n + 1 == lines.len();
        match parse_line(line) {
            Ok((index, sealed)) => {
                if let Some((prev, _)) = out.last() {
                    if index <= *prev {
                        return Err(WalError::Corrupt {
                            line: n + 1,
                            reason: format!("index {index} after {prev}"),
                        });
                    }
                }
                out.push((index, sealed));
            }
            Err(_) if unterminated && may_be_torn(line) => torn = true,
            Err(_) if Some(n) == last_non_empty && line.contains(&0) => torn = true,
            Err(reason) => {
                return Err(WalError::Corrupt {
                    line: n + 1,
                    reason,
                })
            }
        }
    }
    Ok((out, torn))
}

#[cfg(test)]
mod tests {
    use std::thread;

    use super::*;

    fn rec(index: u64) -> WalRecord<String> {
        WalRecord {
            term: 1,
            index,
            command: format!("c{index}"),
        }
    }

    #[test]
    fn unsynced_appends_are_covered_by_one_sync() {
        let td = tempfile::tempdir().unwrap();
        let mut wal = Wal::open(td.path()).unwrap();
        wal.append(&rec(1)).unwrap();
        assert_eq!(wal.synced_index(), 1);
        assert_eq!(wal.sync_latency().count(), 1);
        wal.append_unsynced(&rec(2)).unwrap();
        wal.append_unsynced(&rec(3)).unwrap();
        assert_eq!((wal.last_index(), wal.synced_index()), (3, 1));
        wal.sync().unwrap();
        assert_eq!(wal.synced_index(), 3);
        // A sync with nothing to flush is not counted.
        wal.sync().unwrap();
        assert_eq!(wal.sync_latency().count(), 2);

        wal.append_unsynced(&rec(4)).unwrap();
        wal.truncate_after(2).unwrap();
        assert_eq!((wal.last_index(), wal.synced_index()), (2, 2));
        drop(wal);
        let wal = Wal::open(td.path()).unwrap();
        let replayed: Vec<u64> = wal
            .replay::<String>()
            .unwrap()
            .iter()
            .map(|r| r.index)
            .collect();
        assert_eq!(replayed, [1, 2]);
        assert_eq!(wal.synced_index(), 2);
    }

    #[test]
    fn a_sync_run_elsewhere_counts_only_what_it_began_with() {
        let td = tempfile::tempdir().unwrap();
        let mut wal = Wal::open(td.path()).unwrap();
        assert!(wal.begin_sync().unwrap().is_none());
        wal.append_unsynced(&rec(1)).unwrap();
        wal.append_unsynced(&rec(2)).unwrap();
        let sync = wal.begin_sync().unwrap().unwrap();
        wal.append_unsynced(&rec(3)).unwrap();
        assert_eq!(sync.through(), 2);
        let synced = thread::spawn(move || sync.run()).join().unwrap();
        assert_eq!(wal.synced_index(), 0, "counted before it was reported");
        wal.finish_sync(synced).unwrap();
        assert_eq!(wal.synced_index(), 2);
        assert_eq!(wal.sync_latency().count(), 1);

        // The file is replaced and index 3 written again before the sync is reported: it says
        // nothing about the new record.
        let sync = wal.begin_sync().unwrap().unwrap();
        wal.truncate_after(2).unwrap();
        wal.append_unsynced(&rec(3)).unwrap();
        wal.finish_sync(sync.run()).unwrap();
        assert_eq!((wal.last_index(), wal.synced_index()), (3, 2));
        wal.sync().unwrap();
        assert_eq!(wal.synced_index(), 3);
    }

    fn path(dir: &Path) -> PathBuf {
        dir.join("metadata.wal")
    }

    fn three(dir: &Path) -> String {
        let mut wal = Wal::open(dir).unwrap();
        for i in 1..=3 {
            wal.append(&WalRecord {
                term: 7,
                index: i,
                command: format!("offset={}", i * 1_048_576),
            })
            .unwrap();
        }
        fs::read_to_string(path(dir)).unwrap()
    }

    fn refused(dir: &Path, bytes: &[u8]) -> bool {
        fs::write(path(dir), bytes).unwrap();
        let refused = matches!(Wal::open(dir), Err(WalError::Corrupt { .. }));
        // A refused log is left as it was found.
        refused && fs::read(path(dir)).unwrap() == bytes
    }

    fn opened(dir: &Path, bytes: &[u8]) -> Vec<u64> {
        fs::write(path(dir), bytes).unwrap();
        let wal = Wal::open(dir).unwrap();
        wal.replay::<String>()
            .unwrap()
            .iter()
            .map(|r| r.index)
            .collect()
    }

    #[test]
    fn a_changed_digit_is_refused_wherever_it_is() {
        let td = tempfile::tempdir().unwrap();
        let log = three(td.path());
        // In the middle, and in the last line, which is complete and so not torn.
        for value in ["offset=2097152", "offset=3145728"] {
            let altered = log.replacen(value, &value.replace('7', "8"), 1);
            assert_ne!(altered, log);
            assert!(refused(td.path(), altered.as_bytes()), "{value}");
            // Without the final newline too: the record is all there.
            assert!(refused(td.path(), altered.trim_end().as_bytes()), "{value}");
        }
        assert!(refused(
            td.path(),
            log.replacen("\"term\":7", "\"term\":8", 1).as_bytes()
        ));
        assert!(refused(
            td.path(),
            log.replacen("\"index\":3", "\"index\":9", 1).as_bytes()
        ));
    }

    #[test]
    fn no_single_changed_bit_passes_as_other_data() {
        let td = tempfile::tempdir().unwrap();
        let log = three(td.path()).into_bytes();
        let original = opened(td.path(), &log);
        let lines = |dir: &Path| fs::read(path(dir)).unwrap();
        for at in 0..log.len() {
            for bit in 0..8 {
                let mut altered = log.clone();
                altered[at] ^= 1 << bit;
                fs::write(path(td.path()), &altered).unwrap();
                let Ok(wal) = Wal::open(td.path()) else {
                    continue;
                };
                // Only the final newline can change without the log being refused, and then
                // every record still reads as written.
                assert_eq!(at, log.len() - 1, "bit {bit} of byte {at} was accepted");
                let replayed: Vec<u64> = wal
                    .replay::<String>()
                    .unwrap()
                    .iter()
                    .map(|r| r.index)
                    .collect();
                assert_eq!(replayed, original);
                assert_eq!(lines(td.path()), log);
            }
        }
    }

    #[test]
    fn a_torn_tail_is_dropped() {
        let td = tempfile::tempdir().unwrap();
        let log = three(td.path()).into_bytes();
        let third = log[..log.len() - 1]
            .iter()
            .rposition(|b| *b == b'\n')
            .unwrap()
            + 1;
        // Cut anywhere within the last line.
        for cut in third + 1..log.len() - 1 {
            assert_eq!(opened(td.path(), &log[..cut]), [1, 2], "cut at {cut}");
        }
        // All of it but the newline.
        assert_eq!(opened(td.path(), &log[..log.len() - 1]), [1, 2, 3]);
        // The length reached the disk and (part of) the data did not.
        let mut zeros = log[..third].to_vec();
        zeros.resize(log.len(), 0);
        assert_eq!(opened(td.path(), &zeros), [1, 2]);
        let mut hole = log.clone();
        hole[third + 5..third + 20].fill(0);
        assert_eq!(opened(td.path(), &hole), [1, 2]);
        // Cut within a multi-byte character.
        let mut cut = log[..third].to_vec();
        cut.extend_from_slice(b"{\"term\":7,\"index\":3,\"command\":\"\xc3");
        assert_eq!(opened(td.path(), &cut), [1, 2]);
        // Zeros in the middle of the log are not a torn tail.
        let mut middle = log.clone();
        middle[3..10].fill(0);
        assert!(refused(td.path(), &middle));
    }

    /// What released versions wrote: no checksums.
    const LEGACY: &str = "{\"term\":1,\"index\":1,\"command\":\"c1\"}\n\
                          {\"term\":1,\"index\":2,\"command\":\"c2\"}\n";

    #[test]
    fn a_log_without_checksums_opens_and_is_given_them() {
        let td = tempfile::tempdir().unwrap();
        assert_eq!(opened(td.path(), LEGACY.as_bytes()), [1, 2]);
        let now = fs::read_to_string(path(td.path())).unwrap();
        assert_eq!(now.matches(SUM_OPEN).count(), 2, "{now}");
        // From then on those records are protected too.
        assert!(refused(td.path(), now.replacen("c1", "c7", 1).as_bytes()));
        // A torn legacy tail.
        let torn = format!("{LEGACY}{{\"term\":1,\"index\":3,\"comm");
        assert_eq!(opened(td.path(), torn.as_bytes()), [1, 2]);
        // An earlier release, run again on this log, appends without them.
        let mixed = format!("{now}{{\"term\":1,\"index\":3,\"command\":\"c3\"}}\n");
        assert_eq!(opened(td.path(), mixed.as_bytes()), [1, 2, 3]);
        for bad in [
            "{\"term\":1,\"index\":1,\"command\":\"c1\",\"sun\":\"00\"}\n",
            "{\"term\":1,\"index\":1,\"command\":\"c1\",\"sum\":null}\n",
            "{\"term\":1,\"index\":1}\n",
        ] {
            assert!(refused(td.path(), bad.as_bytes()), "{bad}");
        }
    }

    /// An earlier release reads a line as a [`WalRecord`], skipping members it does not know.
    #[test]
    fn a_line_with_a_checksum_still_reads_as_a_record() {
        let td = tempfile::tempdir().unwrap();
        let log = three(td.path());
        for (i, line) in log.lines().enumerate() {
            let record: WalRecord<String> = serde_json::from_str(line).unwrap();
            assert_eq!(record.index, i as u64 + 1);
        }
    }
}
