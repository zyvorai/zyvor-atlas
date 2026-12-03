// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! The CSI node service: each publish runs one `atlas-native-mount` process on the pod's target
//! path, kept as a child of this plugin until the volume is unpublished. The mounts live as long
//! as the plugin process, so restarting the plugin pod breaks the volumes it published (pods
//! see `ENOTCONN` until they are restarted; a republish of the same target remounts it).
//!
//! A mount process that has mounted is never killed: it may hold writes the cluster does not
//! have yet. Unpublishing a mount still in use first has it store what it buffered and write
//! through from then on, then detaches it and leaves it to exit by itself when its last file
//! is closed (`docs/NATIVE_CSI.md`, "Unpublish").

use std::{
    collections::{HashMap, HashSet},
    io::{self, BufReader},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    sync::{mpsc, Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use atlas_native_fuse::control;
use tonic::{Request, Response, Status};

use crate::{
    mountinfo::is_mount_point,
    proto::{
        node_server::Node, node_service_capability, volume_capability, volume_usage,
        NodeGetCapabilitiesRequest, NodeGetCapabilitiesResponse, NodeGetInfoRequest,
        NodeGetInfoResponse, NodeGetVolumeStatsRequest, NodeGetVolumeStatsResponse,
        NodePublishVolumeRequest, NodePublishVolumeResponse, NodeServiceCapability,
        NodeUnpublishVolumeRequest, NodeUnpublishVolumeResponse, VolumeCondition, VolumeUsage,
    },
};

pub struct NodeConfig {
    pub node_id: String,
    /// Path of the `atlas-native-mount` binary.
    pub mount_binary: PathBuf,
    /// Connection arguments for every mount (`--endpoint`, `--token-file`, ...): file paths only,
    /// so no secret appears on a command line.
    pub mount_args: Vec<String>,
    /// How long a mount may take to appear before the publish fails.
    pub mount_timeout: Duration,
    /// How long one unpublish waits for a mount to answer a flush; a retry waits again for the
    /// same one.
    pub flush_wait: Duration,
    /// How long unpublish keeps failing for a mount that does not answer a flush, before it
    /// detaches the mount all the same (still without killing its process).
    pub unpublish_grace: Duration,
}

/// The default [`NodeConfig::flush_wait`], under the kubelet's two-minute CSI timeout.
pub const FLUSH_WAIT: Duration = Duration::from_secs(60);

/// How long an unmounted mount process is given to exit before it is asked to flush.
const EXIT_WAIT: Duration = Duration::from_secs(10);

struct Control {
    input: ChildStdin,
    output: BufReader<ChildStdout>,
}

type Answer = io::Result<Result<(), i32>>;

/// A mount process and the channel to it.
struct Client {
    child: Child,
    control: Arc<Mutex<Control>>,
    /// A flush asked for and not yet answered.
    pending: Option<mpsc::Receiver<Answer>>,
    /// Since when an unpublish has been waiting for a flush that gets no answer.
    unanswered_since: Option<Instant>,
}

enum Flush {
    Stored,
    /// Bytes could not be stored: they are gone, and the files' handles are told.
    Lost(i32),
    NoAnswer(String),
}

impl Client {
    fn new(mut child: Child) -> Result<Self, Status> {
        let (Some(input), Some(output)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(Status::internal("the mount process has no control channel"));
        };
        Ok(Self {
            child,
            control: Arc::new(Mutex::new(Control {
                input,
                output: BufReader::new(output),
            })),
            pending: None,
            unanswered_since: None,
        })
    }

    fn exited(&mut self) -> Option<ExitStatus> {
        self.child.try_wait().ok().flatten()
    }

    /// Waits up to `limit` for the process to exit.
    fn wait(&mut self, limit: Duration) -> Option<ExitStatus> {
        let deadline = Instant::now() + limit;
        loop {
            let status = self.exited();
            if status.is_some() || Instant::now() >= deadline {
                return status;
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Has the mount store what it buffered and write through from now on, after the kernel
    /// has handed it the dirty pages of the filesystem mounted at `mounted`, if it still is.
    fn flush(&mut self, mounted: Option<&Path>, limit: Duration) -> Flush {
        let answer = self.pending.take().unwrap_or_else(|| {
            let (tx, rx) = mpsc::channel();
            let control = self.control.clone();
            let mounted = mounted.map(Path::to_path_buf);
            // A thread of its own: both calls block for as long as the mount takes.
            thread::spawn(move || {
                if let Some(path) = mounted {
                    if let Err(e) = write_back_pages(&path) {
                        tracing::warn!(target_path = %path.display(), error = %e, "syncfs failed");
                    }
                }
                let answer = match control.lock() {
                    Ok(mut c) => {
                        let c = &mut *c;
                        control::flush(&mut c.input, &mut c.output)
                    }
                    Err(_) => Err(io::Error::other("control channel poisoned")),
                };
                let _ = tx.send(answer);
            });
            rx
        });
        match answer.recv_timeout(limit) {
            Ok(Ok(Ok(()))) => Flush::Stored,
            Ok(Ok(Err(errno))) => Flush::Lost(errno),
            Ok(Err(e)) => Flush::NoAnswer(e.to_string()),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                self.pending = Some(answer);
                Flush::NoAnswer(format!("no answer within {limit:?}"))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Flush::NoAnswer("the flush thread ended".into())
            }
        }
    }

    /// Asks for a flush before `target`'s mount is taken away from under its process. `Ok`
    /// when it may be: everything buffered is stored, the process has exited, or it has not
    /// answered for the whole grace period.
    fn flush_to_leave(
        &mut self,
        cfg: &NodeConfig,
        target: &Path,
        mounted: bool,
    ) -> Result<(), Status> {
        match self.flush(mounted.then_some(target), cfg.flush_wait) {
            Flush::Stored => Ok(()),
            Flush::Lost(errno) => {
                self.unanswered_since = None;
                let m = format!(
                    "writes to the volume at {} could not be stored (errno {errno}) and are lost; \
                     retrying the unpublish detaches it",
                    target.display()
                );
                tracing::error!("{m}");
                Err(Status::internal(m))
            }
            Flush::NoAnswer(why) => {
                if self.wait(Duration::from_millis(500)).is_some() {
                    return Ok(());
                }
                let since = *self.unanswered_since.get_or_insert_with(Instant::now);
                let m = format!(
                    "the mount client of {} has not confirmed that its writes are stored: {why}",
                    target.display()
                );
                if since.elapsed() < cfg.unpublish_grace {
                    return Err(Status::unavailable(m));
                }
                tracing::error!(
                    "{m}; giving up after {:?} and detaching it, its process is left running",
                    cfg.unpublish_grace
                );
                Ok(())
            }
        }
    }

    /// Leaves a process whose mount is gone to finish by itself, and logs how it ended.
    fn leave(mut self, target: &Path) {
        let target = target.display().to_string();
        thread::spawn(move || match self.child.wait() {
            Ok(st) if st.success() => {
                tracing::info!(target_path = %target, "detached mount client exited")
            }
            other => tracing::error!(
                target_path = %target,
                result = ?other,
                "detached mount client ended with writes it could not store"
            ),
        });
    }
}

type Clients = Mutex<HashMap<PathBuf, Client>>;

pub struct NodeService {
    cfg: Arc<NodeConfig>,
    clients: Arc<Clients>,
    /// Targets with a publish or unpublish in flight.
    busy: Arc<Mutex<HashSet<PathBuf>>>,
}

impl NodeService {
    pub fn new(cfg: NodeConfig) -> Self {
        Self {
            cfg: Arc::new(cfg),
            clients: Default::default(),
            busy: Default::default(),
        }
    }

    async fn exclusive<T: Send + 'static>(
        &self,
        target: PathBuf,
        f: impl FnOnce(&NodeConfig, &Clients, &Path) -> Result<T, Status> + Send + 'static,
    ) -> Result<T, Status> {
        if !self.busy.lock().unwrap().insert(target.clone()) {
            return Err(Status::aborted(format!(
                "an operation on {} is in progress",
                target.display()
            )));
        }
        let (cfg, clients, busy) = (self.cfg.clone(), self.clients.clone(), self.busy.clone());
        tokio::task::spawn_blocking(move || {
            let r = f(&cfg, &clients, &target);
            busy.lock().unwrap().remove(&target);
            r
        })
        .await
        .map_err(|e| Status::internal(format!("node task: {e}")))?
    }
}

/// Mount flags a volume may carry (StorageClass `mountOptions`), as `atlas-native-mount`
/// arguments. Anything else is refused, so a mount option can't redirect the connection.
pub fn mount_flag_args(flags: &[String]) -> Result<Vec<String>, Status> {
    const SWITCHES: &[&str] = &["direct-reads", "cache-leases", "acl"];
    const VALUED: &[&str] = &[
        "ttl-ms",
        "writeback-bytes",
        "writeback-parallel",
        "readahead-bytes",
        "max-io-bytes",
        "fuse-threads",
        "session-ttl-ms",
        "retry-secs",
    ];
    let mut args = Vec::new();
    for f in flags.iter().flat_map(|f| f.split(',')).map(str::trim) {
        match f.split_once('=') {
            _ if f.is_empty() || f == "rw" => {}
            None if f == "ro" => args.push("--read-only".into()),
            None if SWITCHES.contains(&f) => args.push(format!("--{f}")),
            Some((k, v))
                if VALUED.contains(&k)
                    && !v.is_empty()
                    && v.bytes().all(|b| b.is_ascii_digit()) =>
            {
                args.push(format!("--{k}"));
                args.push(v.into());
            }
            _ => {
                return Err(Status::invalid_argument(format!(
                    "unsupported mount option {f:?} (supported: ro, {}, {}=<n>)",
                    SWITCHES.join(", "),
                    VALUED.join("=<n>, ")
                )))
            }
        }
    }
    Ok(args)
}

#[derive(PartialEq)]
enum State {
    Absent,
    Healthy,
    /// Listed as a mount but unusable (its FUSE process is gone).
    Broken,
}

fn mounted(target: &Path) -> Result<bool, Status> {
    is_mount_point(target).map_err(|e| Status::internal(format!("reading mountinfo: {e}")))
}

fn state(target: &Path) -> Result<State, Status> {
    Ok(match mounted(target)? {
        false => State::Absent,
        true if disconnected(target) => State::Broken,
        true => State::Healthy,
    })
}

/// Whether nothing serves the FUSE mount at `path` any more. Asks past the kernel's attribute
/// cache, which still answers for a while after the process has died. Any other failure (the
/// cluster unreachable, say) leaves a mount whose process is alive.
#[cfg(target_os = "linux")]
fn disconnected(path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is NUL-terminated and outlives the call; `st` is written by statx.
    let mut st: libc::statx = unsafe { std::mem::zeroed() };
    let flags = libc::AT_STATX_FORCE_SYNC | libc::AT_NO_AUTOMOUNT;
    match unsafe {
        libc::statx(
            libc::AT_FDCWD,
            path.as_ptr(),
            flags,
            libc::STATX_BASIC_STATS,
            &mut st,
        )
    } {
        0 => false,
        _ => is_disconnect(&io::Error::last_os_error()),
    }
}

#[cfg(not(target_os = "linux"))]
fn disconnected(path: &Path) -> bool {
    std::fs::metadata(path).is_err_and(|e| is_disconnect(&e))
}

fn is_disconnect(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(libc::ENOTCONN) | Some(libc::ECONNABORTED)
    )
}

/// Has the kernel hand the mount's dirty pages (shared mappings) to its process.
#[cfg(target_os = "linux")]
fn write_back_pages(path: &Path) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let dir = std::fs::File::open(path)?;
    // SAFETY: the descriptor is open for the duration of the call.
    match unsafe { libc::syncfs(dir.as_raw_fd()) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

#[cfg(not(target_os = "linux"))]
fn write_back_pages(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Unmounts with the syscall rather than `fusermount3 -u`: the plugin runs as root, and hosts
/// may confine `fusermount3` (Ubuntu's AppArmor profile refuses unmounts under the kubelet root).
#[cfg(target_os = "linux")]
fn umount(target: &Path, flags: libc::c_int) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(target.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: `path` is a valid NUL-terminated string that outlives the call.
    match unsafe { libc::umount2(path.as_ptr(), flags) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

#[cfg(not(target_os = "linux"))]
fn umount(_target: &Path, _flags: i32) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

#[cfg(target_os = "linux")]
const MNT_DETACH: i32 = libc::MNT_DETACH;
#[cfg(not(target_os = "linux"))]
const MNT_DETACH: i32 = 0;

fn unmount(target: &Path) -> Result<(), Status> {
    let mut last = None;
    // A lazy unmount is the fallback for a mount still held open after its pod is gone.
    for flags in [0, MNT_DETACH] {
        match umount(target, flags) {
            Ok(()) => return Ok(()),
            Err(e) => last = Some(e),
        }
        if !mounted(target)? {
            return Ok(());
        }
    }
    Err(Status::internal(format!(
        "unmounting {}: {}",
        target.display(),
        last.map_or_else(String::new, |e| e.to_string())
    )))
}

fn publish(
    cfg: &NodeConfig,
    clients: &Clients,
    target: &Path,
    volume_id: &str,
    read_only: bool,
    flags: Vec<String>,
) -> Result<(), Status> {
    let mut old = lock(clients).remove(target);
    // A process that has exited serves nothing, whatever the kernel still answers from cache.
    let dead = old.as_mut().is_some_and(|c| c.exited().is_some());
    let found = match state(target) {
        Ok(State::Healthy) if dead => Ok(State::Broken),
        found => found,
    };
    let cleared = match found {
        Ok(State::Healthy) => {
            if let Some(c) = old {
                lock(clients).insert(target.to_path_buf(), c);
            }
            return Ok(());
        }
        Ok(State::Broken) => {
            tracing::warn!(
                target_path = %target.display(),
                "the mount client is gone; mounting again (writes it had not stored are lost)"
            );
            unmount(target)
        }
        Ok(State::Absent) => Ok(()),
        Err(e) => Err(e),
    };
    if let Err(e) = cleared {
        if let Some(c) = old {
            lock(clients).insert(target.to_path_buf(), c);
        }
        return Err(e);
    }
    if let Some(mut c) = old {
        // Still running without its mount (detached by someone else): it may serve open files.
        if c.exited().is_none() {
            let _ = c.flush(None, Duration::ZERO);
        }
        c.leave(target);
    }
    std::fs::create_dir_all(target)
        .map_err(|e| Status::internal(format!("creating {}: {e}", target.display())))?;
    let mut cmd = Command::new(&cfg.mount_binary);
    cmd.args(&cfg.mount_args)
        .args(["--fs", volume_id, "--allow-other", "--control-stdio"])
        .args(&flags)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    if read_only {
        cmd.arg("--read-only");
    }
    cmd.arg(target);
    let child = cmd
        .spawn()
        .map_err(|e| Status::internal(format!("{}: {e}", cfg.mount_binary.display())))?;
    let mut client = Client::new(child)?;
    let deadline = Instant::now() + cfg.mount_timeout;
    loop {
        if let Some(st) = client.exited() {
            return Err(Status::internal(format!(
                "atlas-native-mount for volume {volume_id} exited ({st}) before mounting; see the plugin log"
            )));
        }
        if state(target)? == State::Healthy {
            lock(clients).insert(target.to_path_buf(), client);
            return Ok(());
        }
        if Instant::now() >= deadline {
            // It never mounted, so no write ever reached it.
            let _ = client.child.kill();
            let _ = client.child.wait();
            return Err(Status::deadline_exceeded(format!(
                "volume {volume_id} was not mounted within {:?}",
                cfg.mount_timeout
            )));
        }
        thread::sleep(Duration::from_millis(100));
    }
}

fn lock(clients: &Clients) -> std::sync::MutexGuard<'_, HashMap<PathBuf, Client>> {
    clients.lock().unwrap_or_else(|e| e.into_inner())
}

/// Takes the mount at `target` out of the namespace and settles what becomes of its process.
/// On an error the caller keeps the process and tries again.
fn take_down(
    cfg: &NodeConfig,
    mut client: Option<&mut Client>,
    target: &Path,
) -> Result<(), Status> {
    // Whether the process has confirmed that nothing is left in its buffers.
    let mut flushed = false;
    // Only mountinfo is consulted: asking a mount whose client hangs would hang too.
    if mounted(target)? {
        let mut alive = client.as_deref_mut();
        if alive.as_mut().is_some_and(|c| c.exited().is_some()) {
            alive = None;
        }
        let in_use = umount(target, 0).is_err() && mounted(target)?;
        if in_use {
            // Flush while the mount is still there, so that a failure leaves it in place for
            // the retry.
            if let Some(c) = alive {
                c.flush_to_leave(cfg, target, true)?;
                flushed = true;
            }
            unmount(target)?;
        }
    }
    if let Some(c) = client {
        // Not exiting although unmounted: still storing its last writes, or kept alive by a
        // copy of the mount in another namespace.
        if !flushed && c.wait(EXIT_WAIT).is_none() {
            c.flush_to_leave(cfg, target, false)?;
        }
    }
    Ok(())
}

fn unpublish(cfg: &NodeConfig, clients: &Clients, target: &Path) -> Result<(), Status> {
    let mut client = lock(clients).remove(target);
    if let Err(e) = take_down(cfg, client.as_mut(), target) {
        if let Some(c) = client {
            lock(clients).insert(target.to_path_buf(), c);
        }
        return Err(e);
    }
    if let Some(mut c) = client {
        match c.exited() {
            Some(st) if !st.success() => {
                // Said once: the process is forgotten, so the retry succeeds.
                let m = format!(
                    "the mount client of {} ended ({st}); writes it had not stored are lost",
                    target.display()
                );
                tracing::error!("{m}");
                return Err(Status::internal(m));
            }
            Some(_) => {}
            None => c.leave(target),
        }
    }
    match std::fs::remove_dir(target) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Status::internal(format!(
            "removing {}: {e}",
            target.display()
        ))),
        _ => Ok(()),
    }
}

/// How long a stats request waits on a mount's `statfs` before reporting the volume abnormal.
const STATS_TIMEOUT: Duration = Duration::from_secs(10);

/// Bytes and inodes of the filesystem mounted at `path` (the FUSE client reports a quota as the
/// size, so a capacity-enforced volume shows its PVC size).
fn usage(path: &Path) -> std::io::Result<Vec<VolumeUsage>> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: `c` is NUL-terminated and outlives the call; `st` is written by statvfs.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let frsize = st.f_frsize as u64;
    let n = |v: u64| i64::try_from(v).unwrap_or(i64::MAX);
    let (blocks, bfree, bavail) = (st.f_blocks as u64, st.f_bfree as u64, st.f_bavail as u64);
    let (files, ffree, favail) = (st.f_files as u64, st.f_ffree as u64, st.f_favail as u64);
    Ok(vec![
        VolumeUsage {
            available: n(bavail.saturating_mul(frsize)),
            total: n(blocks.saturating_mul(frsize)),
            used: n(blocks.saturating_sub(bfree).saturating_mul(frsize)),
            unit: volume_usage::Unit::Bytes as i32,
        },
        VolumeUsage {
            available: n(favail),
            total: n(files),
            used: n(files.saturating_sub(ffree)),
            unit: volume_usage::Unit::Inodes as i32,
        },
    ])
}

fn node_rpc(t: node_service_capability::rpc::Type) -> NodeServiceCapability {
    NodeServiceCapability {
        r#type: Some(node_service_capability::Type::Rpc(
            node_service_capability::Rpc { r#type: t as i32 },
        )),
    }
}

fn abnormal(message: String) -> NodeGetVolumeStatsResponse {
    NodeGetVolumeStatsResponse {
        usage: Vec::new(),
        volume_condition: Some(VolumeCondition {
            abnormal: true,
            message,
        }),
    }
}

#[tonic::async_trait]
impl Node for NodeService {
    async fn node_publish_volume(
        &self,
        req: Request<NodePublishVolumeRequest>,
    ) -> Result<Response<NodePublishVolumeResponse>, Status> {
        let r = req.into_inner();
        if r.volume_id.is_empty() {
            return Err(Status::invalid_argument("volume_id is required"));
        }
        if r.target_path.is_empty() {
            return Err(Status::invalid_argument("target_path is required"));
        }
        let cap = r
            .volume_capability
            .ok_or_else(|| Status::invalid_argument("volume_capability is required"))?;
        let flags = match cap.access_type {
            Some(volume_capability::AccessType::Mount(m)) => mount_flag_args(&m.mount_flags)?,
            _ => {
                return Err(Status::invalid_argument(
                    "only filesystem (mount) volumes are supported",
                ))
            }
        };
        if !crate::controller::valid_id(&r.volume_id) {
            return Err(Status::not_found(format!("volume {}", r.volume_id)));
        }
        let (id, ro) = (r.volume_id, r.readonly);
        self.exclusive(PathBuf::from(r.target_path), move |cfg, clients, target| {
            publish(cfg, clients, target, &id, ro, flags)
        })
        .await?;
        Ok(Response::new(NodePublishVolumeResponse {}))
    }

    async fn node_unpublish_volume(
        &self,
        req: Request<NodeUnpublishVolumeRequest>,
    ) -> Result<Response<NodeUnpublishVolumeResponse>, Status> {
        let r = req.into_inner();
        if r.volume_id.is_empty() {
            return Err(Status::invalid_argument("volume_id is required"));
        }
        if r.target_path.is_empty() {
            return Err(Status::invalid_argument("target_path is required"));
        }
        self.exclusive(PathBuf::from(r.target_path), unpublish)
            .await?;
        Ok(Response::new(NodeUnpublishVolumeResponse {}))
    }

    async fn node_get_capabilities(
        &self,
        _: Request<NodeGetCapabilitiesRequest>,
    ) -> Result<Response<NodeGetCapabilitiesResponse>, Status> {
        use node_service_capability::rpc::Type;
        Ok(Response::new(NodeGetCapabilitiesResponse {
            capabilities: vec![
                node_rpc(Type::GetVolumeStats),
                node_rpc(Type::VolumeCondition),
            ],
        }))
    }

    async fn node_get_volume_stats(
        &self,
        req: Request<NodeGetVolumeStatsRequest>,
    ) -> Result<Response<NodeGetVolumeStatsResponse>, Status> {
        let r = req.into_inner();
        if r.volume_id.is_empty() {
            return Err(Status::invalid_argument("volume_id is required"));
        }
        if r.volume_path.is_empty() {
            return Err(Status::invalid_argument("volume_path is required"));
        }
        let (id, path) = (r.volume_id, PathBuf::from(r.volume_path));
        // Even finding out whether it is mounted touches the mount, which can hang.
        let probe = tokio::task::spawn_blocking(move || {
            match state(&path)? {
            State::Absent => Err(Status::not_found(format!(
                "volume {id} is not mounted at {}",
                path.display()
            ))),
            State::Broken => Ok(Err(
                "the volume's FUSE client is gone (plugin restarted?); restart the pod to remount it"
                    .to_string(),
            )),
            State::Healthy => Ok(usage(&path).map_err(|e| format!("statfs: {e}"))),
        }
        });
        let resp = match tokio::time::timeout(STATS_TIMEOUT, probe).await {
            Err(_) => abnormal(format!(
                "the mount did not answer within {STATS_TIMEOUT:?}; the cluster may be unreachable"
            )),
            Ok(Err(e)) => return Err(Status::internal(format!("stats task: {e}"))),
            Ok(Ok(probed)) => match probed? {
                Ok(usage) => NodeGetVolumeStatsResponse {
                    usage,
                    volume_condition: Some(VolumeCondition {
                        abnormal: false,
                        message: String::new(),
                    }),
                },
                Err(message) => abnormal(message),
            },
        };
        Ok(Response::new(resp))
    }

    async fn node_get_info(
        &self,
        _: Request<NodeGetInfoRequest>,
    ) -> Result<Response<NodeGetInfoResponse>, Status> {
        Ok(Response::new(NodeGetInfoResponse {
            node_id: self.cfg.node_id.clone(),
            max_volumes_per_node: 0,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_options_map_to_whitelisted_flags() {
        let f = |s: &[&str]| mount_flag_args(&s.iter().map(|s| s.to_string()).collect::<Vec<_>>());
        assert_eq!(
            f(&["ro,cache-leases", "writeback-parallel=8", "rw"]).unwrap(),
            vec!["--read-only", "--cache-leases", "--writeback-parallel", "8"]
        );
        assert!(f(&["endpoint=http://evil"]).is_err());
        assert!(f(&["token-file=/etc/shadow"]).is_err());
        assert!(f(&["writeback-parallel=-1"]).is_err());
        assert!(f(&["writeback-parallel="]).is_err());
        assert!(f(&["noatime"]).is_err());
        assert_eq!(f(&["acl"]).unwrap(), vec!["--acl"]);
    }

    #[test]
    fn usage_reads_bytes_and_inodes_of_a_mount() {
        let td = tempfile::tempdir().unwrap();
        let u = usage(td.path()).unwrap();
        assert_eq!(u.len(), 2);
        assert_eq!(u[0].unit, volume_usage::Unit::Bytes as i32);
        assert!(u[0].total > 0 && u[0].used <= u[0].total && u[0].available <= u[0].total);
        assert_eq!(u[1].unit, volume_usage::Unit::Inodes as i32);
        assert!(usage(&td.path().join("missing")).is_err());
    }
}
