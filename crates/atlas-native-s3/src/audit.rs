// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! The audit log: one JSON object per line for every request (`docs/NATIVE_S3_ACCESS.md`).
//!
//! A record is filled in as the request passes through the gateway and written when the response
//! is ready. It has no field for a header, a query string, a secret key, a signature or a token,
//! so none of them can reach the log; of the query and headers only version ids are taken.

use crate::{metrics::Metrics, sse::SecureTransport};
use std::{
    future::Future,
    io::Write,
    net::IpAddr,
    path::Path,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::Instant,
};

use http::{Request, Response};
use hyper::body::Incoming;
use s3s::{service::S3Service, Body, HttpError};
use serde::Serialize;
use time::{format_description::well_known::Rfc3339, OffsetDateTime};

/// How a connection arrived; policy conditions and audit records use it.
#[derive(Debug, Clone, Copy)]
pub struct ConnInfo {
    pub peer: Option<IpAddr>,
    pub tls: bool,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct Entry {
    pub time: String,
    pub request_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_ip: Option<IpAddr>,
    pub method: String,
    /// The URL path, without the query string.
    pub path: String,
    /// The access key, or `role:<name>`; absent when the request did not authenticate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub principal: Option<String>,
    /// The temporary access key in use, or issued.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The web identity's `sub` and `iss`, on `AssumeRoleWithWebIdentity`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operation: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bucket: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copy_source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// The version the request named or, if it named none, the one the response names: the
    /// version written or read, or the delete marker made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    /// The version of the source that was copied.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copy_source_version_id: Option<String>,
    /// A delete made a delete marker, `version_id`, rather than removing a version.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub delete_marker: bool,
    /// What happened to each key of a `DeleteObjects`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub objects: Vec<ObjectOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// `allowed`, `denied`, `error` or `aborted` (the client went away first).
    pub result: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ObjectOutcome {
    pub key: String,
    pub result: String,
    /// The version the request named, or the delete marker made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    /// `version_id` is a delete marker this request made.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub delete_marker: bool,
}

/// `id` if it has the shape of a version id. Ids come from clients, and nothing else they might
/// put there is recorded.
pub(crate) fn version_id(id: &str) -> Option<String> {
    (id == "null" || (id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())))
        .then(|| id.to_string())
}

impl Entry {
    /// Takes the versions that the response's headers name.
    fn answered(&mut self, headers: &http::HeaderMap) {
        let header = |name| headers.get(name).and_then(|v| v.to_str().ok());
        self.copy_source_version_id = header("x-amz-copy-source-version-id").and_then(version_id);
        // A request that named a version keeps it; its delete made no marker.
        if self.version_id.is_none() {
            self.version_id = header("x-amz-version-id").and_then(version_id);
            self.delete_marker =
                self.method == "DELETE" && header("x-amz-delete-marker") == Some("true");
        }
    }
}

/// The record of one request, carried in its extensions.
#[derive(Debug, Clone, Default)]
pub struct Trail(Arc<Mutex<Entry>>);

impl Trail {
    pub fn lock(&self) -> MutexGuard<'_, Entry> {
        // A record is plain data, so one left by a panicking thread is still worth writing.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Changes the request's record, if it has one.
pub(crate) fn note(ext: &http::Extensions, f: impl FnOnce(&mut Entry)) {
    if let Some(t) = ext.get::<Trail>() {
        f(&mut t.lock());
    }
}

/// Where records go. A record that cannot be written is reported in the gateway's own log; the
/// request is still served.
#[derive(Clone)]
pub struct AuditLog(Arc<Mutex<Box<dyn Write + Send>>>, Arc<AtomicU64>);

impl AuditLog {
    pub fn new(to: impl Write + Send + 'static) -> Self {
        Self(Arc::new(Mutex::new(Box::new(to))), Arc::default())
    }

    /// Records that could not be written, so far.
    pub fn failures(&self) -> u64 {
        self.1.load(Ordering::Relaxed)
    }

