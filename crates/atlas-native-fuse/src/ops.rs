// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Filesystem operations against one native filesystem, independent of the kernel interface:
//! every call returns a value or an errno. Attributes and name lookups are cached for a short
//! TTL, or with cache leases for as long as the cluster's lease on them lasts (a change by
//! another client recalls it first); writes are buffered per inode and sent on fsync, close, a
//! non-sequential write, or once a run reaches the flush size. Full runs are sent in the
//! background, several at once ([`crate::pipeline`]). Bytes a write call accepted that could
//! not be stored are dropped and reported to every handle ([`crate::handles`]).

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

use atlas_native::{
    checksum,
    engine::{Appended, Attr, DirEntry, FileLayout, FsStat, LayoutExtent, NewNode},
    BlockStore, ConditionalRename, ConditionalUnlink, NodeType, RdmaConfig, RdmaSnapshot,
    RemoteDevice, SetAttr, TlsIdentity,
};
use reqwest::Method;
use serde_json::json;

use crate::{
    appends::{Appends, Pending},
    cache::TtlCache,
    client::{encode, Body, Client, Error, Retry},
    direct_write::{DirectWriter, DirectWrites},
    handles::Handles,
    keepcache::{KeepCache, KeepCacheStats, Observed, Verdict},
    locks::{Conflict, Locks, Recall},
    pipeline::{Pipeline, SendRun},
    readahead::ReadAhead,
    writeback::{Dirty, WriteBack},
};

pub type Errno = i32;

/// Told the inode of every loss, to drop copies held outside this layer.
type LostHook = Box<dyn Fn(u64) + Send + Sync>;

/// How a write on an open handle reaches the cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteMode {
    /// Through write-back.
    Buffered,
    /// `O_DIRECT`: committed before the call returns.
    Direct,
    /// The kernel writing back dirty pages of a mapping, through any writable handle of the
    /// file: buffered, and never refused for an earlier loss, which would lose these bytes too.
    Mapped,
}

/// What to do when accepted bytes cannot be stored.
#[derive(Clone)]
struct Losses {
    handles: Arc<Handles>,
    attrs: Arc<Mutex<TtlCache<u64, Attr>>>,
    readahead: Arc<Mutex<ReadAhead>>,
    hook: Arc<OnceLock<LostHook>>,
    keep: Option<Arc<KeepCache>>,
}

impl Losses {
    /// Drops everything cached about a file after a send to it failed: caches here and,
    /// through the hook, the kernel's, which holds the bytes it was told were written.
    fn forget(&self, ino: u64) {
        if let Some(k) = &self.keep {
            k.changed(ino);
        }
        if let Ok(mut c) = self.attrs.lock() {
            c.remove(&ino);
        }
        if let Ok(mut r) = self.readahead.lock() {
            r.drop_file(ino);
        }
        self.drop_outside(ino);
    }

    /// Drops the copies of a file held outside this layer.
    fn drop_outside(&self, ino: u64) {
        if let Some(hook) = self.hook.get() {
            hook(ino);
        }
    }

    /// Accepted bytes (`(inode, offset, length)`) could not be stored: forgets what is
    /// cached, then makes the loss due to the file's handles. The bytes are not sent again
    /// (the client already retried what could be retried).
    fn record(&self, run: (u64, u64, usize), errno: Errno) {
        let (ino, offset, len) = run;
        self.forget(ino);
        self.handles.fail(ino, errno);
        // Again: an open that began since `forget` must not have missed the failure.
        if let Some(k) = &self.keep {
            k.changed(ino);
        }
        // Last: nothing the loss depends on comes after the log.
        if errno == libc::ENOENT {
            // The file was unlinked (from another mount) while its bytes were still buffered:
            // they have nowhere to go, and the file is gone anyway. Expected, not a fault.
            tracing::warn!(
                ino,
                offset,
                len,
                errno,
                "write-back dropped: the file was removed before its buffered bytes were stored"
            );
        } else {
            tracing::error!(
                ino,
                offset,
                len,
                errno,
                "write-back failed: accepted bytes were not stored"
            );
        }
    }

    /// Sending a run of `ino` panicked, so nothing says its bytes were stored. The loss is made
    /// due first, in case what drops the caches is what panicked.
    fn panicked(&self, ino: u64) {
        self.handles.fail(ino, libc::EIO);
        self.forget(ino);
    }
}

#[derive(Debug, Clone)]
pub struct OpsConfig {
    /// How long attributes and name lookups may be served from cache (also the kernel TTL).
    pub ttl: Duration,
    /// Write-back run size; 0 sends every write immediately. A multiple of the filesystem's
    /// extent size lets the cluster write the runs of a sequential stream concurrently.
    pub writeback_bytes: usize,
    /// Full runs sent at once in the background; 0 sends them in the write call.
    pub writeback_parallel: usize,
    /// Largest single read or write request sent to the cluster.
    pub max_io_bytes: usize,
    /// A read fetches at least this much (from the read offset) and serves following reads from
    /// it until the TTL expires, the file is opened again or written through this mount, or,
    /// with cache leases, its lease ends; 0 disables it.
    pub readahead_bytes: usize,
    /// Read file data straight from the data nodes instead of through the metadata leader.
    pub direct_reads: Option<DirectReads>,
    /// Lease of the session holding this mount's file locks; renewed every third of it.
    pub session_ttl: Duration,
    /// Blocking lock requests (`F_SETLKW`) allowed to wait at once; keep it below the kernel
    /// worker threads so waiters never block the unlock they wait for.
    pub lock_waiters: usize,
    /// Cache attributes and names under cache leases instead of for `ttl`: nothing cached is
    /// ever stale, and the kernel is given a zero TTL so every lookup reaches this cache.
    pub cache_leases: bool,
    /// Write whole extents straight to the data nodes ([`DirectWrites`]); the metadata leader
    /// only leases and commits. Everything it can't do goes through the leader as before.
    pub direct_writes: Option<DirectWrites>,
    /// Let a read-only open keep the file data the kernel cached for an earlier one when the
    /// cluster says the file has not changed ([`crate::keepcache`]). Costs one request per such
    /// open, and every data read waits for a read barrier.
    pub keep_cache: bool,
}

impl OpsConfig {
    /// Rejects contradictory settings. RDMA carries the data-node protocol in plaintext, so
    /// asking for it together with a TLS identity is an error rather than a silent downgrade of
    /// the encryption the operator configured.
    pub fn validate(&self) -> Result<(), String> {
        let clash = |what: &str| {
            Err(format!(
                "{what}: RDMA is plaintext and cannot be combined with TLS to the data nodes \
                 (drop the client certificate, or drop --rdma)"
            ))
        };
        if let Some(d) = &self.direct_reads {
            if d.rdma.is_some() && d.identity.is_some() {
                return clash("direct reads");
            }
        }
        if let Some(d) = &self.direct_writes {
            if d.rdma.is_some() && d.identity.is_some() {
                return clash("direct writes");
            }
        }
        Ok(())
    }

    /// RDMA counters of the direct-read or direct-write configuration, if either uses RDMA.
    pub fn rdma_stats(&self) -> Option<RdmaSnapshot> {
        let r = self.direct_reads.as_ref().and_then(|d| d.rdma.as_ref());
        let w = self.direct_writes.as_ref().and_then(|d| d.rdma.as_ref());
        r.or(w).map(|c| c.stats.snapshot())
    }
}

/// The settings behind a client's `--rdma` flag (`None` without it), or why they cannot be
/// had. `direct` is whether direct reads or writes are on, `tls_identity` whether the
/// data-node connections would use TLS. Pure apart from asking whether this build carries the
/// verbs transport, so the refusals are tested on any OS.
pub fn rdma_config(
    rdma: bool,
    direct: bool,
    tls_identity: bool,
    gid_index: u32,
) -> Result<Option<RdmaConfig>, String> {
    if !rdma {
        return Ok(None);
    }
    if !direct {
        return Err("--rdma only applies with --direct-reads and/or --direct-writes".into());
    }
    if tls_identity {
        return Err(
            "--rdma cannot be combined with a client certificate for the data nodes (a CA file \
             and an identity file): RDMA is plaintext, so it would silently drop the TLS to the \
             data nodes"
                .into(),
        );
    }
    let transport = atlas_native::rdma_link::verbs_transport().ok_or(
        "--rdma needs a build with `--features rdma` on Linux (libibverbs); this build has none",
    )?;
    // Memlock warnings and ENOMEM explanations reach the log once each.
    let cfg = RdmaConfig::new(transport, gid_index)
        .with_diagnostic_sink(|m| tracing::warn!(target: "atlas_native_fuse::rdma", "{m}"));
    cfg.warn_if_memlock_low();
    Ok(Some(cfg))
}

impl Default for OpsConfig {
    fn default() -> Self {
        Self {
            ttl: Duration::from_secs(1),
            writeback_bytes: 4 << 20,
            writeback_parallel: 4,
            max_io_bytes: 8 << 20,
            readahead_bytes: 4 << 20,
            direct_reads: None,
            session_ttl: Duration::from_secs(15),
            lock_waiters: 3,
            cache_leases: false,
            direct_writes: None,
            keep_cache: false,
        }
    }
}

