// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Blocking client for a native cluster's `/v1/fs` API. Requests go to whichever metadata node
//! is the leader: "not the leader" (421), "try again" (503) and transport failures move on to
//! the next endpoint and repeat for up to [`ClientConfig::retry_for`].

use std::{
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        mpsc, Arc, Mutex, PoisonError,
    },
    thread,
    time::{Duration, Instant},
};

use reqwest::{blocking, Method, StatusCode};
use serde_json::Value;

/// Reads the client identity for [`ClientConfig::identity_pem`] from `--identity-file` values.
/// One file holds the certificate chain and private key together; two files (the certificate,
/// then the key, as in a cert-manager `tls.crt`/`tls.key` Secret) are joined, so no combined
/// file has to be built. `None` when no file was given.
pub fn read_identity_files(paths: &[std::path::PathBuf]) -> Result<Option<Vec<u8>>, String> {
    if paths.is_empty() {
        return Ok(None);
    }
    let mut pem = Vec::new();
    for p in paths {
        let part = std::fs::read(p).map_err(|e| format!("identity file {}: {e}", p.display()))?;
        pem.extend_from_slice(&part);
        if !pem.ends_with(b"\n") {
            pem.push(b'\n');
        }
    }
    Ok(Some(pem))
}

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// Base URLs of the metadata nodes, e.g. `https://atlas-native-0:7400`.
    pub endpoints: Vec<String>,
    pub token: Option<String>,
    /// PEM CA bundle trusted for HTTPS endpoints.
    pub ca_pem: Option<Vec<u8>>,
    /// PEM client certificate followed by its private key, for nodes that require mTLS.
    pub identity_pem: Option<Vec<u8>>,
    /// How long to keep retrying through an election or an unreachable node.
    pub retry_for: Duration,
    /// How long to keep asking while the cluster says it has no room (`cluster_full`): space
    /// may be freed by a delete or a reclaim that is under way, but not for the whole of
    /// `retry_for`.
    pub full_grace: Duration,
    pub request_timeout: Duration,
    /// Once a node has left a request unanswered for this long, [`Client::request`] looks for
    /// signs that it hangs: if it does not answer a status request either, and other nodes say
    /// they lead every metadata group, the request is given up on and sent to them. A node
    /// that is only slow answers the status request and is waited for. Zero: never.
    pub hung_after: Duration,
}

