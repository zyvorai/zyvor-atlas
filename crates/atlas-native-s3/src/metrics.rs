// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Prometheus metrics (`docs/NATIVE_S3.md`, "Metrics"), served on their own listener and only
//! with `--metrics-listen`.
//!
//! Every label value is one of a fixed set or comes from the gateway's configuration (bucket
//! names, notification destination ids). Object keys, access keys, paths, addresses and URLs are
//! never labels.

use std::{
    collections::BTreeMap,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard, PoisonError,
    },
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use atlas_native::metrics::{Histogram, PromText};
use bytes::Bytes;
use http::{header, Method, Request, Response, StatusCode};
use hyper::body::{Body as HttpBody, Frame, Incoming, SizeHint};
use hyper_util::{
    rt::{TokioExecutor, TokioIo, TokioTimer},
    server::conn::auto::Builder as ConnBuilder,
};
use s3s::Body;
use tokio::net::TcpListener;

use crate::{audit::AuditLog, lifecycle::Report, notify::Notifier, store::Bucket};

/// The status classes of a request; `aborted`: the client went away before the response.
const CLASSES: [&str; 6] = ["1xx", "2xx", "3xx", "4xx", "5xx", "aborted"];

/// What one lifecycle pass came to.
#[derive(Debug, Clone, Copy)]
pub enum Pass {
    Done(Report),
    Failed,
    Panicked,
}

#[derive(Default)]
struct Operation {
    classes: [u64; CLASSES.len()],
    latency: Histogram,
}

#[derive(Default)]
struct Passes {
    ok: u64,
    failed: u64,
    panicked: u64,
    total: Report,
    /// Unix seconds; 0 until a pass has succeeded.
    last_success: u64,
}

/// What the gateway counts itself; the rest is read from its parts at each scrape.
#[derive(Default)]
pub struct Metrics {
    operations: Mutex<BTreeMap<String, Operation>>,
    bytes_in: AtomicU64,
    bytes_out: AtomicU64,
    /// Per bucket; `None` when no lifecycle pass runs.
    lifecycle: Mutex<Option<(bool, BTreeMap<String, Passes>)>>,
}