    /// Appends to `path`, or writes to standard output for `-`.
    pub fn open(path: &Path) -> std::io::Result<Self> {
        if path == Path::new("-") {
            return Ok(Self::new(std::io::stdout()));
        }
        let mut options = std::fs::OpenOptions::new();
        options.append(true).create(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o640);
        Ok(Self::new(options.open(path)?))
    }

    pub fn write(&self, entry: &Entry) {
        let Ok(mut line) = serde_json::to_vec(entry) else {
            return;
        };
        line.push(b'\n');
        let mut to = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Err(e) = to.write_all(&line).and_then(|()| to.flush()) {
            self.1.fetch_add(1, Ordering::Relaxed);
            tracing::error!(error = %e, request_id = %entry.request_id, "audit record lost");
        }
    }
}

pub(crate) fn now() -> String {
    OffsetDateTime::now_utc()
        .format(&Rfc3339)
        .unwrap_or_default()
}

fn result_of(status: u16) -> &'static str {
    match status {
        200..=399 => "allowed",
        401 | 403 => "denied",
        _ => "error",
    }
}

/// Writes the record when dropped, so a request whose connection closes early is recorded too.
struct Pending {
    log: Option<AuditLog>,
    trail: Trail,
    status: Option<u16>,
    metrics: Option<Arc<Metrics>>,
    started: Instant,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if let Some(metrics) = &self.metrics {
            let operation = self.trail.lock().operation.clone();
            metrics.request(operation.as_deref(), self.status, self.started.elapsed());
        }
        let Some(log) = &self.log else { return };
        let mut entry = self.trail.lock().clone();
        entry.time = now();
        entry.status = self.status;
        entry.result = self.status.map_or("aborted", result_of);
        log.write(&entry);
    }
}

/// The S3 service of one connection: tells each request how it arrived, audits and counts it.
#[derive(Clone)]
pub struct Front {
    service: S3Service,
    conn: ConnInfo,
    log: Option<AuditLog>,
    metrics: Option<Arc<Metrics>>,
}

impl Front {
    pub fn new(service: S3Service, conn: ConnInfo, log: Option<AuditLog>) -> Self {
        Self {
            service,
            conn,
            log,
            metrics: None,
        }
    }

    /// Counts requests and the bytes of their bodies in `metrics`.
    pub fn with_metrics(mut self, metrics: Option<Arc<Metrics>>) -> Self {
        self.metrics = metrics;
        self
    }
}

impl hyper::service::Service<Request<Incoming>> for Front {
    type Response = Response<Body>;
    type Error = HttpError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn call(&self, mut req: Request<Incoming>) -> Self::Future {
        // Customer encryption keys are only taken over the gateway's own TLS.
        if self.conn.tls {
            req.extensions_mut().insert(SecureTransport);
        }
        let trail = Trail::default();
        {
            let mut e = trail.lock();
            e.request_id = uuid::Uuid::new_v4().to_string();
            e.source_ip = self.conn.peer.map(|p| p.to_canonical());
            e.method = req.method().to_string();
            e.path = req.uri().path().to_string();
            // The one query parameter recorded, so that a refused request names it too.
            e.version_id = req.uri().query().and_then(|q| {
                form_urlencoded::parse(q.as_bytes())
                    .find(|(k, _)| k == "versionId")
                    .and_then(|(_, v)| version_id(&v))
            });
        }
        req.extensions_mut().insert(self.conn);
        req.extensions_mut().insert(trail.clone());
        let mut pending = Pending {
            log: self.log.clone(),
            trail,
            status: None,
            metrics: self.metrics.clone(),
            started: Instant::now(),
        };
        let response: Self::Future = match self.metrics.clone() {
            None => Box::pin(hyper::service::Service::call(&self.service, req)),
            Some(m) => {
                let service = self.service.clone();
                let req = crate::metrics::count_request(req, m.clone());
                Box::pin(async move {
                    let res = service.call(req).await;
                    res.map(|r| crate::metrics::count_response(r, m))
                })
            }
        };
        Box::pin(async move {
            let r = response.await;
            if let Ok(r) = &r {
                pending.trail.lock().answered(r.headers());
            }
            pending.status = Some(r.as_ref().map_or(500, |r| r.status().as_u16()));
            drop(pending);
            r
        })
    }
}