impl ClientConfig {
    pub fn new(endpoints: Vec<String>) -> Self {
        Self {
            endpoints,
            token: None,
            ca_pem: None,
            identity_pem: None,
            retry_for: Duration::from_secs(30),
            full_grace: Duration::from_secs(3),
            request_timeout: Duration::from_secs(60),
            hung_after: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{status} {code}: {message}")]
    Api {
        status: u16,
        code: String,
        message: String,
    },
    #[error("cluster unreachable: {0}")]
    Transport(String),
    #[error("unexpected response: {0}")]
    Decode(String),
    #[error("client setup: {0}")]
    Config(String),
}

impl Error {
    /// The errno a filesystem call should fail with.
    pub fn errno(&self) -> i32 {
        match self {
            Error::Api { code, status, .. } => match code.as_str() {
                "not_found" => libc::ENOENT,
                "exists" => libc::EEXIST,
                "not_empty" => libc::ENOTEMPTY,
                "not_dir" => libc::ENOTDIR,
                "is_dir" => libc::EISDIR,
                "read_only" => libc::EROFS,
                "invalid" => libc::EINVAL,
                "no_attr" => libc::ENODATA,
                "too_big" => libc::E2BIG,
                "unsupported" => libc::EOPNOTSUPP,
                "locked" => libc::EAGAIN,
                "quota" => libc::EDQUOT,
                "no_space" => libc::ENOSPC,
                // The token's roles or scope do not cover the request.
                "forbidden" => libc::EACCES,
                "no_session" => libc::ENOLCK,
                "precondition" => libc::ECANCELED,
                _ if *status == 413 => libc::EFBIG,
                _ => libc::EIO,
            },
            _ => libc::EIO,
        }
    }

    pub fn is_not_found(&self) -> bool {
        matches!(self, Error::Api { code, .. } if code == "not_found")
    }
}

pub enum Body<'a> {
    Empty,
    Json(Value),
    Bytes(&'a [u8]),
}

/// How a retried request may be judged.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Retry {
    /// Repeating it is harmless (reads, creates with a client id, absolute writes and setattrs).
    Idempotent,
    /// A removal: "not found" after an attempt whose outcome is unknown means it already happened.
    Remove,
}

enum Round {
    Done(Vec<u8>),
    Failed(Error),
    /// Every node said "not the leader"/"try again" or was unreachable.
    Again(Error),
    /// Like `Again`, and the cluster said it has no room.
    Full(Error),
}

/// What one request to one node came to ([`Client::attempt`]).
pub enum Attempt {
    /// A 2xx answer and its body.
    Done(Vec<u8>),
    /// The node answered with an error status; its handler is done with the request.
    Refused {
        status: StatusCode,
        error: Error,
        /// The node says the cluster as a whole has no room (`cluster_full` in the body).
        cluster_full: bool,
    },
    /// No complete answer. `sent` is false only if the request never left (no connection could
    /// be made), so it cannot have had any effect. `may_still_run` means the request may have
    /// reached the node and no status came back, so the node may still be acting on it.
    NoAnswer {
        sent: bool,
        may_still_run: bool,
        error: Error,
    },
}

pub struct Client {
    http: blocking::Client,
    cfg: ClientConfig,
    preferred: AtomicUsize,
    senders: Senders,
}

impl Client {
    pub fn new(cfg: ClientConfig) -> Result<Self, Error> {
        if cfg.endpoints.is_empty() {
            return Err(Error::Config("at least one endpoint is required".into()));
        }
        let mut b = blocking::Client::builder()
            .timeout(cfg.request_timeout)
            .connect_timeout(Duration::from_secs(5))
            // Below the node's 30 s idle close, so a pooled connection is never reused as it closes.
            .pool_idle_timeout(Duration::from_secs(20));
        if let Some(pem) = &cfg.ca_pem {
            for c in reqwest::Certificate::from_pem_bundle(pem)
                .map_err(|e| Error::Config(format!("CA bundle: {e}")))?
            {
                b = b.add_root_certificate(c);
            }
        }
        if let Some(pem) = &cfg.identity_pem {
            b = b.identity(
                reqwest::Identity::from_pem(pem)
                    .map_err(|e| Error::Config(format!("client identity: {e}")))?,
            );
        }
        let http = b.build().map_err(|e| Error::Config(e.to_string()))?;
        Ok(Self {
            http,
            cfg,
            preferred: AtomicUsize::new(0),
            senders: Senders::default(),
        })
    }

    pub fn request(
        &self,
        method: Method,
        path: &str,
        body: Body<'_>,
        retry: Retry,
    ) -> Result<Vec<u8>, Error> {
        self.request_noting(method, path, body, retry, &mut false)
    }

    /// [`Self::request`], setting `ambiguous` if an attempt's outcome stayed unknown: the
    /// answer that follows may then describe what that attempt itself changed.
    pub fn request_noting(
        &self,
        method: Method,
        path: &str,
        body: Body<'_>,
        retry: Retry,
        ambiguous: &mut bool,
    ) -> Result<Vec<u8>, Error> {
        let deadline = Instant::now() + self.cfg.retry_for;
        let mut pause = Duration::from_millis(50);
        // When the cluster first said it had no room, in the run of rounds that all said so.
        let mut full_since: Option<Instant> = None;
        loop {
            match self.round(&method, path, &body, retry, ambiguous) {
                Round::Done(b) => return Ok(b),
                Round::Failed(e) => return Err(e),
                Round::Again(e) if Instant::now() >= deadline => return Err(e),
                Round::Again(_) => {
                    full_since = None;
                    thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_secs(1));
                }
                // Space may still be freed, so ask for a while, but not for all of `retry_for`.
                Round::Full(e) => {
                    let since = *full_since.get_or_insert_with(Instant::now);
                    if Instant::now() >= deadline || since.elapsed() >= self.cfg.full_grace {
                        return Err(e);
                    }
                    thread::sleep(pause);
                    pause = (pause * 2).min(Duration::from_secs(1));
                }
            }
        }
    }