/// A counter is plain data, so one left by a panicking thread is still worth serving.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Metrics {
    /// Counts one request. `operation` must be an S3 operation name (a fixed set), or `None` for
    /// a request refused before one was established.
    pub fn request(&self, operation: Option<&str>, status: Option<u16>, took: Duration) {
        let operation = operation.unwrap_or("unknown");
        let class = status.map_or(5, |s| usize::from(s / 100).clamp(1, 5) - 1);
        let mut all = lock(&self.operations);
        if !all.contains_key(operation) {
            all.insert(operation.to_owned(), Operation::default());
        }
        if let Some(o) = all.get_mut(operation) {
            o.classes[class] += 1;
            o.latency.observe(took);
        }
    }

    /// Says that lifecycle passes run over `buckets`, so that their series start at zero.
    pub fn lifecycle_enabled<'a>(&self, buckets: impl Iterator<Item = &'a str>, dry_run: bool) {
        let buckets = buckets.map(|b| (b.to_owned(), Passes::default()));
        *lock(&self.lifecycle) = Some((dry_run, buckets.collect()));
    }

    pub fn lifecycle_pass(&self, bucket: &str, pass: Pass) {
        let mut guard = lock(&self.lifecycle);
        let Some(p) = guard.as_mut().and_then(|(_, all)| all.get_mut(bucket)) else {
            return;
        };
        match pass {
            Pass::Failed => p.failed += 1,
            Pass::Panicked => p.panicked += 1,
            Pass::Done(r) => {
                p.ok += 1;
                p.last_success = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |d| d.as_secs());
                let t = &mut p.total;
                t.expired += r.expired;
                t.expired_bytes += r.expired_bytes;
                t.delete_markers += r.delete_markers;
                t.noncurrent_expired += r.noncurrent_expired;
                t.noncurrent_bytes += r.noncurrent_bytes;
                t.expired_delete_markers += r.expired_delete_markers;
                t.aborted_uploads += r.aborted_uploads;
                t.locked += r.locked;
                t.changed += r.changed;
                t.failed += r.failed;
            }
        }
    }

    /// The exposition text. Takes no lock that a request holds while doing I/O.
    pub fn render<'a>(
        &self,
        buckets: impl Iterator<Item = &'a Arc<Bucket>>,
        notifier: Option<&Notifier>,
        audit: Option<&AuditLog>,
    ) -> String {
        let mut p = PromText::new();
        self.render_requests(&mut p);
        render_direct(&mut p, &buckets.collect::<Vec<_>>());
        self.render_lifecycle(&mut p);
        if let Some(n) = notifier {
            render_notifications(&mut p, n);
        }
        if let Some(a) = audit {
            p.single(
                "atlas_s3_audit_write_failures_total",
                "counter",
                "Audit records that could not be written.",
                a.failures(),
            );
        }
        p.finish()
    }

    fn render_requests(&self, p: &mut PromText) {
        let all = lock(&self.operations);
        let name = "atlas_s3_requests_total";
        p.family(
            name,
            "counter",
            "S3 requests by operation and status class.",
        );
        for (op, o) in all.iter() {
            for (class, n) in CLASSES.iter().zip(o.classes) {
                if n > 0 {
                    p.sample(name, &[("operation", op), ("status", class)], n);
                }
            }
        }
        let name = "atlas_s3_request_duration_seconds";
        p.family(
            name,
            "histogram",
            "Time from a request's headers to its response's headers.",
        );
        for (op, o) in all.iter() {
            p.histogram(name, &[("operation", op)], &o.latency.snapshot());
        }
        p.single(
            "atlas_s3_request_bytes_total",
            "counter",
            "Request body bytes read from clients.",
            self.bytes_in.load(Ordering::Relaxed),
        );
        p.single(
            "atlas_s3_response_bytes_total",
            "counter",
            "Response body bytes handed to connections.",
            self.bytes_out.load(Ordering::Relaxed),
        );
    }

    fn render_lifecycle(&self, p: &mut PromText) {
        let guard = lock(&self.lifecycle);
        let Some((dry_run, all)) = guard.as_ref() else {
            return;
        };
        p.single(
            "atlas_s3_lifecycle_dry_run",
            "gauge",
            "1 if passes only count what they would do.",
            u8::from(*dry_run),
        );
        let name = "atlas_s3_lifecycle_passes_total";
        p.family(name, "counter", "Lifecycle passes by result.");
        for (bucket, s) in all {
            for (result, n) in [("ok", s.ok), ("failed", s.failed), ("panicked", s.panicked)] {
                p.sample(name, &[("bucket", bucket), ("result", result)], n);
            }
        }
        let name = "atlas_s3_lifecycle_actions_total";
        p.family(
            name,
            "counter",
            "What completed passes did, or would have done in a dry run.",
        );
        for (bucket, s) in all {
            let t = &s.total;
            for (action, n) in [
                ("expired", t.expired),
                ("delete_marker", t.delete_markers),
                ("noncurrent_expired", t.noncurrent_expired),
                ("expired_delete_marker", t.expired_delete_markers),
                ("aborted_upload", t.aborted_uploads),
                ("locked", t.locked),
                ("changed", t.changed),
                ("failed", t.failed),
            ] {
                p.sample(name, &[("bucket", bucket), ("action", action)], n);
            }
        }
        let name = "atlas_s3_lifecycle_expired_bytes_total";
        p.family(
            name,
            "counter",
            "Bytes of the objects and versions completed passes expired.",
        );
        for (bucket, s) in all {
            let bytes = s.total.expired_bytes + s.total.noncurrent_bytes;
            p.sample(name, &[("bucket", bucket)], bytes);
        }
        let name = "atlas_s3_lifecycle_last_success_timestamp_seconds";
        p.family(
            name,
            "gauge",
            "When the last successful pass ended; 0 if none has.",
        );
        for (bucket, s) in all {
            p.sample(name, &[("bucket", bucket)], s.last_success);
        }
    }
}

