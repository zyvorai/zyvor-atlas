// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Bucket event notifications to webhooks (`docs/NATIVE_S3.md`, "Event notifications"). Off
//! unless the operator passes a notifications file.
//!
//! The file is the allowlist: it is the only place a destination URL can come from. No S3 request
//! can add or change one, redirects are not followed and proxy variables are ignored, so a tenant
//! cannot make the gateway call an address of their choosing.
//!
//! Delivery is best effort. Each destination has a bounded in-memory queue drained by one task; an
//! event is lost if the queue is full, if every attempt fails, or if the process stops first, and
//! it is delivered twice if a webhook accepts it but the answer is lost.

use std::{
    collections::BTreeSet,
    fmt,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use reqwest::{redirect, StatusCode, Url};
use ring::hmac;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::{sync::mpsc, task::JoinHandle};

const MAX_DESTINATIONS: usize = 64;
const MAX_QUEUE: usize = 100_000;
const FIRST_BACKOFF: Duration = Duration::from_secs(1);
const MAX_BACKOFF: Duration = Duration::from_secs(60);

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NotificationsSpec {
    pub destinations: Vec<DestinationSpec>,
    /// Events each destination holds while it is slow or down; more are dropped.
    #[serde(default = "default_queue")]
    pub queue_capacity: usize,
    /// Attempts per event, the first included.
    #[serde(default = "default_attempts")]
    pub max_attempts: u32,
    /// Time allowed for one attempt.
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
}

fn default_queue() -> usize {
    1000
}

fn default_attempts() -> u32 {
    8
}

fn default_timeout() -> u64 {
    10
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DestinationSpec {
    /// Sent as `configurationId`, and names the destination in logs (URLs are never logged).
    pub id: String,
    pub url: String,
    pub bucket: String,
    /// `s3:ObjectCreated:*`, `s3:ObjectCreated:Put`, `s3:ObjectCreated:Copy`,
    /// `s3:ObjectCreated:CompleteMultipartUpload`, `s3:ObjectRemoved:*` or
    /// `s3:ObjectRemoved:Delete`.
    pub events: Vec<String>,
    #[serde(default)]
    pub prefix: String,
    #[serde(default)]
    pub suffix: String,
    /// HMAC-SHA256 key the webhook checks signatures with.
    pub secret: String,
    /// Permit a plain `http://` URL.
    #[serde(default)]
    pub allow_http: bool,
}

impl fmt::Debug for DestinationSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The URL may carry a token, so it is as secret as the key.
        f.debug_struct("DestinationSpec")
            .field("id", &self.id)
            .field("bucket", &self.bucket)
            .field("events", &self.events)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Event {
    Put,
    Copy,
    CompleteMultipartUpload,
    Delete,
}

impl Event {
    const ALL: [Self; 4] = [
        Self::Put,
        Self::Copy,
        Self::CompleteMultipartUpload,
        Self::Delete,
    ];

    /// The `eventName` of a record.
    pub fn name(self) -> &'static str {
        match self {
            Self::Put => "ObjectCreated:Put",
            Self::Copy => "ObjectCreated:Copy",
            Self::CompleteMultipartUpload => "ObjectCreated:CompleteMultipartUpload",
            Self::Delete => "ObjectRemoved:Delete",
        }
    }

    fn matching(filter: &str) -> Vec<Self> {
        let Some(filter) = filter.strip_prefix("s3:") else {
            return Vec::new();
        };
        Self::ALL
            .into_iter()
            .filter(|e| match filter.strip_suffix('*') {
                Some(family) if family.ends_with(':') => e.name().starts_with(family),
                _ => e.name() == filter,
            })
            .collect()
    }
}

struct Message {
    id: String,
    body: Bytes,
}

struct Route {
    id: String,
    bucket: String,
    events: BTreeSet<Event>,
    prefix: String,
    suffix: String,
    /// `None` once shutting down.
    queue: Mutex<Option<mpsc::Sender<Message>>>,
    delivered: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
}

struct Target {
    id: String,
    url: Url,
    key: hmac::Key,
    attempts: u32,
    delivered: Arc<AtomicU64>,
    dropped: Arc<AtomicU64>,
}

/// One destination's counts.
pub(crate) struct DestinationStats {
    pub id: String,
    pub bucket: String,
    pub queued: u64,
    pub delivered: u64,
    pub dropped: u64,
}

pub struct Notifier {
    routes: Vec<Route>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

fn url(spec: &DestinationSpec) -> Result<Url, String> {
    let bad = |why: &str| Err(format!("notification destination {}: {why}", spec.id));
    let Ok(url) = Url::parse(&spec.url) else {
        return bad("the URL is not valid");
    };
    match url.scheme() {
        "https" => {}
        "http" if spec.allow_http => {}
        "http" => return bad("a plain http URL needs \"allow_http\": true"),
        _ => return bad("the URL must be http or https"),
    }
    if url.host_str().is_none_or(str::is_empty) {
        return bad("the URL has no host");
    }
    if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
        return bad("the URL must not hold a user, password or fragment");
    }
    Ok(url)
}

impl Notifier {
    /// Checks the file against the served `buckets` and starts one delivery task per destination.
    /// Needs a Tokio runtime.
    pub fn start(spec: NotificationsSpec, buckets: &BTreeSet<&str>) -> Result<Arc<Self>, String> {
        if spec.destinations.len() > MAX_DESTINATIONS {
            return Err(format!("at most {MAX_DESTINATIONS} destinations"));
        }
        if !(1..=MAX_QUEUE).contains(&spec.queue_capacity) {
            return Err(format!("queue_capacity is 1-{MAX_QUEUE}"));
        }
        if !(1..=100).contains(&spec.max_attempts) || !(1..=300).contains(&spec.timeout_secs) {
            return Err("max_attempts is 1-100 and timeout_secs 1-300".into());
        }
        let client = reqwest::Client::builder()
            .redirect(redirect::Policy::none())
            .no_proxy()
            .timeout(Duration::from_secs(spec.timeout_secs))
            .build()
            .map_err(|e| format!("notification client: {e}"))?;
        let mut ids = BTreeSet::new();
        let (mut routes, mut targets) = (Vec::new(), Vec::new());
        for d in &spec.destinations {
            let fail = |why: String| Err(format!("notification destination {}: {why}", d.id));
            if d.id.is_empty()
                || d.id.len() > 128
                || !d
                    .id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
            {
                return Err("destination ids are 1-128 letters, digits, `.`, `_` or `-`".into());
            }
            if !ids.insert(d.id.as_str()) {
                return fail("listed twice".into());
            }
            if !buckets.contains(d.bucket.as_str()) {
                return fail(format!("bucket {} is not configured", d.bucket));
            }
            if !(16..=256).contains(&d.secret.len()) {
                return fail("secrets are 16-256 bytes".into());
            }
            let mut events = BTreeSet::new();
            for filter in &d.events {
                let matched = Event::matching(filter);
                if matched.is_empty() {
                    return fail(format!("event {filter:?} is not supported"));
                }
                events.extend(matched);
            }
            if events.is_empty() {
                return fail("no events".into());
            }
            let delivered = Arc::new(AtomicU64::new(0));
            let dropped = Arc::new(AtomicU64::new(0));
            let (tx, rx) = mpsc::channel(spec.queue_capacity);
            targets.push((
                Target {
                    id: d.id.clone(),
                    url: url(d)?,
                    key: hmac::Key::new(hmac::HMAC_SHA256, d.secret.as_bytes()),
                    attempts: spec.max_attempts,
                    delivered: delivered.clone(),
                    dropped: dropped.clone(),
                },
                rx,
            ));
            routes.push(Route {
                id: d.id.clone(),
                bucket: d.bucket.clone(),
                events,
                prefix: d.prefix.clone(),
                suffix: d.suffix.clone(),
                queue: Mutex::new(Some(tx)),
                delivered,
                dropped,
            });
        }
        // Spawn only once the whole file is known to be good.
        let workers = targets
            .into_iter()
            .map(|(target, rx)| tokio::spawn(deliver(client.clone(), target, rx)))
            .collect();
        Ok(Arc::new(Self {
            routes,
            workers: Mutex::new(workers),
        }))
    }

    /// The notice to send once a change to `key` has happened, if any destination wants it.
    pub(crate) fn watch(
        self: &Arc<Self>,
        bucket: &str,
        key: &str,
        event: Event,
        principal: &str,
    ) -> Option<Notice> {
        let routes: Vec<usize> = self
            .routes
            .iter()
            .enumerate()
            .filter(|(_, r)| {
                r.bucket == bucket
                    && r.events.contains(&event)
                    && key.starts_with(&r.prefix)
                    && key.ends_with(&r.suffix)
            })
            .map(|(i, _)| i)
            .collect();
        (!routes.is_empty()).then(|| Notice {
            notifier: self.clone(),
            routes,
            bucket: bucket.to_owned(),
            key: key.to_owned(),
            event,
            principal: principal.to_owned(),
        })
    }

    /// Events dropped so far, over all destinations.
    pub fn dropped(&self) -> u64 {
        self.routes
            .iter()
            .map(|r| r.dropped.load(Ordering::Relaxed))
            .sum()
    }

    pub(crate) fn stats(&self) -> Vec<DestinationStats> {
        self.routes
            .iter()
            .map(|r| DestinationStats {
                id: r.id.clone(),
                bucket: r.bucket.clone(),
                queued: r.queue.lock().ok().map_or(0, |q| {
                    q.as_ref()
                        .map_or(0, |tx| (tx.max_capacity() - tx.capacity()) as u64)
                }),
                delivered: r.delivered.load(Ordering::Relaxed),
                dropped: r.dropped.load(Ordering::Relaxed),
            })
            .collect()
    }

    /// Stops accepting events and gives the queued ones `grace` to be delivered.
    pub async fn shutdown(&self, grace: Duration) {
        for r in &self.routes {
            if let Ok(mut q) = r.queue.lock() {
                q.take();
            }
        }
        let workers = self
            .workers
            .lock()
            .map(|mut w| std::mem::take(&mut *w))
            .unwrap_or_default();
        let deadline = tokio::time::Instant::now() + grace;
        for mut w in workers {
            if tokio::time::timeout_at(deadline, &mut w).await.is_err() {
                w.abort();
                tracing::warn!("notifications still queued at shutdown were lost");
            }
        }
    }
}

/// One change some destination wants to hear about.
pub(crate) struct Notice {
    notifier: Arc<Notifier>,
    routes: Vec<usize>,
    bucket: String,
    key: String,
    event: Event,
    principal: String,
}

impl Notice {
    /// Queues the event without ever blocking. `object` is the size and ETag of what now exists
    /// (none for a removal).
    pub(crate) fn send(self, object: Option<(u64, &str)>) {
        let now = SystemTime::now();
        let id = uuid::Uuid::new_v4().to_string();
        for i in self.routes.iter().copied() {
            let route = &self.notifier.routes[i];
            let record = record(&self, &route.id, object, now, &id);
            let message = Message {
                id: id.clone(),
                body: Bytes::from(json!({ "Records": [record] }).to_string()),
            };
            let queued = route
                .queue
                .lock()
                .ok()
                .and_then(|q| q.as_ref().map(|tx| tx.try_send(message).is_ok()));
            if queued != Some(true) {
                let n = route.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                // The first, then every hundredth, so an outage cannot flood the log.
                if n % 100 == 1 {
                    tracing::warn!(destination = %route.id, dropped = n, "notification dropped: the queue is full or closed");
                }
            }
        }
    }
}

/// An event record in the layout AWS documents for S3 event notifications (version 2.1).
fn record(
    n: &Notice,
    configuration: &str,
    object: Option<(u64, &str)>,
    at: SystemTime,
    request: &str,
) -> Value {
    let nanos = at
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let t = time::OffsetDateTime::from(at);
    let mut o = json!({
        "key": encode_key(&n.key),
        "sequencer": format!("{nanos:016X}"),
    });
    if let Some((size, etag)) = object {
        o["size"] = json!(size);
        o["eTag"] = json!(etag);
    }
    json!({
        "eventVersion": "2.1",
        "eventSource": "atlas:s3",
        "awsRegion": "",
        "eventTime": format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
            t.year(), u8::from(t.month()), t.day(), t.hour(), t.minute(), t.second(), t.millisecond()
        ),
        "eventName": n.event.name(),
        "userIdentity": { "principalId": n.principal },
        "responseElements": { "x-amz-request-id": request },
        "s3": {
            "s3SchemaVersion": "1.0",
            "configurationId": configuration,
            "bucket": {
                "name": n.bucket,
                "arn": format!("arn:aws:s3:::{}", n.bucket),
            },
            "object": o,
        },
    })
}