    pub fn json(
        &self,
        method: Method,
        path: &str,
        body: Body<'_>,
        retry: Retry,
    ) -> Result<Value, Error> {
        let b = self.request(method, path, body, retry)?;
        serde_json::from_slice(&b).map_err(|e| Error::Decode(format!("{path}: {e}")))
    }

    /// One pass over the endpoints, without waiting or retrying: for a question whose answer
    /// the caller can do without.
    pub fn json_once(&self, method: Method, path: &str) -> Result<Value, Error> {
        match self.round(&method, path, &Body::Empty, Retry::Idempotent, &mut false) {
            Round::Done(b) => {
                serde_json::from_slice(&b).map_err(|e| Error::Decode(format!("{path}: {e}")))
            }
            Round::Failed(e) | Round::Again(e) | Round::Full(e) => Err(e),
        }
    }

    fn round(
        &self,
        method: &Method,
        path: &str,
        body: &Body<'_>,
        retry: Retry,
        ambiguous: &mut bool,
    ) -> Round {
        let n = self.cfg.endpoints.len();
        let start = self.preferred.load(Ordering::Relaxed) % n;
        let mut last = Error::Transport("no endpoint answered".into());
        // What a node that took the request said: worth more than another node's "not the
        // leader" when the caller gives up.
        let mut unavailable = None;
        // The error of a node that said the cluster has no room, if any did.
        let mut full: Option<Error> = None;
        for k in 0..n {
            let i = (start + k) % n;
            match self.attempt_watched(i, method, path, body) {
                Attempt::Done(bytes) => {
                    self.prefer(i);
                    return Round::Done(bytes);
                }
                // The request may have reached the leader before the connection failed. One
                // that could not connect (a node that is down) reached nobody.
                Attempt::NoAnswer { sent, error, .. } => {
                    *ambiguous |= sent;
                    last = error;
                }
                Attempt::Refused {
                    status,
                    error,
                    cluster_full,
                } => match status {
                    StatusCode::MISDIRECTED_REQUEST => last = error,
                    StatusCode::SERVICE_UNAVAILABLE => {
                        // `no_space` and `no_replicas` are refusals before anything was
                        // proposed; any other 503 (a proposal that timed out, leadership
                        // lost) may still commit.
                        if !matches!(&error, Error::Api { code, .. }
                            if code == "no_space" || code == "no_replicas")
                        {
                            *ambiguous = true;
                        }
                        // One node saying so decides the round, whatever the others said.
                        if cluster_full && full.is_none() {
                            full = Some(error);
                        } else if !cluster_full {
                            unavailable = Some(error);
                        }
                    }
                    StatusCode::NOT_FOUND if retry == Retry::Remove && *ambiguous => {
                        self.prefer(i);
                        return Round::Done(Vec::new());
                    }
                    _ => {
                        self.prefer(i);
                        return Round::Failed(error);
                    }
                },
            }
        }
        if let Some(e) = full {
            // An earlier attempt of this request may have taken effect, so "no room" would
            // be a claim about an operation that may have happened: report an unknown outcome.
            return Round::Full(if *ambiguous {
                Error::Api {
                    status: 503,
                    code: "unavailable".into(),
                    message: format!("{e}; an earlier attempt may have taken effect"),
                }
            } else {
                e
            });
        }
        Round::Again(unavailable.unwrap_or(last))
    }

    /// How many endpoints are configured.
    pub fn endpoint_count(&self) -> usize {
        self.cfg.endpoints.len()
    }

    /// The endpoint requests are tried at first.
    pub fn preferred(&self) -> usize {
        self.preferred.load(Ordering::Relaxed) % self.cfg.endpoints.len()
    }

    /// Makes endpoint `i` (modulo the endpoint count) the one tried first.
    pub fn prefer(&self, i: usize) {
        self.preferred
            .store(i % self.cfg.endpoints.len(), Ordering::Relaxed);
    }