fn render_direct(p: &mut PromText, buckets: &[&Arc<Bucket>]) {
    let name = "atlas_s3_direct_read_fallbacks_total";
    p.family(
        name,
        "counter",
        "Direct reads that fell back to the metadata leader.",
    );
    for b in buckets {
        p.sample(name, &[("bucket", &b.name)], b.ops.direct_fallbacks());
    }
    let name = "atlas_s3_direct_writes_total";
    p.family(
        name,
        "counter",
        "Runs of extents written straight to the data nodes.",
    );
    for b in buckets {
        p.sample(name, &[("bucket", &b.name)], b.ops.direct_write_counts().0);
    }
    let name = "atlas_s3_direct_write_fallbacks_total";
    p.family(
        name,
        "counter",
        "Direct writes that fell back to the metadata leader.",
    );
    for b in buckets {
        p.sample(name, &[("bucket", &b.name)], b.ops.direct_write_counts().1);
    }
}

fn render_notifications(p: &mut PromText, notifier: &Notifier) {
    let all = notifier.stats();
    for (name, kind, help, value) in [
        (
            "atlas_s3_notifications_queued",
            "gauge",
            "Events waiting in a destination's queue (not the one being sent).",
            0,
        ),
        (
            "atlas_s3_notifications_delivered_total",
            "counter",
            "Events a webhook accepted.",
            1,
        ),
        (
            "atlas_s3_notifications_dropped_total",
            "counter",
            "Events lost to a full queue or given up after the attempts.",
            2,
        ),
    ] {
        p.family(name, kind, help);
        for d in &all {
            let labels = [("destination", d.id.as_str()), ("bucket", &d.bucket)];
            p.sample(name, &labels, [d.queued, d.delivered, d.dropped][value]);
        }
    }
}

/// A body whose data is counted as it passes.
struct Counted<B> {
    inner: B,
    metrics: Arc<Metrics>,
    count: fn(&Metrics) -> &AtomicU64,
}

impl<B: HttpBody<Data = Bytes> + Unpin> HttpBody for Counted<B> {
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, B::Error>>> {
        let this = self.get_mut();
        let poll = Pin::new(&mut this.inner).poll_frame(cx);
        if let Poll::Ready(Some(Ok(frame))) = &poll {
            if let Some(data) = frame.data_ref() {
                (this.count)(&this.metrics).fetch_add(data.len() as u64, Ordering::Relaxed);
            }
        }
        poll
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

pub(crate) fn count_request(req: Request<Incoming>, metrics: Arc<Metrics>) -> Request<Body> {
    req.map(|inner| {
        Body::http_body(Counted {
            inner,
            metrics,
            count: |m| &m.bytes_in,
        })
    })
}

pub(crate) fn count_response(res: Response<Body>, metrics: Arc<Metrics>) -> Response<Body> {
    res.map(|inner| {
        Body::http_body(Counted {
            inner,
            metrics,
            count: |m| &m.bytes_out,
        })
    })
}

fn answer(method: &Method, path: &str, page: &dyn Fn() -> String) -> Response<Body> {
    let plain = |status: StatusCode, content_type: &'static str, text: String| {
        let mut r = Response::new(Body::from(text));
        *r.status_mut() = status;
        r.headers_mut().insert(
            header::CONTENT_TYPE,
            header::HeaderValue::from_static(content_type),
        );
        r
    };
    if path != "/metrics" {
        plain(StatusCode::NOT_FOUND, "text/plain", "not found\n".into())
    } else if method != Method::GET && method != Method::HEAD {
        plain(
            StatusCode::METHOD_NOT_ALLOWED,
            "text/plain",
            "use GET\n".into(),
        )
    } else {
        plain(StatusCode::OK, "text/plain; version=0.0.4", page())
    }
}

/// Answers `GET /metrics` with `page()` on `listener`, until the task is dropped. Plain HTTP
/// without authentication: the operator chooses where it listens.
pub async fn serve(listener: TcpListener, page: Arc<dyn Fn() -> String + Send + Sync>) {
    let mut http = ConnBuilder::new(TokioExecutor::new());
    // With a timer, a client that never finishes its headers is dropped.
    http.http1().timer(TokioTimer::new());
    loop {
        let socket = match listener.accept().await {
            Ok((socket, _)) => socket,
            Err(e) => {
                tracing::warn!(error = %e, "metrics accept failed");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let (http, page) = (http.clone(), page.clone());
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |req: Request<Incoming>| {
                let res = answer(req.method(), req.uri().path(), &*page);
                async move { Ok::<_, std::convert::Infallible>(res) }
            });
            let _ = http.serve_connection(TokioIo::new(socket), service).await;
        });
    }
}