/// Object keys are form encoded in event records: a space is `+`, `/` stays.
fn encode_key(key: &str) -> String {
    let mut out = String::with_capacity(key.len());
    for b in key.bytes() {
        if b.is_ascii_alphanumeric() || b"-._*/".contains(&b) {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `sha256=<hex>` of HMAC-SHA256 over `<timestamp>.<delivery id>.<body>`.
fn signature(key: &hmac::Key, timestamp: u64, id: &str, body: &[u8]) -> String {
    let mut ctx = hmac::Context::with_key(key);
    ctx.update(format!("{timestamp}.{id}.").as_bytes());
    ctx.update(body);
    format!("sha256={}", crate::store::hex(ctx.sign().as_ref()))
}

async fn deliver(client: reqwest::Client, t: Target, mut queue: mpsc::Receiver<Message>) {
    while let Some(m) = queue.recv().await {
        let mut backoff = FIRST_BACKOFF;
        for attempt in 1..=t.attempts {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let sent = client
                .post(t.url.clone())
                .header("content-type", "application/json")
                .header("x-atlas-delivery", &m.id)
                .header("x-atlas-timestamp", now.to_string())
                .header("x-atlas-signature", signature(&t.key, now, &m.id, &m.body))
                .body(m.body.clone())
                .send()
                .await;
            // `without_url`: the URL may carry a token.
            let (error, retry) = match sent {
                Ok(r) if r.status().is_success() => {
                    t.delivered.fetch_add(1, Ordering::Relaxed);
                    break;
                }
                Ok(r) => (format!("HTTP {}", r.status()), retryable(r.status())),
                Err(e) => (e.without_url().to_string(), true),
            };
            if !retry || attempt == t.attempts {
                let n = t.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                tracing::warn!(destination = %t.id, delivery = %m.id, attempt, %error, dropped = n, "notification given up");
                break;
            }
            tracing::debug!(destination = %t.id, delivery = %m.id, attempt, %error, "notification failed; retrying");
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(MAX_BACKOFF);
        }
    }
}

/// A redirect or a client error will not get better by asking again.
fn retryable(status: StatusCode) -> bool {
    status.is_server_error()
        || status == StatusCode::REQUEST_TIMEOUT
        || status == StatusCode::TOO_EARLY
        || status == StatusCode::TOO_MANY_REQUESTS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn destination(url: &str) -> DestinationSpec {
        DestinationSpec {
            id: "d1".into(),
            url: url.into(),
            bucket: "photos".into(),
            events: vec!["s3:ObjectCreated:*".into()],
            prefix: "in/".into(),
            suffix: ".jpg".into(),
            secret: "0123456789abcdef".into(),
            allow_http: false,
        }
    }

    fn spec(d: DestinationSpec) -> NotificationsSpec {
        NotificationsSpec {
            destinations: vec![d],
            queue_capacity: 1,
            max_attempts: 1,
            timeout_secs: 1,
        }
    }

    fn buckets() -> BTreeSet<&'static str> {
        BTreeSet::from(["photos"])
    }

    #[test]
    fn event_filters() {
        assert_eq!(Event::matching("s3:ObjectCreated:*").len(), 3);
        assert_eq!(Event::matching("s3:ObjectRemoved:*"), [Event::Delete]);
        assert_eq!(Event::matching("s3:ObjectCreated:Copy"), [Event::Copy]);
        for bad in [
            "*",
            "s3:*",
            "s3:Object*",
            "ObjectCreated:Put",
            "s3:ObjectCreated:Post",
        ] {
            assert!(Event::matching(bad).is_empty(), "{bad}");
        }
    }

    #[tokio::test]
    async fn refuses_bad_destinations_without_quoting_them() {
        for bad in [
            "http://hooks.example/x?token=sekrit",
            "file:///etc/passwd",
            "https://user:sekrit@hooks.example/",
            "not a url sekrit",
        ] {
            let e = Notifier::start(spec(destination(bad)), &buckets())
                .err()
                .expect(bad);
            assert!(!e.contains("sekrit"), "{e}");
        }
        let ok = destination("https://hooks.example/x?token=sekrit");
        assert!(!format!("{ok:?}").contains("sekrit"));
        assert!(!format!("{ok:?}").contains("0123456789abcdef"));
        Notifier::start(spec(ok.clone()), &buckets()).unwrap();
        let mut d = ok.clone();
        d.bucket = "other".into();
        assert!(Notifier::start(spec(d), &buckets()).is_err());
        let mut d = ok.clone();
        d.secret = "short".into();
        assert!(Notifier::start(spec(d), &buckets()).is_err());
        let mut s = spec(ok);
        s.queue_capacity = 0;
        assert!(Notifier::start(s, &buckets()).is_err());
    }

    /// No task runs between the sends (current-thread runtime), so the queue of one fills.
    #[tokio::test]
    async fn a_full_queue_drops_and_filters_apply() {
        let n = Notifier::start(spec(destination("https://127.0.0.1:1/")), &buckets()).unwrap();
        assert!(n.watch("photos", "out/a.jpg", Event::Put, "k").is_none());
        assert!(n.watch("photos", "in/a.png", Event::Put, "k").is_none());
        assert!(n.watch("photos", "in/a.jpg", Event::Delete, "k").is_none());
        assert!(n.watch("other", "in/a.jpg", Event::Put, "k").is_none());
        for _ in 0..3 {
            n.watch("photos", "in/a.jpg", Event::Put, "k")
                .unwrap()
                .send(Some((1, "e")));
        }
        assert_eq!(n.dropped(), 2);
        n.shutdown(Duration::from_secs(5)).await;
    }

    #[tokio::test]
    async fn records_follow_the_s3_layout() {
        let n = Notifier::start(spec(destination("https://h.example/")), &buckets()).unwrap();
        let notice = n
            .watch("photos", "in/a b+é.jpg", Event::Put, "admin")
            .unwrap();
        let at = UNIX_EPOCH + Duration::from_millis(1_000_000_000_123);
        let r = record(&notice, "d1", Some((7, "abc")), at, "req");
        assert_eq!(r["eventTime"], "2001-09-09T01:46:40.123Z");
        assert_eq!(r["eventName"], "ObjectCreated:Put");
        assert_eq!(r["s3"]["object"]["key"], "in/a+b%2B%C3%A9.jpg");
        assert_eq!(r["s3"]["object"]["size"], 7);
        assert_eq!(r["s3"]["bucket"]["arn"], "arn:aws:s3:::photos");
        let gone = record(&notice, "d1", None, at, "req");
        assert!(gone["s3"]["object"].get("size").is_none());
    }

    /// Computed with `openssl dgst -sha256 -hmac 0123456789abcdef` over `5.id.{}`.
    #[test]
    fn signs_timestamp_id_and_body() {
        let key = hmac::Key::new(hmac::HMAC_SHA256, b"0123456789abcdef");
        let sig = signature(&key, 5, "id", b"{}");
        assert_eq!(sig.len(), "sha256=".len() + 64);
        assert_ne!(sig, signature(&key, 6, "id", b"{}"));
        assert_ne!(sig, signature(&key, 5, "other", b"{}"));
        assert_eq!(
            sig,
            "sha256=350f5c04a059bfb6c3c7f7af90281a98f8b0649a8e93cd0042d9b31820fe1b45"
        );
    }
}