    /// One request to endpoint `i` (modulo the endpoint count): no retry, no failover, and the
    /// preferred endpoint is left alone. For callers with their own retry rules.
    pub fn attempt(&self, i: usize, method: &Method, path: &str, body: &Body<'_>) -> Attempt {
        let (url, req) = self.prepare(i, method, path, body);
        send(url, req)
    }

    fn prepare(
        &self,
        i: usize,
        method: &Method,
        path: &str,
        body: &Body<'_>,
    ) -> (String, blocking::RequestBuilder) {
        let base = &self.cfg.endpoints[i % self.cfg.endpoints.len()];
        let url = format!("{}{path}", base.trim_end_matches('/'));
        let mut req = self.http.request(method.clone(), &url);
        if let Some(t) = &self.cfg.token {
            req = req.bearer_auth(t);
        }
        req = match body {
            Body::Empty => req,
            Body::Json(v) => req.json(v),
            Body::Bytes(b) => req.body(b.to_vec()),
        };
        (url, req)
    }

    /// [`Self::attempt`], given up on early if node `i` hangs while the cluster has moved on
    /// without it ([`ClientConfig::hung_after`]). The request is then left to end by itself.
    fn attempt_watched(&self, i: usize, method: &Method, path: &str, body: &Body<'_>) -> Attempt {
        let n = self.cfg.endpoints.len();
        if self.cfg.hung_after.is_zero() || n < 2 {
            return self.attempt(i, method, path, body);
        }
        let (url, req) = self.prepare(i, method, path, body);
        let (answer, answered) = mpsc::sync_channel(1);
        let sent_to = url.clone();
        self.senders.run(Box::new(move || {
            // Nobody listens any more if the request was given up on.
            let _ = answer.send(send(sent_to, req));
        }));
        let lost = |why: &str| Attempt::NoAnswer {
            sent: true,
            may_still_run: true,
            error: Error::Transport(format!("{url}: {why}")),
        };
        let mut wait = self.cfg.hung_after;
        loop {
            match answered.recv_timeout(wait) {
                Ok(a) => return a,
                Err(mpsc::RecvTimeoutError::Disconnected) => return lost("the request was lost"),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if self.superseded(i) {
                if let Ok(a) = answered.try_recv() {
                    return a;
                }
                // So that the next round does not start with the node that hangs.
                self.prefer(i + 1);
                tracing::warn!(url, "node hangs and others lead: request sent elsewhere");
                return lost("the node does not answer, and others lead");
            }
            wait = self.cfg.hung_after.min(Duration::from_secs(1));
        }
    }

    /// Whether node `i` does not answer a status request while other nodes say that they lead
    /// every metadata group, so that nothing it does now can still commit.
    fn superseded(&self, i: usize) -> bool {
        let n = self.cfg.endpoints.len();
        let i = i % n;
        if self.node_status(i).is_some() {
            return false;
        }
        let mut led = std::collections::BTreeSet::new();
        for j in (0..n).filter(|j| *j != i) {
            let Some(Some(v)) = self.node_status(j) else {
                continue;
            };
            let Some(groups) = v["metadata_groups"].as_array() else {
                continue;
            };
            led.extend(
                groups
                    .iter()
                    .filter(|g| g["role"] == "leader")
                    .filter_map(|g| g["group"].as_u64()),
            );
            // Every node lists the same groups.
            if !groups.is_empty() && led.len() >= groups.len() {
                return true;
            }
        }
        false
    }

    /// What node `i` says to a status request, if it answers at all (`Some(None)`: with an
    /// error, which still shows it is running).
    fn node_status(&self, i: usize) -> Option<Option<Value>> {
        let (_, req) = self.prepare(i, &Method::GET, "/v1/status", &Body::Empty);
        let resp = req
            .timeout(self.cfg.hung_after.min(Duration::from_secs(2)))
            .send()
            .ok()?;
        if !resp.status().is_success() {
            return Some(None);
        }
        Some(
            resp.bytes()
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok()),
        )
    }
}