/// Direct reads: the leader only returns where a range's extents live (`/layout`); the client
/// fetches every extent from a replica's data node itself, in parallel, and verifies its
/// SHA-256. Any failure (unreachable node, checksum mismatch, a layout made stale by a
/// concurrent write) falls back to reading through the leader.
#[derive(Debug, Clone)]
pub struct DirectReads {
    /// Client identity for data nodes that require mutual TLS; plaintext otherwise.
    pub identity: Option<Arc<TlsIdentity>>,
    pub timeout: Duration,
    /// Try full copies on this data-node host first (the host this client runs on).
    pub prefer_host: Option<String>,
    /// Use RDMA to the data nodes, each new connection falling back to TCP if RDMA fails.
    /// Refused together with `identity`: RDMA is plaintext (see [`OpsConfig::validate`]).
    pub rdma: Option<RdmaConfig>,
}

/// Extents a direct read fetches concurrently.
const DIRECT_PARALLELISM: usize = 8;

pub struct Ops {
    client: Arc<Client>,
    /// `<fs>` or `<fs>@<snapshot>` (read-only).
    fs: String,
    pub cfg: OpsConfig,
    attrs: Arc<Mutex<TtlCache<u64, Attr>>>,
    names: Arc<Mutex<TtlCache<(u64, String), u64>>>,
    /// When each inode's cached attributes were last made stale (a lease recall, or an open):
    /// a reply to a request sent before that is not cached.
    recalled: Arc<Mutex<HashMap<u64, Instant>>>,
    dirty: Mutex<WriteBack>,
    appends: Appends,
    /// Set by [`Self::end_write_back`], and read under the `dirty` lock.
    write_through: AtomicBool,
    /// Sends full runs in the background (with `writeback_parallel` > 0).
    pipeline: Option<Pipeline>,
    readahead: Arc<Mutex<ReadAhead>>,
    /// Where each inode's last read ended: only a read that continues there reads ahead.
    last_read_end: Mutex<TtlCache<u64, u64>>,
    /// Open handles in this mount and the losses still to be reported to them.
    handles: Arc<Handles>,
    losses: Losses,
    /// Files unlinked while open here: renamed to a hidden name in their directory and removed
    /// on last close, so open handles keep working (as libfuse does without `hard_remove`).
    hidden: Mutex<HashMap<u64, (u64, String)>>,
    /// Data-node clients for direct reads, by `(node id, endpoint, device)`.
    data_nodes: Mutex<HashMap<(String, String, usize), Arc<RemoteDevice>>>,
    direct_fallbacks: std::sync::atomic::AtomicU64,
    /// Whole-extent writes straight to the data nodes, when enabled.
    direct_writer: Option<Arc<DirectWriter>>,
    locks: Arc<Locks>,
    /// Which opens may keep the kernel's cache, with `keep_cache`.
    keep: Option<Arc<KeepCache>>,
}

/// Extended attribute of the mount's root that reads its keep-cache counters (JSON), with
/// `keep_cache`. Answered by the mount, not stored, and not listed.
pub const KEEP_CACHE_XATTR: &str = "user.atlas.keep_cache";

/// What [`Ops::rename_if`] came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Renamed {
    /// The cluster says the rename is applied.
    Done,
    /// An attempt's answer was lost and a later one found no source: the earlier one took
    /// effect and the destination changed again since, or something else took the source.
    SourceGone,
}

/// Prefix of the names open-but-unlinked files are parked under; hidden from listings.
pub const HIDDEN_PREFIX: &str = ".atlas_hidden_";

/// Marks `inos` as changed now, then drops their cached attributes. In this order, so that a
/// reply to an earlier request either is removed here or sees the mark and is not cached.
fn mark_stale(
    recalled: &Mutex<HashMap<u64, Instant>>,
    attrs: &Mutex<TtlCache<u64, Attr>>,
    inos: &[u64],
) {
    let now = Instant::now();
    if let Ok(mut r) = recalled.lock() {
        if r.len() >= 65_536 {
            r.retain(|_, at| now.duration_since(*at) < Duration::from_secs(60));
        }
        r.extend(inos.iter().map(|i| (*i, now)));
    }
    if let Ok(mut a) = attrs.lock() {
        for i in inos {
            a.remove(i);
        }
    }
}

fn errno(e: Error) -> Errno {
    tracing::debug!(error = %e, "native fs call failed");
    e.errno()
}

