// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! S3 over RDMA's protocol against the same live cluster, with an in-memory fake standing in for
//! the RDMA stack. The fake lives only here: the crate has no transport of its own.

use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Condvar,
};

use atlas_native_s3::rdma::{ClientMemory, ObjectTransfer, RdmaToken, TransferError};
use rusty_s3::{S3Action, UrlStyle};

use super::*;

/// Every token the tests send starts with this, so the logs can be searched for any of them.
const SECRET: &str = "fake-rkey-9c1d";
const MIB: usize = 1 << 20;

#[derive(Debug, Default)]
struct Shared {
    /// Token → the client's registered memory.
    regions: Mutex<HashMap<String, Vec<u8>>>,
    opens: AtomicUsize,
    /// Reads and writes of client memory.
    moves: AtomicUsize,
    /// Bound and not yet dropped.
    live: AtomicUsize,
    /// A read or write at or past this offset fails.
    fail_at: Mutex<Option<u64>>,
    /// A read at or past this offset waits until the hold is lifted.
    hold: Mutex<Hold>,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct Hold {
    at: Option<u64>,
    reached: bool,
}

#[derive(Debug, Clone, Default)]
struct FakeRdma(Arc<Shared>);

impl FakeRdma {
    fn register(&self, name: &str, data: Vec<u8>) -> String {
        let token = format!("{SECRET}:{name}");
        self.0.regions.lock().unwrap().insert(token.clone(), data);
        token
    }

    fn memory(&self, token: &str) -> Vec<u8> {
        self.0.regions.lock().unwrap()[token].clone()
    }

    fn opens(&self) -> usize {
        self.0.opens.load(Ordering::SeqCst)
    }

    fn moves(&self) -> usize {
        self.0.moves.load(Ordering::SeqCst)
    }
}

impl ObjectTransfer for FakeRdma {
    fn open(&self, token: &RdmaToken) -> Result<Box<dyn ClientMemory>, TransferError> {
        let token = token.expose().to_string();
        // Another RDMA stack's token.
        if token.ends_with(":other-stack") {
            return Err(TransferError::Declined);
        }
        let len = self
            .0
            .regions
            .lock()
            .unwrap()
            .get(&token)
            .ok_or(TransferError::BadToken)?
            .len() as u64;
        self.0.opens.fetch_add(1, Ordering::SeqCst);
        self.0.live.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(Region {
            shared: self.0.clone(),
            token,
            len,
        }))
    }
}

struct Region {
    shared: Arc<Shared>,
    token: String,
    len: u64,
}

impl Region {
    fn check(&self, offset: u64, len: usize) -> Result<std::ops::Range<usize>, TransferError> {
        self.shared.moves.fetch_add(1, Ordering::SeqCst);
        if self
            .shared
            .fail_at
            .lock()
            .unwrap()
            .is_some_and(|f| offset >= f)
        {
            return Err(TransferError::Failed("the link went down"));
        }
        if offset + len as u64 > self.len {
            return Err(TransferError::Failed("out of bounds"));
        }
        Ok(offset as usize..offset as usize + len)
    }
}