/// Sends `req` and reads its answer.
fn send(url: String, req: blocking::RequestBuilder) -> Attempt {
    let resp = match req.send() {
        Ok(r) => r,
        Err(e) => {
            let sent = !e.is_connect() && !e.is_builder();
            return Attempt::NoAnswer {
                sent,
                may_still_run: sent,
                error: Error::Transport(format!("{url}: {e}")),
            };
        }
    };
    let status = resp.status();
    match resp.bytes() {
        Ok(b) if status.is_success() => Attempt::Done(b.to_vec()),
        Ok(b) => Attempt::Refused {
            status,
            error: api_error(status, &b),
            cluster_full: serde_json::from_slice::<Value>(&b)
                .is_ok_and(|v| v["cluster_full"].as_bool() == Some(true)),
        },
        // The status arrived, so the node's handler had already returned.
        Err(e) => Attempt::NoAnswer {
            sent: true,
            may_still_run: false,
            error: Error::Transport(format!("{url}: {e}")),
        },
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// Idle sending threads: each one's id and how to hand it a job.
type Idle = Arc<Mutex<Vec<(u64, mpsc::Sender<Job>)>>>;

/// How long a sending thread with nothing to do stays around.
const SENDER_IDLE: Duration = Duration::from_secs(10);

/// Threads that send requests their callers may stop waiting for. One is kept for reuse while
/// there is work; a request that hangs keeps its own until it ends.
#[derive(Default)]
struct Senders {
    idle: Idle,
    next: AtomicU64,
}

impl Senders {
    fn run(&self, mut job: Job) {
        loop {
            let waiting = self
                .idle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .pop();
            let Some((_, thread)) = waiting else { break };
            match thread.send(job) {
                Ok(()) => return,
                Err(mpsc::SendError(back)) => job = back,
            }
        }
        let idle = self.idle.clone();
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        thread::spawn(move || {
            let (tx, rx) = mpsc::channel::<Job>();
            loop {
                job();
                let list = || idle.lock().unwrap_or_else(PoisonError::into_inner);
                list().push((id, tx.clone()));
                job = match rx.recv_timeout(SENDER_IDLE) {
                    Ok(next) => next,
                    Err(_) => {
                        let mut waiting = list();
                        let before = waiting.len();
                        waiting.retain(|(i, _)| *i != id);
                        if waiting.len() < before {
                            return;
                        }
                        drop(waiting);
                        // Taken off the list by a caller, whose job is on its way.
                        match rx.recv() {
                            Ok(next) => next,
                            Err(_) => return,
                        }
                    }
                };
            }
        });
    }
}

fn api_error(status: StatusCode, body: &[u8]) -> Error {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    Error::Api {
        status: status.as_u16(),
        code: v["code"].as_str().unwrap_or_default().to_string(),
        message: v["error"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| String::from_utf8_lossy(body).into_owned()),
    }
}

/// Percent-encodes a query value (RFC 3986 unreserved characters pass through).
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_codes_to_errno() {
        let e = |code: &str, status| Error::Api {
            status,
            code: code.into(),
            message: String::new(),
        };
        assert_eq!(e("not_found", 404).errno(), libc::ENOENT);
        assert_eq!(e("not_empty", 409).errno(), libc::ENOTEMPTY);
        assert_eq!(e("forbidden", 403).errno(), libc::EACCES);
        assert_eq!(e("read_only", 409).errno(), libc::EROFS);
        assert_eq!(e("", 413).errno(), libc::EFBIG);
        assert_eq!(e("internal", 500).errno(), libc::EIO);
        assert_eq!(e("no_space", 503).errno(), libc::ENOSPC);
        assert_eq!(Error::Transport("x".into()).errno(), libc::EIO);
    }

    /// A node that answers every request with `status` and `body`.
    fn node(status: &'static str, body: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                // A GET without a body ends with the blank line.
                let mut request = Vec::new();
                let mut chunk = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&chunk[..n]),
                    }
                }
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        url
    }

    #[test]
    fn giving_up_reports_what_the_leader_said_not_a_followers_redirect() {
        #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
        let _ = rustls::crypto::ring::default_provider().install_default();
        let leader = node("503 Service Unavailable", r#"{"code":"no_space"}"#);
        let follower = node("421 Misdirected Request", r#"{"code":"not_leader"}"#);
        let client = Client::new(ClientConfig {
            retry_for: Duration::from_millis(300),
            ..ClientConfig::new(vec![leader, follower])
        })
        .unwrap();
        let e = client
            .request(Method::GET, "/x", Body::Empty, Retry::Idempotent)
            .unwrap_err();
        assert_eq!(e.errno(), libc::ENOSPC, "{e}");
    }

    #[test]
    fn a_replica_stopped_by_a_storage_error_fails_over_to_the_next_node() {
        #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
        let _ = rustls::crypto::ring::default_provider().install_default();
        let stopped = node("503 Service Unavailable", r#"{"code":"unavailable"}"#);
        let healthy = node("200 OK", "{}");
        let client = Client::new(ClientConfig {
            retry_for: Duration::from_secs(5),
            ..ClientConfig::new(vec![stopped, healthy])
        })
        .unwrap();
        let b = client
            .request(Method::POST, "/x", Body::Empty, Retry::Idempotent)
            .unwrap();
        assert_eq!(b, b"{}");
        assert_eq!(client.preferred(), 1);
    }

    #[test]
    fn a_cluster_without_room_is_not_waited_on_for_the_whole_retry_window() {
        #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
        let _ = rustls::crypto::ring::default_provider().install_default();
        let full = node(
            "503 Service Unavailable",
            r#"{"code":"no_space","cluster_full":true}"#,
        );
        let follower = node("421 Misdirected Request", r#"{"code":"not_leader"}"#);
        let client = Client::new(ClientConfig {
            retry_for: Duration::from_secs(20),
            full_grace: Duration::from_millis(300),
            ..ClientConfig::new(vec![full, follower])
        })
        .unwrap();
        let start = Instant::now();
        let e = client
            .request(Method::POST, "/x", Body::Empty, Retry::Idempotent)
            .unwrap_err();
        assert_eq!(e.errno(), libc::ENOSPC, "{e}");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn a_replica_out_of_room_alone_is_still_retried_for_the_whole_window() {
        #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
        let _ = rustls::crypto::ring::default_provider().install_default();
        // No `cluster_full`: the replica's own disk, so an election may still find a node with room.
        let replica = node("503 Service Unavailable", r#"{"code":"no_space"}"#);
        let client = Client::new(ClientConfig {
            retry_for: Duration::from_millis(1500),
            full_grace: Duration::from_millis(100),
            ..ClientConfig::new(vec![replica])
        })
        .unwrap();
        let start = Instant::now();
        let e = client
            .request(Method::POST, "/x", Body::Empty, Retry::Idempotent)
            .unwrap_err();
        assert_eq!(e.errno(), libc::ENOSPC, "{e}");
        assert!(
            start.elapsed() >= Duration::from_millis(1400),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn one_node_saying_the_cluster_is_full_decides_a_mixed_round() {
        #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
        let _ = rustls::crypto::ring::default_provider().install_default();
        let full = node(
            "503 Service Unavailable",
            r#"{"code":"no_space","cluster_full":true}"#,
        );
        // A replica that stopped on its own disk: `no_space` without the flag.
        let stopped = node("503 Service Unavailable", r#"{"code":"no_space"}"#);
        let client = Client::new(ClientConfig {
            retry_for: Duration::from_secs(20),
            full_grace: Duration::from_millis(300),
            ..ClientConfig::new(vec![full, stopped])
        })
        .unwrap();
        let start = Instant::now();
        let e = client
            .request(Method::POST, "/x", Body::Empty, Retry::Idempotent)
            .unwrap_err();
        assert_eq!(e.errno(), libc::ENOSPC, "{e}");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn full_after_an_unknown_outcome_is_eio_not_enospc() {
        #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
        let _ = rustls::crypto::ring::default_provider().install_default();
        let full = node(
            "503 Service Unavailable",
            r#"{"code":"no_space","cluster_full":true}"#,
        );
        // A timed-out proposal: it may have committed.
        let unknown = node("503 Service Unavailable", r#"{"code":"unavailable"}"#);
        let client = Client::new(ClientConfig {
            retry_for: Duration::from_secs(20),
            full_grace: Duration::from_millis(300),
            ..ClientConfig::new(vec![unknown, full])
        })
        .unwrap();
        let e = client
            .request(Method::POST, "/x", Body::Empty, Retry::Idempotent)
            .unwrap_err();
        assert_eq!(e.errno(), libc::EIO, "{e}");
    }

    #[test]
    fn definite_refusals_do_not_make_full_ambiguous() {
        #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
        let _ = rustls::crypto::ring::default_provider().install_default();
        let full = node(
            "503 Service Unavailable",
            r#"{"code":"no_space","cluster_full":true}"#,
        );
        let follower = node("421 Misdirected Request", r#"{"code":"not_leader"}"#);
        let client = Client::new(ClientConfig {
            retry_for: Duration::from_secs(20),
            full_grace: Duration::from_millis(200),
            ..ClientConfig::new(vec![follower, full])
        })
        .unwrap();
        let e = client
            .request(Method::POST, "/x", Body::Empty, Retry::Idempotent)
            .unwrap_err();
        assert_eq!(e.errno(), libc::ENOSPC, "{e}");
    }

    const FULL: &str = r#"{"code":"no_space","cluster_full":true}"#;

    /// The errno of a write to `endpoints` that gives up after the full-cluster grace.
    fn write_errno(endpoints: Vec<String>) -> i32 {
        #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
        let _ = rustls::crypto::ring::default_provider().install_default();
        let client = Client::new(ClientConfig {
            retry_for: Duration::from_secs(20),
            full_grace: Duration::from_millis(300),
            ..ClientConfig::new(endpoints)
        })
        .unwrap();
        client
            .request(Method::PUT, "/x", Body::Empty, Retry::Idempotent)
            .unwrap_err()
            .errno()
    }

    /// An address nothing listens on: connections to it are refused.
    fn stopped_node() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    }

    /// A node that reads each request, writes `answer` and closes the connection.
    fn node_cut_off(answer: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut request = Vec::new();
                let mut chunk = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => request.extend_from_slice(&chunk[..n]),
                    }
                }
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        url
    }

    #[test]
    fn a_stopped_node_does_not_turn_a_full_cluster_into_eio() {
        let full = node("503 Service Unavailable", FULL);
        assert_eq!(write_errno(vec![stopped_node(), full]), libc::ENOSPC);
    }

    #[test]
    fn too_few_replicas_is_a_definite_refusal() {
        let short = node("503 Service Unavailable", r#"{"code":"no_replicas"}"#);
        let full = node("503 Service Unavailable", FULL);
        assert_eq!(write_errno(vec![short, full]), libc::ENOSPC);
    }

    #[test]
    fn too_few_replicas_alone_is_eio() {
        #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
        let _ = rustls::crypto::ring::default_provider().install_default();
        let short = node("503 Service Unavailable", r#"{"code":"no_replicas"}"#);
        let client = Client::new(ClientConfig {
            retry_for: Duration::from_millis(200),
            ..ClientConfig::new(vec![short])
        })
        .unwrap();
        let e = client
            .request(Method::PUT, "/x", Body::Empty, Retry::Idempotent)
            .unwrap_err();
        assert_eq!(e.errno(), libc::EIO, "{e}");
    }

    /// The node took the request and answered nothing: it may have applied it.
    #[test]
    fn an_unanswered_request_keeps_a_full_cluster_eio() {
        let silent = node_cut_off("");
        let full = node("503 Service Unavailable", FULL);
        assert_eq!(write_errno(vec![silent, full]), libc::EIO);
    }

    /// The status arrived and the body did not: the handler is done, and may have applied it.
    #[test]
    fn a_truncated_answer_keeps_a_full_cluster_eio() {
        let cut = node_cut_off("HTTP/1.1 200 OK\r\ncontent-length: 9\r\n\r\n{");
        let full = node("503 Service Unavailable", FULL);
        assert_eq!(write_errno(vec![cut, full]), libc::EIO);
    }

    /// A node whose status requests are answered with `status` (nothing at all when `None`,
    /// like a frozen process) and whose other requests are answered with `answer` after
    /// `after` (never when `None`).
    fn slow_node(status: Option<&'static str>, answer: Option<(Duration, &'static str)>) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                thread::spawn(move || {
                    let mut request = Vec::new();
                    let mut chunk = [0u8; 1024];
                    while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => return,
                            Ok(n) => request.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let reply = if request.starts_with(b"GET /v1/status ") {
                        status.map(|s| (Duration::ZERO, s))
                    } else {
                        answer
                    };
                    let Some((after, body)) = reply else {
                        // Holds the connection open and says nothing.
                        thread::sleep(Duration::from_secs(60));
                        return;
                    };
                    thread::sleep(after);
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                });
            }
        });
        url
    }

    const LEADS: &str = r#"{"metadata_groups":[{"group":0,"role":"leader"}]}"#;
    const FOLLOWS: &str = r#"{"metadata_groups":[{"group":0,"role":"follower"}]}"#;

    fn watched(endpoints: Vec<String>, request_timeout: Duration) -> Client {
        #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
        let _ = rustls::crypto::ring::default_provider().install_default();
        Client::new(ClientConfig {
            retry_for: Duration::from_secs(1),
            hung_after: Duration::from_millis(200),
            request_timeout,
            ..ClientConfig::new(endpoints)
        })
        .unwrap()
    }

    fn ask(client: &Client, method: Method) -> (Result<Vec<u8>, Error>, Duration) {
        let began = Instant::now();
        let answer = client.request(method, "/x", Body::Bytes(b"data"), Retry::Idempotent);
        (answer, began.elapsed())
    }

    #[test]
    fn a_frozen_leader_is_left_once_another_node_leads() {
        let frozen = slow_node(None, None);
        let leader = slow_node(Some(LEADS), Some((Duration::ZERO, "new")));
        let client = watched(vec![frozen, leader], Duration::from_secs(60));
        for method in [Method::GET, Method::PUT] {
            client.prefer(0);
            let (answer, took) = ask(&client, method);
            assert_eq!(answer.unwrap(), b"new");
            assert!(took < Duration::from_secs(10), "{took:?}");
            assert_eq!(client.preferred(), 1);
        }
    }

    /// It may yet do what it was asked: sending that elsewhere too could apply it out of order.
    #[test]
    fn a_slow_node_that_answers_status_is_waited_for() {
        let slow = slow_node(Some(LEADS), Some((Duration::from_millis(900), "slow")));
        let other = slow_node(Some(LEADS), Some((Duration::ZERO, "other")));
        let client = watched(vec![slow, other], Duration::from_secs(60));
        assert_eq!(ask(&client, Method::PUT).0.unwrap(), b"slow");
    }

    #[test]
    fn a_silent_node_is_waited_for_while_nobody_else_leads() {
        let silent = slow_node(None, Some((Duration::from_millis(900), "late")));
        let follower = slow_node(Some(FOLLOWS), Some((Duration::ZERO, "other")));
        let client = watched(vec![silent, follower], Duration::from_secs(60));
        assert_eq!(ask(&client, Method::PUT).0.unwrap(), b"late");
    }

    #[test]
    fn sending_threads_are_reused() {
        let senders = Senders::default();
        let (done, finished) = mpsc::channel();
        for _ in 0..20 {
            let done = done.clone();
            senders.run(Box::new(move || done.send(thread::current().id()).unwrap()));
            finished.recv().unwrap();
            while senders.idle.lock().unwrap().is_empty() {
                thread::yield_now();
            }
        }
        assert_eq!(senders.next.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn encodes_query_values() {
        assert_eq!(encode("a b/é+"), "a%20b%2F%C3%A9%2B");
        assert_eq!(encode("plain-name_1.txt"), "plain-name_1.txt");
    }
}