fn decode<T: serde::de::DeserializeOwned>(v: serde_json::Value) -> Result<T, Errno> {
    serde_json::from_value(v).map_err(|e| {
        tracing::warn!(error = %e, "undecodable response");
        libc::EIO
    })
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn check_name(name: &str) -> Result<(), Errno> {
    if name.len() > atlas_native::namespace::MAX_NAME_BYTES {
        return Err(libc::ENAMETOOLONG);
    }
    Ok(())
}

impl Ops {
    pub fn new(client: Client, fs: impl Into<String>, cfg: OpsConfig) -> Self {
        let client = Arc::new(client);
        let fs = fs.into();
        // Under cache leases only leased replies are cached.
        let ttl = if cfg.cache_leases {
            Duration::ZERO
        } else {
            cfg.ttl
        };
        let attrs = Arc::new(Mutex::new(TtlCache::new(ttl)));
        let names = Arc::new(Mutex::new(TtlCache::new(ttl)));
        let recalled = Arc::new(Mutex::new(HashMap::new()));
        let readahead = Arc::new(Mutex::new(ReadAhead::new(cfg.ttl, cfg.readahead_bytes)));
        let recall: Option<Recall> = cfg.cache_leases.then(|| {
            let (attrs, names, recalled) = (attrs.clone(), names.clone(), recalled.clone());
            let readahead = readahead.clone();
            Arc::new(move |inos: &[u64]| {
                mark_stale(&recalled, &attrs, inos);
                if let Ok(mut n) = names.lock() {
                    n.retain(|(parent, _), _| !inos.contains(parent));
                }
                // The data too: the writer waits for this before its change commits.
                if let Ok(mut r) = readahead.lock() {
                    inos.iter().for_each(|i| r.drop_file(*i));
                }
            }) as Recall
        });
        let locks = Arc::new(Locks::new(
            client.clone(),
            &fs,
            cfg.session_ttl,
            cfg.lock_waiters,
            recall,
        ));
        let direct_writer = cfg
            .direct_writes
            .clone()
            .filter(|_| !fs.contains('@'))
            .map(|d| Arc::new(DirectWriter::new(client.clone(), &fs, d, locks.clone())));
        let handles = Arc::new(Handles::default());
        let keep = cfg.keep_cache.then(|| Arc::new(KeepCache::default()));
        let losses = Losses {
            handles: handles.clone(),
            attrs: attrs.clone(),
            readahead: readahead.clone(),
            hook: Arc::default(),
            keep: keep.clone(),
        };
        let pipeline = (cfg.writeback_parallel > 0 && cfg.writeback_bytes > 0).then(|| {
            let send: SendRun = {
                let (client, fs, locks, attrs) =
                    (client.clone(), fs.clone(), locks.clone(), attrs.clone());
                let (dw, losses) = (direct_writer.clone(), losses.clone());
                let max_io = cfg.max_io_bytes;
                Arc::new(move |run: &Dirty| {
                    let result =
                        send_run(&client, &fs, &locks, max_io, run, dw.as_deref()).map(drop);
                    // Runs finish out of order, so no reply's attributes are known current.
                    if let Ok(mut c) = attrs.lock() {
                        c.remove(&run.ino);
                    }
                    if let Err(e) = result {
                        losses.record((run.ino, run.offset, run.data.len()), e);
                    }
                })
            };
            let panicked: SendRun = {
                let losses = losses.clone();
                Arc::new(move |run: &Dirty| losses.panicked(run.ino))
            };
            Pipeline::new(cfg.writeback_parallel, send, panicked)
        });
        Self {
            keep,
            locks,
            pipeline,
            client,
            fs,
            attrs,
            names,
            recalled,
            dirty: Mutex::new(WriteBack::new(cfg.writeback_bytes)),
            appends: Appends::new(uuid::Uuid::new_v4().to_string()),
            write_through: AtomicBool::new(false),
            readahead,
            last_read_end: Mutex::new(TtlCache::new(Duration::from_secs(10))),
            handles,
            losses,
            hidden: Mutex::new(HashMap::new()),
            data_nodes: Mutex::new(HashMap::new()),
            direct_fallbacks: std::sync::atomic::AtomicU64::new(0),
            direct_writer,
            cfg,
        }
    }

    /// Runs of whole extents written straight to the data nodes, and runs that fell back to the
    /// leader after a direct attempt failed (both 0 unless direct writes are enabled).
    pub fn direct_write_counts(&self) -> (u64, u64) {
        self.direct_writer.as_ref().map_or((0, 0), |d| {
            (
                d.direct.load(std::sync::atomic::Ordering::Relaxed),
                d.fallbacks.load(std::sync::atomic::Ordering::Relaxed),
            )
        })
    }

    /// Direct reads that fell back to reading through the leader.
    pub fn direct_fallbacks(&self) -> u64 {
        self.direct_fallbacks
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// `F_GETLK`. A snapshot mount has no writers, so nothing ever conflicts there.
    pub fn getlk(
        &self,
        ino: u64,
        owner: u64,
        start: u64,
        end: u64,
        typ: i32,
    ) -> Result<Option<Conflict>, Errno> {
        if self.read_only() {
            return Ok(None);
        }
        self.locks.getlk(ino, owner, start, end, typ)
    }

    /// `F_SETLK`/`F_SETLKW` (`wait`), seen by every mount of the filesystem.
    #[allow(clippy::too_many_arguments)]
    pub fn setlk(
        &self,
        ino: u64,
        owner: u64,
        start: u64,
        end: u64,
        typ: i32,
        pid: u32,
        wait: bool,
    ) -> Result<(), Errno> {
        if self.read_only() {
            return Ok(());
        }
        self.locks.setlk(ino, owner, start, end, typ, pid, wait)
    }

    /// Drops the owner's locks on `ino`: POSIX locks go on any close by their process.
    pub fn release_locks(&self, ino: u64, owner: u64) -> Result<(), Errno> {
        self.locks.release(ino, owner)
    }

    /// Closes the lock session at unmount, releasing every lock this mount holds.
    pub fn close_session(&self) {
        self.locks.close();
    }

    /// The lock session's id, once this mount took a lock.
    pub fn lock_session(&self) -> Option<String> {
        self.locks.session_id()
    }

    /// Times the lock session expired under this mount (its locks were lost).
    pub fn lock_sessions_lost(&self) -> usize {
        self.locks.sessions_lost()
    }

    /// The mounted filesystem: `<fs>` or `<fs>@<snapshot>`.
    pub fn fs(&self) -> &str {
        &self.fs
    }

    pub fn read_only(&self) -> bool {
        self.fs.contains('@')
    }

    /// The TTL the kernel may cache attributes and names for.
    pub fn kernel_ttl(&self) -> Duration {
        if self.cfg.cache_leases {
            Duration::ZERO
        } else {
            self.cfg.ttl
        }
    }

    /// How long the kernel may keep a reply about `ino`, and for a lookup about the name `entry`:
    /// no longer than this mount still keeps it itself. A reply served from this mount's cache
    /// and given a whole TTL again would let the two caches add up to twice the TTL.
    pub fn reply_ttl(&self, ino: u64, entry: Option<(u64, &str)>) -> Duration {
        let attrs = self.attrs.lock().ok().and_then(|mut c| c.expiry(&ino));
        let mut until = attrs;
        if let Some((parent, name)) = entry {
            let key = (parent, name.to_string());
            let named = self.names.lock().ok().and_then(|mut n| n.expiry(&key));
            until = until.zip(named).map(|(a, n)| a.min(n));
        }
        until.map_or(Duration::ZERO, |u| {
            u.saturating_duration_since(Instant::now())
                .min(self.kernel_ttl())
        })
    }

    fn path(&self, rest: &str) -> String {
        fs_path(&self.fs, &self.locks, rest)
    }

    /// Whether to ask for cache leases: enabled, writable, and the session is open.
    fn leasing(&self) -> bool {
        self.cfg.cache_leases && !self.read_only() && self.locks.session().is_ok()
    }

    /// Caches until `until` the attributes a request sent at `sent` returned, unless the inode
    /// was recalled or marked stale since.
    fn cache_unless_stale(&self, a: Attr, sent: Instant, until: Instant) {
        // Checked under the cache's lock: a mark is made first and then this lock taken to
        // remove the entry, so it cannot slip between the check and the insert.
        if let Ok(mut c) = self.attrs.lock() {
            if self.unrecalled(a.ino, sent) {
                c.put_until(a.ino, a, until);
            }
        }
    }

    /// GET `rest` asking for a cache lease: the attributes, when the request was sent, and
    /// until when the lease lasts (if one was granted).
    fn leased_get(&self, rest: &str) -> Result<(Attr, Instant, Option<Instant>), Errno> {
        let sep = if rest.contains('?') { '&' } else { '?' };
        let rest = format!("{rest}{sep}lease=1");
        let mut reopened = false;
        let (v, sent) = loop {
            let session = self.locks.session_id();
            let sent = Instant::now();
            let path = self.path(&rest);
            match self
                .client
                .json(Method::GET, &path, Body::Empty, Retry::Idempotent)
            {
                Ok(v) => break (v, sent),
                // The session ran out (this mount was cut off, or the cluster was without a
                // leader to renew it with) before the renewal noticed: reading needs none of
                // what it held, so ask again under a new one.
                Err(Error::Api { ref code, .. }) if code == "no_session" && !reopened => {
                    reopened = true;
                    if let Some(s) = session {
                        self.locks.expired(&s);
                    }
                    self.locks.session()?;
                }
                Err(e) => return Err(errno(e)),
            }
        };
        // Counted from the send, with a margin for clock rate differences.
        let until = v["lease_ms"]
            .as_u64()
            .map(|ms| sent + Duration::from_millis(ms) * 9 / 10);
        Ok((decode(v)?, sent, until))
    }

    /// Whether `ino`'s lease was not recalled since `sent`: a reply to a request sent before a
    /// recall may predate the change the recall was for.
    fn unrecalled(&self, ino: u64, sent: Instant) -> bool {
        self.recalled
            .lock()
            .is_ok_and(|r| r.get(&ino).is_none_or(|at| *at < sent))
    }

    fn call(
        &self,
        method: Method,
        rest: &str,
        body: Body<'_>,
        retry: Retry,
    ) -> Result<serde_json::Value, Errno> {
        self.client
            .json(method, &self.path(rest), body, retry)
            .map_err(errno)
    }

    fn void(&self, method: Method, rest: &str, body: Body<'_>, retry: Retry) -> Result<(), Errno> {
        self.client
            .request(method, &self.path(rest), body, retry)
            .map(drop)
            .map_err(errno)
    }

    /// Caches `a` and returns it with any buffered bytes counted in its size.
    fn remember(&self, a: Attr) -> Attr {
        if let Ok(mut c) = self.attrs.lock() {
            c.put(a.ino, a.clone());
        }
        self.adjust(a)
    }

    /// [`Self::remember`] for the reply to a read sent at `sent`: not cached if the inode was
    /// marked stale meanwhile.
    fn remember_reply(&self, a: Attr, sent: Instant) -> Attr {
        self.cache_unless_stale(a.clone(), sent, sent + self.kernel_ttl());
        self.adjust(a)
    }

    /// `a` with this mount's buffered bytes and parked unlinks applied. Every attribute handed
    /// out passes here, so no read-ahead window is left that ends short of a size given out.
    fn adjust(&self, mut a: Attr) -> Attr {
        if let Ok(mut r) = self.readahead.lock() {
            r.file_size(a.ino, a.size);
        }
        if let Some(end) = self.dirty.lock().ok().and_then(|d| d.end(a.ino)) {
            a.size = a.size.max(end);
        }
        if let Some(end) = self.appends.end(a.ino) {
            a.size = a.size.max(end);
        }
        if let Some(end) = self.pipeline.as_ref().and_then(|p| p.end(a.ino)) {
            a.size = a.size.max(end);
        }
        if self.hidden.lock().is_ok_and(|h| h.contains_key(&a.ino)) {
            a.nlink = a.nlink.saturating_sub(1);
        }
        a
    }

    /// Opens a handle on `ino` (`writable` unless opened read-only), for
    /// [`Self::handle_write`], [`Self::fsync`], [`Self::close`] and [`Self::release`].
    pub fn open(&self, ino: u64, writable: bool) -> Result<u64, Errno> {
        let handle = self.handles.open(ino, writable)?;
        // Close-to-open: another mount may have changed the file since the window was read,
        // and since the attributes were.
        self.drop_readahead(ino);
        if self.revalidates_on_open() {
            self.mark_stale(&[ino]);
        }
        Ok(handle)
    }

    /// Whether an open has to make the attributes be read again: they are otherwise cached for
    /// a TTL, here and in the kernel, which would cut a file another mount has grown at its old
    /// size. Cache leases keep them current without that, and a snapshot never changes.
    pub fn revalidates_on_open(&self) -> bool {
        !self.read_only() && !self.kernel_ttl().is_zero()
    }

    /// Drops the cached attributes of `inos` and keeps replies to requests already sent from
    /// putting them back.
    fn mark_stale(&self, inos: &[u64]) {
        mark_stale(&self.recalled, &self.attrs, inos);
    }

    /// Whether the open that made `handle`, read-only and through the page cache, may keep the
    /// data the kernel already caches for the file. Always false without `keep_cache`; any doubt
    /// (the cluster does not answer, a loss is unreported) is false too.
    pub fn open_keeps_cache(&self, handle: u64) -> bool {
        let Some(keep) = &self.keep else {
            return false;
        };
        let Ok(ino) = self.handles.ino(handle) else {
            return false;
        };
        let mark = keep.begin(ino);
        let observed = if self.handles.unsynced(ino).is_err() {
            Observed::LostWrites
        } else {
            self.content_tag(ino)
        };
        let verdict = keep.decide(ino, handle, mark, observed);
        tracing::debug!(ino, ?verdict, "open");
        let kept = verdict == Verdict::Kept;
        if !kept {
            // The kernel is about to refill: not from data read before this open. After
            // `decide`, so a read in flight cannot store its window afterwards.
            self.drop_readahead(ino);
        }
        kept
    }

    /// The cluster's content tag of `ino` as of now, from any replica after a read barrier: a
    /// follower behind, or a leader that has been replaced without knowing, cannot answer with
    /// an older one. Not retried: without it the open only drops its cache.
    fn content_tag(&self, ino: u64) -> Observed {
        let path = self.path(&format!("/inodes/{ino}/content-tag?barrier=1"));
        match self.client.json_once(Method::GET, &path) {
            Ok(v) => match v["tag"].as_str() {
                Some(t) => Observed::Tag(t.to_string()),
                None => Observed::Uncacheable,
            },
            Err(e) => {
                tracing::debug!(ino, error = %e, "no content tag");
                Observed::Unavailable
            }
        }
    }

    /// A request arrived on `handle`: its open has returned to the kernel.
    pub fn confirm_open(&self, handle: u64) {
        if let Some(keep) = &self.keep {
            keep.confirm(handle);
        }
    }

    /// Opens that kept or dropped the kernel's cache, with `keep_cache`.
    pub fn keep_cache_stats(&self) -> Option<KeepCacheStats> {
        self.keep.as_ref().map(|k| k.stats())
    }

    /// This mount is changing the data of `ino`.
    fn local_change(&self, ino: u64) {
        if let Some(keep) = &self.keep {
            keep.changed(ino);
        }
    }

    /// `fsync`/`fdatasync` of a handle: sends the file's buffered writes, waits for them, and
    /// reports a loss this handle has not been told of by an earlier fsync.
    pub fn fsync(&self, handle: u64) -> Result<(), Errno> {
        self.confirm_open(handle);
        // Read before waiting, so overlapping calls on one handle report the same loss.
        let (ino, from) = self.handles.sync_from(handle)?;
        self.drain(ino)?;
        self.handles.report_sync(ino, from, Some(handle))
    }

    /// The close of one descriptor of a handle (FUSE `flush`): sends and waits like
    /// [`Self::fsync`] and, if the handle can write, reports a loss since it was opened that
    /// its fsync has not. The report stays due to a later fsync.
    pub fn close(&self, handle: u64) -> Result<(), Errno> {
        self.confirm_open(handle);
        self.drain(self.handles.ino(handle)?)?;
        self.handles.report_close(handle)
    }

    /// Drops a handle once its last descriptor and mapping are gone. Sends buffered writes
    /// (a loss here stays due to later openers, as the kernel ignores this call's result)
    /// and, on the file's last handle, removes it if it was unlinked while open.
    pub fn release(&self, handle: u64) -> Result<(), Errno> {
        // Not a confirmation: the kernel releases an open it failed to finish, too.
        if let Some(keep) = &self.keep {
            keep.forget_handle(handle);
        }
        let ino = self.handles.ino(handle)?;
        let sent = self.drain_checked(ino);
        if self.handles.release(handle)? {
            let parked = self.hidden.lock().ok().and_then(|mut h| h.remove(&ino));
            if let Some((parent, name)) = parked {
                self.forget_attr(ino);
                self.remove_entry(parent, &name)?;
            }
        }
        sent
    }

    /// Calls `hook` with the inode of every loss from now on, so copies of the lost bytes
    /// outside this layer (the kernel's page cache) can be dropped, and of every append that
    /// went elsewhere than the kernel put it. It must not block. Only the first hook is kept.
    pub fn on_lost_writes(&self, hook: impl Fn(u64) + Send + Sync + 'static) {
        let _ = self.losses.hook.set(Box::new(hook));
    }

    fn remove_entry(&self, parent: u64, name: &str) -> Result<(), Errno> {
        self.void(
            Method::POST,
            &format!("/inodes/{parent}/unlink"),
            Body::Json(json!({ "name": name })),
            Retry::Remove,
        )
    }

    fn forget_attr(&self, ino: u64) {
        if let Ok(mut c) = self.attrs.lock() {
            c.remove(&ino);
        }
    }

    pub fn getattr(&self, ino: u64) -> Result<Attr, Errno> {
        if let Some(a) = self.attrs.lock().ok().and_then(|mut c| c.get(&ino)) {
            return Ok(self.adjust(a));
        }
        if self.leasing() {
            let (a, sent, until) = self.leased_get(&format!("/inodes/{ino}"))?;
            if let Some(until) = until {
                self.cache_unless_stale(a.clone(), sent, until);
            }
            return Ok(self.adjust(a));
        }
        let sent = Instant::now();
        let a = decode(self.call(
            Method::GET,
            &format!("/inodes/{ino}"),
            Body::Empty,
            Retry::Idempotent,
        )?)?;
        Ok(self.remember_reply(a, sent))
    }

    pub fn lookup(&self, parent: u64, name: &str) -> Result<Attr, Errno> {
        check_name(name)?;
        let key = (parent, name.to_string());
        if let Some(ino) = self.names.lock().ok().and_then(|mut n| n.get(&key)) {
            if let Ok(a) = self.getattr(ino) {
                return Ok(a);
            }
        }
        let rest = format!("/inodes/{parent}/lookup?name={}", encode(name));
        if self.leasing() {
            // One lease covers the name (the directory's), one the child's attributes.
            let (a, sent, until) = self.leased_get(&rest)?;
            if let Some(until) = until {
                if let Ok(mut n) = self.names.lock() {
                    if self.unrecalled(parent, sent) {
                        n.put_until(key, a.ino, until);
                    }
                }
                self.cache_unless_stale(a.clone(), sent, until);
            }
            return Ok(self.adjust(a));
        }
        let sent = Instant::now();
        let a: Attr = decode(self.call(Method::GET, &rest, Body::Empty, Retry::Idempotent)?)?;
        if let Ok(mut n) = self.names.lock() {
            n.put(key, a.ino);
        }
        Ok(self.remember_reply(a, sent))
    }

    /// `.` (the directory) or `..` (its parent) of directory `dir`, which the kernel looks up
    /// to turn a file handle back into an inode (NFS re-export). Not cached: a rename moves `..`.
    pub fn lookup_dot(&self, dir: u64, name: &str) -> Result<Attr, Errno> {
        let rest = format!("/inodes/{dir}/lookup?name={}", encode(name));
        let a: Attr = decode(self.call(Method::GET, &rest, Body::Empty, Retry::Idempotent)?)?;
        self.getattr(a.ino)
    }

    /// Every visible entry of a directory.
    pub fn readdir(&self, ino: u64) -> Result<Vec<DirEntry>, Errno> {
        let mut all = Vec::new();
        let mut after = None;
        loop {
            let (entries, next) = self.readdir_page(ino, after.as_deref(), crate::dirs::PAGE)?;
            all.extend(entries);
            match next {
                Some(n) => after = Some(n),
                None => return Ok(all),
            }
        }
    }

    /// Up to `limit` entries named after `after`: the visible ones, and the name to continue
    /// after (`None` once the directory is done).
    pub fn readdir_page(
        &self,
        ino: u64,
        after: Option<&str>,
        limit: usize,
    ) -> Result<crate::dirs::Page, Errno> {
        let mut rest = format!("/inodes/{ino}/entries?limit={limit}");
        if let Some(a) = after {
            rest.push_str(&format!("&after={}", encode(a)));
        }
        let v = self.call(Method::GET, &rest, Body::Empty, Retry::Idempotent)?;
        let mut entries: Vec<DirEntry> = decode(v["entries"].clone())?;
        let next = match entries.last() {
            Some(e) if entries.len() >= limit => Some(e.name.clone()),
            _ => None,
        };
        entries.retain(|e| !e.name.starts_with(HIDDEN_PREFIX));
        Ok((entries, next))
    }

    pub fn readlink(&self, ino: u64) -> Result<String, Errno> {
        let v = self.call(
            Method::GET,
            &format!("/inodes/{ino}/target"),
            Body::Empty,
            Retry::Idempotent,
        )?;
        v["target"].as_str().map(str::to_string).ok_or(libc::EIO)
    }

    pub fn listxattr(&self, ino: u64) -> Result<Vec<String>, Errno> {
        let v = self.call(
            Method::GET,
            &format!("/inodes/{ino}/xattrs"),
            Body::Empty,
            Retry::Idempotent,
        )?;
        serde_json::from_value(v["names"].clone()).map_err(|_| libc::EIO)
    }

    pub fn getxattr(&self, ino: u64, name: &str) -> Result<Vec<u8>, Errno> {
        if ino == atlas_native::ROOT_INO && name == KEEP_CACHE_XATTR {
            if let Some(stats) = self.keep_cache_stats() {
                return serde_json::to_vec(&stats).map_err(|_| libc::EIO);
            }
        }
        self.client
            .request(
                Method::GET,
                &self.path(&format!("/inodes/{ino}/xattrs/{}", encode(name))),
                Body::Empty,
                Retry::Idempotent,
            )
            .map_err(errno)
    }

    /// `create`/`replace` follow `XATTR_CREATE`/`XATTR_REPLACE`.
    pub fn setxattr(
        &self,
        ino: u64,
        name: &str,
        value: &[u8],
        create: bool,
        replace: bool,
    ) -> Result<(), Errno> {
        let mode = match (create, replace) {
            (true, true) => return Err(libc::EINVAL),
            (true, false) => "create",
            (false, true) => "replace",
            (false, false) => "set",
        };
        self.forget_attr(ino);
        self.void(
            Method::PUT,
            &format!("/inodes/{ino}/xattrs/{}?mode={mode}", encode(name)),
            Body::Bytes(value),
            Retry::Idempotent,
        )
    }

    pub fn removexattr(&self, ino: u64, name: &str) -> Result<(), Errno> {
        self.forget_attr(ino);
        self.void(
            Method::DELETE,
            &format!("/inodes/{ino}/xattrs/{}", encode(name)),
            Body::Empty,
            Retry::Remove,
        )
    }

    pub fn statfs(&self) -> Result<FsStat, Errno> {
        decode(self.call(Method::GET, "/statfs", Body::Empty, Retry::Idempotent)?)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn mknode(
        &self,
        parent: u64,
        name: &str,
        kind: NodeType,
        target: Option<String>,
        mode: u32,
        uid: u32,
        gid: u32,
    ) -> Result<Attr, Errno> {
        self.create(
            parent,
            NewNode {
                name: name.into(),
                op_id: String::new(),
                kind,
                target,
                rdev: 0,
                mode,
                create_mode: None,
                uid,
                gid,
            },
        )
    }

    /// Creates `node` in `parent` under a fresh op id: a retry of this request is recognised,
    /// a later create of the same name is EEXIST.
    pub fn create(&self, parent: u64, mut node: NewNode) -> Result<Attr, Errno> {
        check_name(&node.name)?;
        node.op_id = uuid::Uuid::new_v4().to_string();
        let name = node.name.clone();
        let body = serde_json::to_value(&node).map_err(|_| libc::EINVAL)?;
        let a: Attr = decode(self.call(
            Method::POST,
            &format!("/inodes/{parent}/entries"),
            Body::Json(body),
            Retry::Idempotent,
        )?)?;
        self.forget_attr(parent);
        if let Ok(mut n) = self.names.lock() {
            n.put((parent, name), a.ino);
        }
        Ok(self.remember(a))
    }

    /// `open(O_CREAT)` of a regular file: creates it and opens a handle. Without `O_EXCL` a file
    /// that appeared between the kernel's lookup and this create (another mount, or another
    /// process, made it first) is opened instead of failing with EEXIST, as POSIX requires;
    /// `O_TRUNC` then empties it. With `O_EXCL` the loser of the race still gets EEXIST.
    pub fn create_open(
        &self,
        parent: u64,
        node: NewNode,
        flags: i32,
        writable: bool,
    ) -> Result<(u64, Attr), Errno> {
        // A name that is deleted again between our create and our lookup is retried a few times.
        for _ in 0..4 {
            match self.create(parent, node.clone()) {
                Ok(a) => return Ok((self.open(a.ino, writable)?, a)),
                Err(e) if e == libc::EEXIST && flags & libc::O_EXCL == 0 => {
                    let existing = match self.lookup(parent, &node.name) {
                        Ok(a) => a,
                        Err(e) if e == libc::ENOENT => continue,
                        Err(e) => return Err(e),
                    };
                    match existing.kind {
                        NodeType::File => {}
                        NodeType::Dir => return Err(libc::EISDIR),
                        _ => return Err(libc::EEXIST),
                    }
                    let h = self.open(existing.ino, writable)?;
                    if flags & libc::O_TRUNC != 0 {
                        let cut = SetAttr {
                            size: Some(0),
                            ..SetAttr::default()
                        };
                        if let Err(e) = self.setattr(existing.ino, cut) {
                            let _ = self.release(h);
                            return Err(e);
                        }
                    }
                    let a = self.getattr(existing.ino).unwrap_or(existing);
                    return Ok((h, a));
                }
                Err(e) => return Err(e),
            }
        }
        Err(libc::EEXIST)
    }

    pub fn link(&self, ino: u64, parent: u64, name: &str) -> Result<Attr, Errno> {
        check_name(name)?;
        let a: Attr = decode(self.call(
            Method::POST,
            &format!("/inodes/{ino}/links"),
            Body::Json(json!({ "parent": parent, "name": name })),
            // Linking the same inode under the same name again is a no-op on the server.
            Retry::Idempotent,
        )?)?;
        self.forget_attr(parent);
        Ok(self.remember(a))
    }

    fn drop_name(&self, parent: u64, name: &str) {
        let ino = self
            .names
            .lock()
            .ok()
            .and_then(|mut n| n.remove(&(parent, name.to_string())));
        self.forget_attr(parent);
        if let Some(ino) = ino {
            self.forget_attr(ino);
        }
    }

    pub fn unlink(&self, parent: u64, name: &str) -> Result<(), Errno> {
        if let Ok(a) = self.lookup(parent, name) {
            let open = self.handles.is_open(a.ino);
            if open && a.nlink == 1 && a.kind != NodeType::Dir {
                let parked = format!(
                    "{HIDDEN_PREFIX}{}_{}",
                    a.ino,
                    &uuid::Uuid::new_v4().simple().to_string()[..8]
                );
                self.rename(parent, name, parent, &parked)?;
                if let Ok(mut h) = self.hidden.lock() {
                    h.insert(a.ino, (parent, parked));
                }
                return Ok(());
            }
            // Buffered bytes must not land on an inode that is about to disappear.
            self.drain(a.ino)?;
        }
        self.drop_name(parent, name);
        self.remove_entry(parent, name)
    }

    pub fn rmdir(&self, parent: u64, name: &str) -> Result<(), Errno> {
        self.drop_name(parent, name);
        self.void(
            Method::POST,
            &format!("/inodes/{parent}/rmdir"),
            Body::Json(json!({ "name": name })),
            Retry::Remove,
        )
    }

    pub fn rename(
        &self,
        parent: u64,
        name: &str,
        new_parent: u64,
        new_name: &str,
    ) -> Result<(), Errno> {
        check_name(new_name)?;
        self.drop_name(parent, name);
        self.drop_name(new_parent, new_name);
        // Both inodes' ctime and link counts may change; re-fetch every attribute.
        if let Ok(mut c) = self.attrs.lock() {
            c.clear();
        }
        self.void(
            Method::POST,
            "/rename",
            Body::Json(json!({
                "parent": parent,
                "name": name,
                "new_parent": new_parent,
                "new_name": new_name,
            })),
            Retry::Remove,
        )
    }

    /// [`Self::rename`] applied only if `r`'s conditions hold when it takes effect (`r.fs` and
    /// `r.now_ns` are the server's to set). `ECANCELED`: the destination is not as expected;
    /// `EAGAIN`: it is retention-locked; `ENOENT`: the source is gone; `EOPNOTSUPP`: the
    /// cluster can't yet tell that every metadata node supports it; `ENOSYS`: the leader
    /// predates it. In every error case nothing changed. [`Renamed::SourceGone`] is not an
    /// error of that kind: an earlier attempt may have taken effect.
    pub fn rename_if(&self, r: &ConditionalRename) -> Result<Renamed, Errno> {
        check_name(&r.new_name)?;
        self.forget_entry(r.parent, &r.name);
        self.forget_entry(r.new_parent, &r.new_name);
        if let Ok(mut c) = self.attrs.lock() {
            c.clear();
        }
        let body = serde_json::to_value(r).map_err(|_| libc::EINVAL)?;
        // Not `Retry::Remove`: the server recognises its own repeat only while the destination
        // still holds the inode, and past that only the caller knows who else uses the source.
        let mut ambiguous = false;
        match self.client.request_noting(
            Method::POST,
            &self.path("/rename-if"),
            Body::Json(body),
            Retry::Idempotent,
            &mut ambiguous,
        ) {
            Ok(_) => Ok(Renamed::Done),
            Err(Error::Api {
                status: 404, code, ..
            }) if code.is_empty() => Err(libc::ENOSYS),
            Err(e) if ambiguous && e.is_not_found() => Ok(Renamed::SourceGone),
            Err(e) => Err(errno(e)),
        }
    }

    /// [`Self::unlink`] applied only if the file is unchanged and unlocked when it takes effect
    /// (`r.fs` and `r.now_ns` are the server's to set). `ECANCELED`: it changed; `EAGAIN`: it
    /// is retention-locked; `ENOENT`: it is gone; `EOPNOTSUPP` or `ENOSYS`: the cluster can't
    /// do this yet. In every error case nothing changed.
    pub fn unlink_if(&self, r: &ConditionalUnlink) -> Result<(), Errno> {
        self.forget_entry(r.parent, &r.name);
        if let Ok(mut c) = self.attrs.lock() {
            c.clear();
        }
        let body = serde_json::to_value(r).map_err(|_| libc::EINVAL)?;
        let mut ambiguous = false;
        match self.client.request_noting(
            Method::POST,
            &self.path("/unlink-if"),
            Body::Json(body),
            Retry::Idempotent,
            &mut ambiguous,
        ) {
            Ok(_) => Ok(()),
            Err(Error::Api {
                status: 404, code, ..
            }) if code.is_empty() => Err(libc::ENOSYS),
            // An earlier attempt whose answer was lost removed it.
            Err(e) if ambiguous && e.is_not_found() => Ok(()),
            Err(e) => Err(errno(e)),
        }
    }

    /// Whether `parent` has no entry `name` once everything committed before this call is
    /// applied (nothing cached, and a read barrier on whichever node answers).
    pub fn is_gone(&self, parent: u64, name: &str) -> Result<bool, Errno> {
        self.forget_entry(parent, name);
        let rest = format!("/inodes/{parent}/lookup?name={}&barrier=1", encode(name));
        match self.call(Method::GET, &rest, Body::Empty, Retry::Idempotent) {
            Ok(_) => Ok(false),
            Err(libc::ENOENT) => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// Drops what is cached about `name` in `parent`, so the next lookup asks the cluster.
    pub fn forget_entry(&self, parent: u64, name: &str) {
        self.drop_name(parent, name);
    }

    pub fn setattr(&self, ino: u64, attr: SetAttr) -> Result<Attr, Errno> {
        self.local_change(ino);
        self.drop_readahead(ino);
        if let Some(size) = attr.size {
            // Bytes buffered below the new size must reach the file before it is cut.
            self.drain(ino)?;
            if let Ok(mut d) = self.dirty.lock() {
                d.truncate(ino, size);
            }
        }
        let body = serde_json::to_value(&attr).map_err(|_| libc::EINVAL)?;
        let a = decode(self.call(
            Method::POST,
            &format!("/inodes/{ino}/attr"),
            Body::Json(body),
            Retry::Idempotent,
        )?)?;
        Ok(self.remember(a))
    }

    /// Reads from the cluster (or the read-ahead window), after this mount's buffered writes
    /// to the file are sent. Buffered bytes that turn out to be lost don't fail the read,
    /// which returns what is stored: a failed read of a mapped page would kill its process
    /// with SIGBUS. The report is for fsync and close.
    pub fn read(&self, ino: u64, offset: u64, len: usize) -> Result<Vec<u8>, Errno> {
        self.drain(ino)?;
        let cached = self.readahead.lock().ok().and_then(|mut r| r.get(ino));
        if let Some((at, buf)) = cached {
            let end = at + buf.len() as u64;
            // A window shorter than requested ended at EOF, so it still answers fully.
            if offset >= at && (offset + len as u64 <= end || buf.len() < self.cfg.readahead_bytes)
            {
                let from = ((offset - at) as usize).min(buf.len());
                let to = (from + len).min(buf.len());
                if let Ok(mut l) = self.last_read_end.lock() {
                    l.put(ino, at + to as u64);
                }
                return Ok(buf[from..to].to_vec());
            }
        }
        let sequential = self
            .last_read_end
            .lock()
            .ok()
            .and_then(|mut l| {
                let prev = l.get(&ino);
                l.put(ino, offset + len as u64);
                prev
            })
            .map_or(offset == 0, |end| end == offset);
        let mut want = if sequential {
            len.max(self.cfg.readahead_bytes)
        } else {
            len
        };
        let epoch = self.fill_epoch(ino);
        // Before the lease is looked at: a recall from here on discards what is fetched.
        let mark = self.readahead.lock().map(|r| r.begin()).ok();
        let mut lease = None;
        if want > len && self.cfg.cache_leases && !self.read_only() {
            // Without a lease on the file nothing would recall the window.
            lease = self.leased_until(ino);
            if lease.is_none() {
                want = len;
            }
        }
        let data = self.fetch(ino, offset, want)?;
        let out = data[..len.min(data.len())].to_vec();
        if want > len {
            if let (Ok(mut r), Some(mark)) = (self.readahead.lock(), mark) {
                // Not if it was read before a change, a recall, or an open: it must not be
                // served after any of them.
                if self.fill_epoch(ino) == epoch {
                    r.put(ino, mark, (offset, Arc::new(data)), lease);
                }
            }
        }
        Ok(out)
    }

    /// Until when this mount's cache lease on `ino` lasts, taking one if it holds none. `None`
    /// if the cluster grants none now (a change to the file is under way) or does not answer.
    fn leased_until(&self, ino: u64) -> Option<Instant> {
        let held = || self.attrs.lock().ok().and_then(|mut c| c.expiry(&ino));
        held().or_else(|| {
            // A failure here is left to the read itself to report.
            let _ = self.getattr(ino);
            held()
        })
    }

    fn fill_epoch(&self, ino: u64) -> u64 {
        self.keep.as_ref().map_or(0, |k| k.fill_epoch(ino))
    }

    /// The query suffix of a data or layout request. With `keep_cache`, data stays cached past
    /// this open, so it must be no older than the tag compared at the next one: any replica
    /// answers after a read barrier, never a leader that does not know it has been replaced.
    fn barrier(&self) -> &'static str {
        if self.keep.is_some() {
            "&barrier=1"
        } else {
            ""
        }
    }

    fn fetch(&self, ino: u64, offset: u64, len: usize) -> Result<Vec<u8>, Errno> {
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            let want = (len - out.len()).min(self.cfg.max_io_bytes);
            let at = offset + out.len() as u64;
            let direct = match &self.cfg.direct_reads {
                Some(d) => match self.fetch_direct(d, ino, at, want) {
                    Ok(chunk) => Some(chunk),
                    Err(e) => {
                        tracing::debug!(ino, offset = at, error = %e, "direct read fell back");
                        self.direct_fallbacks
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        None
                    }
                },
                None => None,
            };
            let chunk = match direct {
                Some(chunk) => chunk,
                None => self
                    .client
                    .request(
                        Method::GET,
                        &self.path(&format!(
                            "/inodes/{ino}/data?offset={at}&len={want}{}",
                            self.barrier()
                        )),
                        Body::Empty,
                        Retry::Idempotent,
                    )
                    .map_err(errno)?,
            };
            let short = chunk.len() < want;
            out.extend_from_slice(&chunk);
            if short {
                break;
            }
        }
        Ok(out)
    }

    /// Up to `len` bytes at `offset`, fetched from the data nodes; see [`DirectReads`].
    fn fetch_direct(
        &self,
        d: &DirectReads,
        ino: u64,
        offset: u64,
        len: usize,
    ) -> Result<Vec<u8>, String> {
        let layout: FileLayout = self
            .call(
                Method::GET,
                &format!(
                    "/inodes/{ino}/layout?offset={offset}&len={len}{}",
                    self.barrier()
                ),
                Body::Empty,
                Retry::Idempotent,
            )
            .and_then(decode)
            .map_err(|e| format!("layout: errno {e}"))?;
        let mut out = vec![0u8; layout.len];
        let end = offset + layout.len as u64;
        for window in layout.extents.chunks(DIRECT_PARALLELISM) {
            let bufs: Vec<Result<Vec<u8>, String>> = std::thread::scope(|s| {
                let handles: Vec<_> = window
                    .iter()
                    .map(|ext| s.spawn(|| self.read_extent_direct(d, ext)))
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_else(|_| Err("reader panicked".into())))
                    .collect()
            });
            for (ext, buf) in window.iter().zip(bufs) {
                let buf = buf?;
                let start = ext.logical_offset.max(offset);
                let stop = (ext.logical_offset + ext.len as u64).min(end);
                if start >= stop {
                    continue;
                }
                out[(start - offset) as usize..(stop - offset) as usize].copy_from_slice(
                    &buf[(start - ext.logical_offset) as usize
                        ..(stop - ext.logical_offset) as usize],
                );
            }
        }
        Ok(out)
    }

    /// One whole extent from the first replica whose checksum verifies, or from the data shards
    /// of an erasure-coded one (a missing or bad shard falls back to the leader, which rebuilds).
    fn read_extent_direct(&self, d: &DirectReads, ext: &LayoutExtent) -> Result<Vec<u8>, String> {
        let payload = self.read_payload_direct(d, ext)?;
        if ext.payload_len > 0 {
            return atlas_native::compress::decompress(&payload, ext.len)
                .map_err(|e| e.to_string());
        }
        Ok(payload)
    }

    /// The bytes the devices hold for `ext`: its data, or its LZ4 payload when compressed.
    fn read_payload_direct(&self, d: &DirectReads, ext: &LayoutExtent) -> Result<Vec<u8>, String> {
        let stored = if ext.payload_len > 0 {
            ext.payload_len
        } else {
            ext.len
        };
        if let Some(ec) = &ext.ec {
            let mut out = Vec::with_capacity(ec.data * ec.shard_len);
            for (i, r) in ext.replicas.iter().take(ec.data).enumerate() {
                let endpoint = r
                    .endpoint
                    .as_ref()
                    .ok_or_else(|| format!("shard {i} on {} has no endpoint", r.node_id))?;
                let dev = self.data_node(d, &r.node_id, endpoint, r.device_index)?;
                let shard = dev
                    .read_exact_at(r.offset, ec.shard_len)
                    .map_err(|e| format!("shard {i} on {}: {e}", r.node_id))?;
                if ec.shard_checksums.get(i) != Some(&hex(&checksum::sha256(&shard))) {
                    return Err(format!("shard {i} checksum mismatch on {}", r.node_id));
                }
                out.extend_from_slice(&shard);
            }
            out.truncate(stored);
            if hex(&checksum::sha256(&out)) != ext.checksum {
                return Err("erasure-coded extent checksum mismatch".into());
            }
            return Ok(out);
        }
        let mut last = format!("extent at {} has no reachable replica", ext.logical_offset);
        let mut order: Vec<_> = ext.replicas.iter().collect();
        if let Some(h) = &d.prefer_host {
            order.sort_by_key(|r| r.host.as_ref() != Some(h));
        }
        for r in order {
            let Some(endpoint) = &r.endpoint else {
                continue;
            };
            let dev = self.data_node(d, &r.node_id, endpoint, r.device_index)?;
            match dev.read_exact_at(r.offset, stored) {
                Ok(buf) if hex(&checksum::sha256(&buf)) == ext.checksum => return Ok(buf),
                Ok(_) => last = format!("checksum mismatch on {}", r.node_id),
                Err(e) => last = format!("{}: {e}", r.node_id),
            }
        }
        Err(last)
    }

    fn data_node(
        &self,
        d: &DirectReads,
        node_id: &str,
        endpoint: &str,
        device: usize,
    ) -> Result<Arc<RemoteDevice>, String> {
        let mut nodes = self
            .data_nodes
            .lock()
            .map_err(|_| "data-node cache poisoned")?;
        let key = (node_id.to_string(), endpoint.to_string(), device);
        if let Some(dev) = nodes.get(&key) {
            return Ok(dev.clone());
        }
        let mut dev = match &d.identity {
            Some(id) => RemoteDevice::with_tls(endpoint, node_id, id, d.timeout)
                .map_err(|e| format!("{node_id}: {e}"))?,
            None => RemoteDevice::new(endpoint, d.timeout),
        }
        .on_device(device);
        if let Some(cfg) = &d.rdma {
            dev = dev
                .use_rdma(cfg.clone())
                .map_err(|e| format!("{node_id}: {e}"))?;
        }
        let dev = Arc::new(dev);
        nodes.insert(key, dev.clone());
        Ok(dev)
    }

    fn drop_readahead(&self, ino: u64) {
        if let Ok(mut r) = self.readahead.lock() {
            r.drop_file(ino);
        }
    }

    /// A write on an open handle. The first one after a loss that the handle's fsync has not
    /// reported fails with its errno and writes nothing (except [`WriteMode::Mapped`]).
    pub fn handle_write(
        &self,
        handle: u64,
        offset: u64,
        data: &[u8],
        mode: WriteMode,
    ) -> Result<usize, Errno> {
        if self.read_only() {
            return Err(libc::EROFS);
        }
        let ino = self.handles.ino(handle)?;
        // Even if refused below: the kernel's pages may hold the bytes.
        self.local_change(ino);
        if mode != WriteMode::Mapped {
            self.handles.refuse_write(handle)?;
        }
        match mode {
            WriteMode::Direct => self.send_through(ino, offset, data),
            WriteMode::Buffered | WriteMode::Mapped => self.buffer(ino, offset, data),
        }
    }

    /// A write on a handle opened with `O_APPEND`. `offset` is where the kernel put it, from
    /// the size it believes; the bytes go to the end of the file as the cluster has it. With
    /// `direct` (`O_DIRECT`) they are committed before the call returns; otherwise they are
    /// sent on fsync, close, a read, or once enough are buffered.
    pub fn handle_append(
        &self,
        handle: u64,
        offset: u64,
        data: &[u8],
        direct: bool,
    ) -> Result<usize, Errno> {
        if self.read_only() {
            return Err(libc::EROFS);
        }
        let ino = self.handles.ino(handle)?;
        self.local_change(ino);
        self.handles.refuse_write(handle)?;
        self.buffer_append(ino, offset, data, direct)
    }

    /// Appends accepted in this call and before it, at most as many bytes as one request
    /// carries; a write call is never split between two requests unless it is larger than one.
    fn buffer_append(
        &self,
        ino: u64,
        offset: u64,
        data: &[u8],
        direct: bool,
    ) -> Result<usize, Errno> {
        self.drop_readahead(ino);
        // What was written in place before goes first.
        self.drain_runs(ino)?;
        let file = self.appends.file(ino).ok_or(libc::EIO)?;
        let mut pending = file.lock().map_err(|_| libc::EIO)?;
        let limit = self.cfg.writeback_bytes.min(self.cfg.max_io_bytes);
        if !pending.data.is_empty() && pending.data.len() + data.len() > limit {
            // Earlier calls' bytes: recorded as their loss if they cannot be stored.
            let _ = self.send_pending(ino, &mut pending, false);
        }
        // Sent with nothing buffered before it, a failure concerns this caller alone.
        let own = pending.data.is_empty();
        if own {
            pending.at = offset;
        }
        pending.data.extend_from_slice(data);
        self.appends.grow(ino, offset + data.len() as u64);
        if direct || pending.data.len() >= limit || self.write_through.load(Ordering::SeqCst) {
            self.send_pending(ino, &mut pending, own)?;
        }
        Ok(data.len())
    }

    /// Sends the pending appends of `ino`, if any, waiting for a send of them in progress.
    fn send_appends(&self, ino: u64) -> Result<(), Errno> {
        let Some(file) = self.appends.existing(ino) else {
            return Ok(());
        };
        {
            let mut pending = file.lock().map_err(|_| libc::EIO)?;
            // Recorded by `send_pending`; the reports are made from that record.
            let _ = self.send_pending(ino, &mut pending, false);
        }
        drop(file);
        self.appends.tidy(ino);
        Ok(())
    }

    /// Sends what `pending` holds. A failure is recorded for the file's handles unless the
    /// bytes are the caller's `own`, who is told by the error.
    fn send_pending(&self, ino: u64, pending: &mut Pending, own: bool) -> Result<(), Errno> {
        if pending.data.is_empty() {
            return Ok(());
        }
        self.local_change(ino);
        let data = std::mem::take(&mut pending.data);
        let sent = self.send_append(ino, &data);
        self.appends.sent(ino);
        self.drop_readahead(ino);
        match sent {
            Ok(at) => {
                if at != pending.at {
                    // The kernel cached the bytes where it put them, and a size to match.
                    self.losses.drop_outside(ino);
                }
                Ok(())
            }
            Err(e) => {
                if own {
                    self.losses.forget(ino);
                } else {
                    self.losses.record((ino, pending.at, data.len()), e);
                }
                Err(e)
            }
        }
    }

    /// Appends `data` in requests of at most `max_io_bytes`; returns where the first went. Each
    /// request carries a number the cluster applies once, so it is safe to repeat.
    fn send_append(&self, ino: u64, data: &[u8]) -> Result<u64, Errno> {
        let mut first = None;
        for chunk in data.chunks(self.cfg.max_io_bytes.max(1)) {
            let path = self.path(&format!(
                "/inodes/{ino}/append?writer={}&seq={}",
                self.appends.writer,
                self.appends.next_seq()
            ));
            let mut ambiguous = false;
            let reply = self.client.request_noting(
                Method::POST,
                &path,
                Body::Bytes(chunk),
                Retry::Idempotent,
                &mut ambiguous,
            );
            let at = match reply {
                Ok(b) => {
                    let done: Appended = serde_json::from_slice(&b).map_err(|_| libc::EIO)?;
                    if let Ok(mut c) = self.attrs.lock() {
                        c.put(ino, done.attr);
                    }
                    done.offset
                }
                // Refused before anything was proposed, by a cluster that cannot append yet.
                // After an attempt of unknown outcome that would risk appending twice.
                Err(Error::Api {
                    status, ref code, ..
                }) if !ambiguous
                    && ((status == 404 && code.is_empty()) || code == "unsupported") =>
                {
                    self.write_at_end(ino, chunk)?
                }
                Err(e) => return Err(errno(e)),
            };
            first.get_or_insert(at);
        }
        first.ok_or(libc::EIO)
    }

    /// An append against a cluster that does not have the command: a write at the size the file
    /// has now. Another mount's append between the two is overwritten.
    fn write_at_end(&self, ino: u64, data: &[u8]) -> Result<u64, Errno> {
        if !self.appends.warned.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "the cluster cannot append yet (upgrade every metadata node): appends from \
                 several mounts to one file can overwrite each other"
            );
        }
        let a: Attr = decode(self.call(
            Method::GET,
            &format!("/inodes/{ino}?barrier=1"),
            Body::Empty,
            Retry::Idempotent,
        )?)?;
        let run = Dirty {
            ino,
            offset: a.size,
            data: data.to_vec(),
        };
        self.send(&run)?;
        Ok(a.size)
    }

    /// A buffered write by inode number, for callers without a handle. Fails while the file
    /// has a loss that no fsync has reported.
    pub fn write(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        if self.read_only() {
            return Err(libc::EROFS);
        }
        self.handles.unsynced(ino)?;
        self.buffer(ino, offset, data)
    }

    /// An `O_DIRECT` write by inode number: whatever this mount buffered for the file goes
    /// first, then `data` is committed on its replicas before this returns.
    pub fn write_through(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        if self.read_only() {
            return Err(libc::EROFS);
        }
        self.send_through(ino, offset, data)
    }

    /// Fails if a run sent in this call that carries any of `data`'s range could not be
    /// stored. A failed run of other bytes is only recorded: `data` stays buffered.
    fn buffer(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        self.local_change(ino);
        self.drop_readahead(ino);
        self.send_appends(ino)?;
        let end = offset + data.len() as u64;
        // Runs are queued under the lock, so runs of one inode queue in write order.
        let mut d = self.dirty.lock().map_err(|_| libc::EIO)?;
        if self.write_through.load(Ordering::SeqCst) {
            drop(d);
            return self.send_through(ino, offset, data);
        }
        // Sent in this call with nothing buffered before it, a run holds only this call's
        // bytes: its failure concerns this caller alone, and is returned, not recorded.
        let own = self.pipeline.is_none() && d.end(ino).is_none();
        let mut result = Ok(data.len());
        // Every run is dispatched, whatever happened to the one before.
        for run in d.write(ino, offset, data) {
            let carries = run.offset < end && offset < run.end();
            let sent = if own {
                self.send(&run).inspect_err(|_| self.losses.forget(ino))
            } else {
                self.dispatch(run)
            };
            if let Err(e) = sent {
                if carries {
                    result = Err(e);
                }
            }
        }
        result
    }

    fn send_through(&self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        self.local_change(ino);
        self.drop_readahead(ino);
        self.drain_checked(ino)?;
        let run = Dirty {
            ino,
            offset,
            data: data.to_vec(),
        };
        // The caller is told of a failure here, which may have stored part of the write.
        self.send(&run).inspect_err(|_| self.losses.forget(ino))?;
        Ok(data.len())
    }

    /// An `O_DIRECT` read: from the cluster, around the read-ahead window, after this mount's
    /// buffered writes to the file are sent. As on Linux, it fails if bytes are lost while it
    /// waits for them; that takes the report from no handle.
    pub fn read_direct(&self, ino: u64, offset: u64, len: usize) -> Result<Vec<u8>, Errno> {
        self.drain_checked(ino)?;
        self.fetch(ino, offset, len)
    }

    /// Sends a run holding accepted bytes, recording a loss if it cannot be stored.
    fn dispatch(&self, run: Dirty) -> Result<(), Errno> {
        let lost = (run.ino, run.offset, run.data.len());
        let sent = match &self.pipeline {
            Some(p) => p.submit(run),
            None => self.send(&run),
        };
        sent.inspect_err(|e| self.losses.record(lost, *e))
    }

    /// Sends any buffered bytes of `ino`, appended or written in place, and waits for its runs
    /// in flight. Losses are recorded for the handles; an error here is only a failure to wait.
    fn drain(&self, ino: u64) -> Result<(), Errno> {
        self.send_appends(ino)?;
        self.drain_runs(ino)
    }

    /// [`Self::drain`] of what was written in place.
    fn drain_runs(&self, ino: u64) -> Result<(), Errno> {
        {
            let mut d = self.dirty.lock().map_err(|_| libc::EIO)?;
            if let Some(run) = d.take(ino) {
                // Recorded by `dispatch`; the reports are made from that record.
                let _ = self.dispatch(run);
            }
        }
        match &self.pipeline {
            Some(p) => p.wait(ino),
            None => Ok(()),
        }
    }

    /// [`Self::drain`], failing if the file lost bytes meanwhile, without using up a report.
    fn drain_checked(&self, ino: u64) -> Result<(), Errno> {
        let mark = self.handles.mark()?;
        self.drain(ino)?;
        self.handles.failed_since(ino, mark)
    }

    /// An fsync by inode number, for callers without a handle: sends and waits, then reports a
    /// loss that no fsync had reported when it began. Handles open on the file are still told.
    pub fn flush(&self, ino: u64) -> Result<(), Errno> {
        let from = self.handles.sync_start(ino)?;
        self.drain(ino)?;
        self.handles.report_sync(ino, from, None)
    }

    /// Ends write-back for the rest of this mount's life: sends what is buffered, waits for it
    /// and for the runs in flight, and from now on commits every write before its call returns.
    /// For a mount about to be left running where nothing can ask it to flush again (the CSI
    /// node plugin, before it detaches a mount that is still in use).
    ///
    /// Fails if bytes could not be stored while it waited. They are dropped and reported to the
    /// files' handles like any failed send, so a later call has nothing of them left to send.
    /// Pages of shared mappings that the kernel has not written back yet are not here to send.
    pub fn end_write_back(&self) -> Result<(), Errno> {
        let mark = self.handles.mark()?;
        // Before the lock: a write that takes it after the runs are taken sees the flag.
        self.write_through.store(true, Ordering::SeqCst);
        for ino in self.appends.inos() {
            self.send_appends(ino)?;
        }
        {
            let mut d = self.dirty.lock().map_err(|_| libc::EIO)?;
            for run in d.take_all() {
                // Recorded by `dispatch`.
                let _ = self.dispatch(run);
            }
        }
        if let Some(p) = &self.pipeline {
            p.wait_all()?;
        }
        self.handles.any_failed_since(mark)
    }

    /// Sends every buffered write and removes files parked by unlink-while-open (at unmount).
    /// Fails, logging each file, if a loss was never reported to an fsync.
    pub fn flush_all(&self) -> Result<(), Errno> {
        let mut result = Ok(());
        for ino in self.appends.inos() {
            self.send_appends(ino)?;
        }
        {
            let mut d = self.dirty.lock().map_err(|_| libc::EIO)?;
            for run in d.take_all() {
                let _ = self.dispatch(run);
            }
        }
        if let Some(p) = &self.pipeline {
            result = p.wait_all();
        }
        for (ino, errno) in self.handles.unreported() {
            tracing::error!(ino, errno, "lost writes were never reported to an fsync");
            result = Err(errno);
        }
        let parked: Vec<(u64, String)> = self
            .hidden
            .lock()
            .map(|mut h| h.drain().map(|(_, v)| v).collect())
            .unwrap_or_default();
        for (parent, name) in parked {
            if let Err(e) = self.remove_entry(parent, &name) {
                result = Err(e);
            }
        }
        result
    }

    /// Writes a run, then caches the attributes the cluster returned.
    fn send(&self, run: &Dirty) -> Result<(), Errno> {
        if let Some(v) = send_run(
            &self.client,
            &self.fs,
            &self.locks,
            self.cfg.max_io_bytes,
            run,
            self.direct_writer.as_deref(),
        )? {
            let a: Attr = decode(v)?;
            if let Ok(mut c) = self.attrs.lock() {
                c.put(a.ino, a);
            }
        }
        Ok(())
    }
}