impl ClientMemory for Region {
    fn len(&self) -> u64 {
        self.len
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> Result<(), TransferError> {
        let range = self.check(offset, data.len())?;
        self.shared
            .regions
            .lock()
            .unwrap()
            .get_mut(&self.token)
            .unwrap()[range]
            .copy_from_slice(data);
        Ok(())
    }

    fn read(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), TransferError> {
        let mut hold = self.shared.hold.lock().unwrap();
        while hold.at.is_some_and(|at| offset >= at) {
            hold.reached = true;
            let (h, timeout) = self
                .shared
                .changed
                .wait_timeout(hold, Duration::from_secs(60))
                .unwrap();
            hold = h;
            assert!(!timeout.timed_out(), "the hold was never lifted");
        }
        drop(hold);
        let range = self.check(offset, buf.len())?;
        buf.copy_from_slice(&self.shared.regions.lock().unwrap()[&self.token][range]);
        Ok(())
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        self.shared.live.fetch_sub(1, Ordering::SeqCst);
    }
}

fn crc32(data: &[u8]) -> String {
    let mut h = s3s::checksum::ChecksumHasher {
        crc32: Some(Default::default()),
        ..Default::default()
    };
    h.update(data);
    h.finalize().checksum_crc32.unwrap()
}

fn s3_bucket(addr: SocketAddr, bucket: &str) -> rusty_s3::Bucket {
    rusty_s3::Bucket::new(
        format!("http://{addr}").parse().unwrap(),
        UrlStyle::Path,
        bucket.to_string(),
        "us-east-1",
    )
    .unwrap()
}

/// A presigned request whose signature covers `signed`.
fn signed_as<'a, A: S3Action<'a>>(
    method: Method,
    mut action: A,
    signed: &[(&'static str, &str)],
) -> reqwest::RequestBuilder {
    for (name, value) in signed {
        action.headers_mut().insert(*name, value.to_string());
    }
    let url = action.sign(Duration::from_secs(300));
    let mut req = reqwest::Client::new().request(method.clone(), url);
    for (name, value) in signed {
        req = req.header(*name, *value);
    }
    if method == Method::PUT {
        req = req.header("content-length", "0");
    }
    req
}

fn put(
    addr: SocketAddr,
    (ak, sk): (&str, &str),
    bucket: &str,
    key: &str,
    signed: &[(&'static str, &str)],
) -> reqwest::RequestBuilder {
    let (b, creds) = (s3_bucket(addr, bucket), rusty_s3::Credentials::new(ak, sk));
    signed_as(Method::PUT, b.put_object(Some(&creds), key), signed)
}

/// An RDMA PUT of `token`'s memory, which holds `data`.
fn rdma_put(addr: SocketAddr, key: &str, token: &str, data: &[u8]) -> reqwest::RequestBuilder {
    put(
        addr,
        ADMIN,
        "share",
        key,
        &[
            ("x-amz-rdma-token", token),
            ("x-amz-checksum-crc32", &crc32(data)),
        ],
    )
}

fn rdma_get(addr: SocketAddr, key: &str, token: &str) -> reqwest::RequestBuilder {
    let (b, creds) = (
        s3_bucket(addr, "share"),
        rusty_s3::Credentials::new(ADMIN.0, ADMIN.1),
    );
    signed_as(
        Method::GET,
        b.get_object(Some(&creds), key),
        &[("x-amz-rdma-token", token)],
    )
}

struct Answer {
    status: u16,
    reply: Option<String>,
    moved: Option<String>,
    content_range: Option<String>,
    body: Vec<u8>,
}

async fn answer(req: reqwest::RequestBuilder) -> Answer {
    let r = req.send().await.unwrap();
    let header = |n: &str| r.headers().get(n).map(|v| v.to_str().unwrap().to_string());
    Answer {
        status: r.status().as_u16(),
        reply: header("x-amz-rdma-reply"),
        moved: header("x-amz-rdma-bytes-transferred"),
        content_range: header("content-range"),
        body: r.bytes().await.unwrap().to_vec(),
    }
}

impl Answer {
    #[track_caller]
    fn expect(&self, status: u16, reply: Option<&str>) {
        assert_eq!(
            (self.status, self.reply.as_deref()),
            (status, reply),
            "{}",
            String::from_utf8_lossy(&self.body)
        );
    }
}

struct Server {
    // Dropped first: it serves from the cluster's nodes.
    rt: tokio::runtime::Runtime,
    addr: SocketAddr,
    gateway: Gateway,
    ops: Ops,
    _cluster: Cluster,
}

/// Buckets `share` (writable) and `frozen` (read-only) with the two test keys.
fn server(fake: Option<&FakeRdma>) -> Server {
    let cluster = Cluster::start();
    cluster.create_fs("share");
    cluster.create_fs("frozen");
    let grants = HashMap::from([
        (ADMIN.0.to_string(), Grant::default()),
        (
            READER.0.to_string(),
            Grant {
                buckets: None,
                read_only: true,
            },
        ),
    ]);
    let mut gateway = Gateway::new(
        vec![
            cluster.bucket("share", "share", false),
            cluster.bucket("frozen", "frozen", true),
        ],
        Some(grants),
    );
    if let Some(f) = fake {
        gateway = gateway.with_object_transfer(Arc::new(f.clone()));
    }
    let ops = cluster.ops("share");
    let rt = runtime();
    let addr = serve(&rt, gateway.clone(), true);
    Server {
        rt,
        addr,
        gateway,
        ops,
        _cluster: cluster,
    }
}

impl Server {
    fn admin(&self) -> S3Target {
        target(self.addr, "share", ADMIN)
    }

    async fn assert_absent(&self, key: &str) {
        assert!(!self.admin().object_exists(key).await, "{key} was stored");
    }
}

/// A gateway without a transport, as the binary always is: a client that asks for RDMA is told
/// to use HTTP, and its empty-body uploads never become empty objects.
#[test]
fn without_a_transport_rdma_is_declined_and_nothing_empty_is_stored() {
    let s = server(None);
    s.rt.block_on(async {
        let data = pattern(100_000, 1);
        let token = format!("{SECRET}:client");
        s.admin()
            .put_object("kept.bin", data.clone())
            .await
            .unwrap();

        // Without a checksum nothing but the decline stands between the empty body and the key.
        answer(put(
            s.addr,
            ADMIN,
            "share",
            "kept.bin",
            &[("x-amz-rdma-token", &token)],
        ))
        .await
        .expect(501, Some("501"));
        assert_eq!(s.admin().get_object("kept.bin").await.unwrap(), data);
        for key in ["kept.bin", "new.bin", "dir/new.bin", "marker/"] {
            let a = answer(rdma_put(s.addr, key, &token, &data)).await;
            a.expect(501, Some("501"));
        }
        for key in ["new.bin", "dir/new.bin", "marker/"] {
            s.assert_absent(key).await;
        }
        // Declined before anything was made.
        assert!(s.ops.lookup(ROOT_INO, "dir").is_err());

        // Multipart: the empty body must not become an empty part either.
        let (b, creds) = (
            s3_bucket(s.addr, "share"),
            rusty_s3::Credentials::new(ADMIN.0, ADMIN.1),
        );
        let created = signed_as(
            Method::POST,
            b.create_multipart_upload(Some(&creds), "parts.bin"),
            &[],
        )
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
        let id = tags(&created, "UploadId").pop().expect(&created);
        let a = answer(signed_as(
            Method::PUT,
            b.upload_part(Some(&creds), "parts.bin", 1, &id),
            &[("x-amz-rdma-token", &token)],
        ))
        .await;
        a.expect(501, Some("501"));
        let listed = reqwest::Client::new()
            .get(
                b.list_parts(Some(&creds), "parts.bin", &id)
                    .sign(Duration::from_secs(60)),
            )
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(listed.contains("<ListPartsResult"), "{listed}");
        assert!(tags(&listed, "PartNumber").is_empty(), "{listed}");

        // A GET falls back to the body and says so.
        let a = answer(rdma_get(s.addr, "kept.bin", &token)).await;
        a.expect(200, Some("501"));
        assert_eq!(a.body, data);
        let a = answer(rdma_get(s.addr, "kept.bin", &token).header("range", "bytes=10-19")).await;
        a.expect(206, Some("501"));
        assert_eq!(a.body, data[10..20]);
    });
}

#[test]
fn objects_move_through_client_memory_with_ranges_and_verified_checksums() {
    let fake = FakeRdma::default();
    let s = server(Some(&fake));
    s.rt.block_on(async {
        // Three chunks.
        let data = pattern(9 * MIB, 5);
        let token = fake.register("source", data.clone());
        let a = answer(rdma_put(s.addr, "models/a.bin", &token, &data)).await;
        a.expect(200, Some("200"));
        assert_eq!(a.moved.as_deref(), Some("9437184"));
        assert!(a.body.is_empty());
        assert_eq!(fake.moves(), 3);
        assert_eq!(read_path(&s.ops, "models/a.bin"), data);
        assert_eq!(s.admin().get_object("models/a.bin").await.unwrap(), data);
        let share = s.gateway.buckets().find(|b| b.name == "share").unwrap();
        let share = share.clone();
        let o = tokio::task::spawn_blocking(move || share.head("models/a.bin").unwrap())
            .await
            .unwrap();
        assert_eq!(o.etag.len(), 32, "an MD5 ETag, as over HTTP: {}", o.etag);

        let sink = fake.register("sink", vec![0; 9 * MIB]);
        let a = answer(rdma_get(s.addr, "models/a.bin", &sink)).await;
        a.expect(200, Some("200"));
        assert!(a.body.is_empty());
        assert_eq!(fake.memory(&sink), data);

        // A range lands at the start of the client's memory, and only it has to fit.
        let window = fake.register("window", vec![0; 5 * MIB]);
        let (first, last) = (MIB, 6 * MIB - 1);
        let a = answer(
            rdma_get(s.addr, "models/a.bin", &window)
                .header("range", format!("bytes={first}-{last}")),
        )
        .await;
        a.expect(206, Some("206"));
        assert_eq!(
            a.content_range.unwrap(),
            format!("bytes {first}-{last}/{}", data.len())
        );
        assert_eq!(a.moved, Some((5 * MIB).to_string()));
        assert_eq!(fake.memory(&window), data[first..=last]);

        // An empty object moves nothing.
        s.admin().put_object("empty", Vec::new()).await.unwrap();
        let opens = fake.opens();
        let a = answer(rdma_get(s.addr, "empty", &sink)).await;
        a.expect(200, Some("200"));
        assert_eq!((a.moved.as_deref(), fake.opens()), (Some("0"), opens));

        // The checksum is required, and verified before anything is published.
        let small = pattern(1000, 9);
        let token = fake.register("small", small.clone());
        let a = answer(put(
            s.addr,
            ADMIN,
            "share",
            "models/a.bin",
            &[("x-amz-rdma-token", &token)],
        ))
        .await;
        a.expect(400, None);
        let a = answer(rdma_put(s.addr, "models/a.bin", &token, b"other data")).await;
        a.expect(400, None);
        assert!(String::from_utf8_lossy(&a.body).contains("BadDigest"));
        let a = answer(
            rdma_put(s.addr, "models/a.bin", &token, &small)
                .header("content-md5", "AAAAAAAAAAAAAAAAAAAAAA=="),
        )
        .await;
        a.expect(400, None);
        assert!(String::from_utf8_lossy(&a.body).contains("BadDigest"));
        assert_eq!(read_path(&s.ops, "models/a.bin"), data);
        no_temporary_files(&s.ops);
        assert_eq!(fake.0.live.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn refused_declined_and_failed_transfers_leave_objects_as_they_were() {
    let fake = FakeRdma::default();
    let s = server(Some(&fake));
    s.rt.block_on(async {
        let old = pattern(10_000, 2);
        s.admin().put_object("kept.bin", old.clone()).await.unwrap();
        s.admin()
            .put_object("locked.bin", old.clone())
            .await
            .unwrap();
        let share = s.gateway.buckets().find(|b| b.name == "share").unwrap();
        let share = share.clone();
        let until = time::OffsetDateTime::now_utc().unix_timestamp() as u64 + 3600;
        tokio::task::spawn_blocking(move || {
            share.set_retention("locked.bin", None, until).unwrap()
        })
        .await
        .unwrap();
        let new = pattern(9 * MIB, 4);
        let token = fake.register("new", new.clone());
        let crc = crc32(&new);
        let checksum = ("x-amz-checksum-crc32", crc.as_str());
        let rdma = ("x-amz-rdma-token", token.as_str());

        // Nothing is authorised after the transfer: none of these binds the client's memory.
        let wrong_secret = (ADMIN.0, "not-the-admin-secret-at-all");
        for (key, bucket, name) in [
            (READER, "share", "kept.bin"),
            (ADMIN, "frozen", "kept.bin"),
            (ADMIN, "share", "locked.bin"),
            (wrong_secret, "share", "kept.bin"),
        ] {
            let a = answer(put(s.addr, key, bucket, name, &[rdma, checksum])).await;
            a.expect(403, None);
        }
        // A token the signature does not cover.
        let a = answer(
            put(s.addr, ADMIN, "share", "kept.bin", &[checksum]).header("x-amz-rdma-token", &token),
        )
        .await;
        a.expect(403, None);
        let a = answer(put(
            s.addr,
            ADMIN,
            "share",
            "kept.bin",
            &[rdma, checksum, ("x-amz-tagging", "a=1&a=2")],
        ))
        .await;
        a.expect(400, None);
        let a =
            answer(rdma_put(s.addr, "kept.bin", &token, &new).header("if-none-match", "*")).await;
        a.expect(412, None);
        assert_eq!(fake.opens(), 0);

        // Declined by the transport: PUT is refused, GET arrives in the body.
        let other = format!("{SECRET}:other-stack");
        for key in ["kept.bin", "absent.bin"] {
            answer(rdma_put(s.addr, key, &other, &new))
                .await
                .expect(501, Some("501"));
        }
        s.assert_absent("absent.bin").await;
        let a = answer(rdma_get(s.addr, "kept.bin", &other)).await;
        a.expect(200, Some("501"));
        assert_eq!(a.body, old);

        // Bounds.
        let unknown = format!("{SECRET}:unregistered");
        answer(rdma_put(s.addr, "kept.bin", &unknown, &new))
            .await
            .expect(400, None);
        let none = fake.register("none", Vec::new());
        answer(rdma_put(s.addr, "kept.bin", &none, b""))
            .await
            .expect(400, None);
        let short = fake.register("short", vec![0; old.len() - 1]);
        answer(rdma_get(s.addr, "kept.bin", &short))
            .await
            .expect(400, None);
        assert_eq!(fake.moves(), 0);
        // A body beside the token. `headers` replaces the `content-length: 0`.
        let length = [(http::header::CONTENT_LENGTH, "4".parse().unwrap())];
        let a = answer(
            rdma_put(s.addr, "kept.bin", &token, &new)
                .headers(length.into_iter().collect())
                .body("data"),
        )
        .await;
        a.expect(400, None);

        // The link fails after the first chunk.
        *fake.0.fail_at.lock().unwrap() = Some(4 * MIB as u64);
        for key in ["kept.bin", "absent.bin"] {
            answer(rdma_put(s.addr, key, &token, &new))
                .await
                .expect(500, None);
        }
        s.assert_absent("absent.bin").await;
        s.admin().put_object("big.bin", new.clone()).await.unwrap();
        let sink = fake.register("sink", vec![0; new.len()]);
        answer(rdma_get(s.addr, "big.bin", &sink))
            .await
            .expect(500, None);

        assert_eq!(s.admin().get_object("kept.bin").await.unwrap(), old);
        assert_eq!(s.admin().get_object("locked.bin").await.unwrap(), old);
        no_temporary_files(&s.ops);
        assert_eq!(fake.0.live.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn an_abandoned_upload_stops_and_publishes_nothing() {
    let fake = FakeRdma::default();
    let s = server(Some(&fake));
    s.rt.block_on(async {
        let data = pattern(12 * MIB, 8);
        let token = fake.register("slow", data.clone());
        // The second of three chunks does not finish until it is allowed to.
        fake.0.hold.lock().unwrap().at = Some(4 * MIB as u64);
        let req = rdma_put(s.addr, "abandoned.bin", &token, &data);
        let client = tokio::spawn(async move { req.send().await.map(|r| r.status()) });
        for _ in 0..1000 {
            if fake.0.hold.lock().unwrap().reached {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(fake.0.hold.lock().unwrap().reached);
        client.abort();
        assert!(client.await.unwrap_err().is_cancelled());
        // Time for the server to see the closed connection.
        tokio::time::sleep(Duration::from_secs(1)).await;
        fake.0.hold.lock().unwrap().at = None;
        fake.0.changed.notify_all();

        for _ in 0..1000 {
            if fake.0.live.load(Ordering::SeqCst) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(fake.0.live.load(Ordering::SeqCst), 0);
        assert_eq!(fake.moves(), 2, "the third chunk was still read");
        let share = s.gateway.buckets().find(|b| b.name == "share").unwrap();
        let share = share.clone();
        let left = tokio::task::spawn_blocking(move || share.remove_leftovers())
            .await
            .unwrap();
        assert_eq!(left, 0);
        s.assert_absent("abandoned.bin").await;
        no_temporary_files(&s.ops);
    });
}

/// Collects what the gateway and the libraries under it log.
#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Log {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn tokens_are_not_logged_even_at_trace_level() {
    let log = Log::default();
    let sink = log.clone();
    // Process-wide: the server's tasks run on other threads. The other tests' requests are
    // collected too, and their tokens must not appear either.
    tracing_subscriber::fmt()
        .with_env_filter("atlas_native_s3=trace,s3s=trace,hyper=trace,hyper_util=trace")
        .with_writer(move || sink.clone())
        .try_init()
        .unwrap();
    let fake = FakeRdma::default();
    let s = server(Some(&fake));
    s.rt.block_on(async {
        let data = pattern(1000, 6);
        let token = fake.register("logged", data.clone());
        answer(rdma_put(s.addr, "a", &token, &data))
            .await
            .expect(200, Some("200"));
        answer(rdma_get(s.addr, "a", &token))
            .await
            .expect(200, Some("200"));
        answer(rdma_put(s.addr, "a", &token, b"wrong"))
            .await
            .expect(400, None);
        *fake.0.fail_at.lock().unwrap() = Some(0);
        answer(rdma_put(s.addr, "a", &token, &data))
            .await
            .expect(500, None);
        answer(put(s.addr, ADMIN, "share", "a", &[]).header("x-amz-rdma-token", &token))
            .await
            .expect(403, None);
    });
    let text = String::from_utf8_lossy(&log.0.lock().unwrap()).into_owned();
    assert!(text.contains("s3s"), "nothing was captured");
    assert!(!text.contains(SECRET), "a token was logged");
}