/// Requests name the mount's session (once it has one), so the cluster does not recall the
/// mount's own cache leases for its own changes.
pub(crate) fn fs_path(fs: &str, locks: &Locks, rest: &str) -> String {
    match locks.session_id() {
        Some(s) => {
            let sep = if rest.contains('?') { '&' } else { '?' };
            format!("/v1/fs/{fs}{rest}{sep}session={s}")
        }
        None => format!("/v1/fs/{fs}{rest}"),
    }
}

/// Writes a run: its whole extents straight to the data nodes when direct writes are on, the
/// rest (and anything that can't go direct) through the leader. Returns the last reply (the
/// file's attributes).
fn send_run(
    client: &Client,
    fs: &str,
    locks: &Locks,
    max_io: usize,
    run: &Dirty,
    direct: Option<&DirectWriter>,
) -> Result<Option<serde_json::Value>, Errno> {
    let leader =
        |offset: u64, data: &[u8]| send_leader(client, fs, locks, max_io, run.ino, offset, data);
    let Some((dw, (head, body))) =
        direct.and_then(|d| d.split(run.offset, run.data.len()).map(|s| (d, s)))
    else {
        return leader(run.offset, &run.data);
    };
    let mut last = None;
    if head > 0 {
        last = leader(run.offset, &run.data[..head])?;
    }
    let end = head + body;
    if let Some(v) = dw.write(
        run.ino,
        run.offset + head as u64,
        &run.data[head..end],
        &leader,
    )? {
        last = Some(v);
    }
    if end < run.data.len() {
        if let Some(v) = leader(run.offset + end as u64, &run.data[end..])? {
            last = Some(v);
        }
    }
    Ok(last)
}

/// Writes `data` through the leader in requests of at most `max_io` bytes (each is idempotent:
/// same bytes, same offset); returns the last reply (the file's attributes).
fn send_leader(
    client: &Client,
    fs: &str,
    locks: &Locks,
    max_io: usize,
    ino: u64,
    offset: u64,
    data: &[u8],
) -> Result<Option<serde_json::Value>, Errno> {
    let mut last = None;
    for (i, chunk) in data.chunks(max_io.max(1)).enumerate() {
        let at = offset + (i * max_io.max(1)) as u64;
        let path = fs_path(fs, locks, &format!("/inodes/{ino}/data?offset={at}"));
        let v = client
            .json(Method::PUT, &path, Body::Bytes(chunk), Retry::Idempotent)
            .map_err(errno)?;
        last = Some(v);
    }
    Ok(last)
}
