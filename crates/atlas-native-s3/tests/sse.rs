// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Server-side encryption against a live in-process cluster, with the files checked and tampered
//! with through the FUSE client's operations layer. Unsigned requests: authentication is tested
//! in `s3.rs`.

use std::{
    collections::BTreeMap,
    net::{SocketAddr, TcpListener},
    path::Path,
    sync::Arc,
    time::Duration,
};

use atlas_native::{
    node::{DataNodeRole, DataNodeSpec, Listeners, MetadataRole, NativeNode, NodeConfig},
    NodeType, ROOT_INO,
};
use atlas_native_fuse::{
    client::{Body, Client, ClientConfig, Retry},
    ops::{Ops, OpsConfig},
};
use atlas_native_s3::{
    service::Gateway,
    sse::{format::MAGIC, LocalKeys, Secured, Sse},
    store::Bucket,
};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as ConnBuilder,
};
use reqwest::{header::HeaderMap, Method};
use s3s::{
    crypto::{Checksum as _, Md5},
    service::S3ServiceBuilder,
};
use serde_json::json;

const TOKEN: &str = "s3-test-token";

fn bind() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").unwrap()
}

struct Cluster {
    _td: tempfile::TempDir,
    meta: Vec<NativeNode>,
    _data: Vec<NativeNode>,
}

impl Cluster {
    fn start() -> Self {
        let td = tempfile::tempdir().unwrap();
        std::fs::write(td.path().join("token"), TOKEN).unwrap();
        let data_l: Vec<(String, TcpListener)> =
            (1..=3).map(|i| (format!("d{i}"), bind())).collect();
        let meta_l: Vec<(String, TcpListener)> =
            (1..=3).map(|i| (format!("m{i}"), bind())).collect();
        let specs: Vec<DataNodeSpec> = data_l
            .iter()
            .map(|(id, l)| DataNodeSpec {
                id: id.clone(),
                addr: l.local_addr().unwrap().to_string(),
                zone: None,
                rack: None,
                host: None,
                free_bytes: 1 << 30,
                devices: 1,
            })
            .collect();
        let peers: BTreeMap<String, String> = meta_l
            .iter()
            .map(|(id, l)| (id.clone(), l.local_addr().unwrap().to_string()))
            .collect();
        let base = |id: &str, root: &Path| NodeConfig {
            node_id: id.into(),
            data_dir: root.join(id),
            http_listen: "127.0.0.1:0".parse().unwrap(),
            api_token_file: Some(root.join("token")),
            api_tokens_file: None,
            tls: None,
            http_tls: None,
            data_node: None,
            metadata: None,
            max_request_bytes: 1 << 20,
            grant_key_file: None,
        };
        let data = data_l
            .into_iter()
            .map(|(id, l)| {
                let mut cfg = base(&id, td.path());
                cfg.data_node = Some(DataNodeRole {
                    listen: l.local_addr().unwrap(),
                    devices: Vec::new(),
                    preallocate: Default::default(),
                });
                let listeners = Listeners {
                    http: Some(bind()),
                    data_node: Some(l),
                    metadata: None,
                };
                NativeNode::start_with(cfg, listeners).unwrap()
            })
            .collect();
        let meta = meta_l
            .into_iter()
            .map(|(id, l)| {
                let mut cfg = base(&id, td.path());
                cfg.metadata = Some(MetadataRole {
                    listen: l.local_addr().unwrap(),
                    peers: peers.clone(),
                    bootstrap: None,
                    data_nodes: specs.clone(),
                    replicas: 3,
                    erasure: None,
                    erasure_min_bytes: 64 << 10,
                    compression: false,
                    dedup: false,
                    cross_group_dedup: false,
                    concurrent_commits: None,
                    atomic_truncate: None,
                    spread_placement: None,
                    min_replicas: None,
                    drain_nodes: Vec::new(),
                    rebalance_threshold_percent: None,
                    delta_writes: Default::default(),
                    rebuild_delay_secs: 60,
                    rebuild_bytes_per_sec: 0,
                    scrub_bytes_per_sec: 0,
                    tiering: None,
                    extent_bytes: 64 << 10,
                    tick_ms: 10,
                    proposal_timeout_ms: 3000,
                    parallel_log_sync: None,
                    repair_interval_secs: 0,
                    gc_interval_secs: 0,
                    groups: 1,
                    cache_inodes: atlas_native::store::DEFAULT_CACHE_INODES,
                    store_cache_bytes: atlas_native::store::DEFAULT_STORE_CACHE_BYTES,
                });
                let listeners = Listeners {
                    http: Some(bind()),
                    data_node: None,
                    metadata: Some(l),
                };
                NativeNode::start_with(cfg, listeners).unwrap()
            })
            .collect();
        Self {
            _td: td,
            meta,
            _data: data,
        }
    }

    fn client(&self) -> Client {
        let endpoints = self
            .meta
            .iter()
            .map(|n| format!("http://{}", n.http_addr()))
            .collect();
        let mut cfg = ClientConfig::new(endpoints);
        cfg.token = Some(TOKEN.into());
        cfg.retry_for = Duration::from_secs(20);
        Client::new(cfg).unwrap()
    }

    fn create_fs(&self, id: &str) {
        self.client()
            .json(
                Method::POST,
                "/v1/fs",
                Body::Json(json!({ "id": id, "name": id })),
                Retry::Idempotent,
            )
            .unwrap();
    }

    /// The test nodes accept at most 1 MiB per request.
    fn ops(&self, fs: &str) -> Ops {
        Ops::new(
            self.client(),
            fs,
            OpsConfig {
                max_io_bytes: 1 << 20,
                cache_leases: true,
                readahead_bytes: 0,
                ..OpsConfig::default()
            },
        )
    }

    fn bucket(&self, name: &str, fs: &str, read_only: bool) -> Bucket {
        Bucket {
            name: name.into(),
            ops: self.ops(fs),
            read_only,
            uid: 0,
            gid: 0,
            leftovers: Default::default(),
        }
    }
}

const SEGMENT: usize = 64 << 10;
const SSE: (&str, &str) = ("x-amz-server-side-encryption", "AES256");

/// Serves `gateway` on a local port; `tls` marks its requests as the binary marks TLS ones.
fn serve(rt: &tokio::runtime::Runtime, gateway: Gateway, tls: bool) -> String {
    let service = S3ServiceBuilder::new(gateway).build();
    let listener = bind();
    listener.set_nonblocking(true).unwrap();
    let addr: SocketAddr = listener.local_addr().unwrap();
    rt.spawn(async move {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let http = ConnBuilder::new(TokioExecutor::new());
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let (http, service) = (http.clone(), service.clone());
            tokio::spawn(async move {
                if tls {
                    let _ = http
                        .serve_connection(TokioIo::new(socket), Secured(service))
                        .await;
                } else {
                    let _ = http.serve_connection(TokioIo::new(socket), service).await;
                }
            });
        }
    });
    format!("http://{addr}/enc")
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn keys() -> Sse {
    let file = format!(r#"{{"active":"k1","keys":{{"k1":"{}"}}}}"#, "5a".repeat(32));
    Sse::new(
        Some(Arc::new(LocalKeys::parse(file.as_bytes()).unwrap())),
        true,
    )
}

/// A cluster with one bucket, `enc`, and a second view of its filesystem.
fn setup() -> (Cluster, Ops) {
    let c = Cluster::start();
    c.create_fs("enc");
    let ops = c.ops("enc");
    (c, ops)
}

fn gateway(c: &Cluster, sse: Sse) -> Gateway {
    Gateway::new(vec![c.bucket("enc", "enc", false)], None).with_sse(sse)
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8 ^ seed).collect()
}

fn base64(b: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in b.chunks(3) {
        let n = c
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | u32::from(*b) << (16 - 8 * i));
        for i in 0..4 {
            out.push(if i <= c.len() {
                A[(n >> (18 - 6 * i)) as usize & 63] as char
            } else {
                '='
            });
        }
    }
    out
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// The three SSE-C headers for the key made of `byte`, with `prefix` before `server-side`.
fn customer(prefix: &str, byte: u8) -> HeaderMap {
    let key = [byte; 32];
    let mut h = HeaderMap::new();
    for (name, value) in [
        ("algorithm", "AES256".to_string()),
        ("key", base64(&key)),
        ("key-md5", base64(&Md5::checksum(&key))),
    ] {
        let name = format!("x-amz-{prefix}server-side-encryption-customer-{name}");
        h.insert(
            reqwest::header::HeaderName::from_bytes(name.as_bytes()).unwrap(),
            value.parse().unwrap(),
        );
    }
    h
}

struct Reply {
    status: u16,
    headers: HeaderMap,
    body: Result<Vec<u8>, String>,
}

impl Reply {
    fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
    }

    fn bytes(&self) -> &[u8] {
        self.body.as_deref().unwrap()
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(self.body.as_deref().unwrap_or_default()).into_owned()
    }

    #[track_caller]
    fn ok(self) -> Reply {
        assert!(
            (200..300).contains(&self.status),
            "{}: {}",
            self.status,
            self.text()
        );
        self
    }

    /// Refused with `status`.
    #[track_caller]
    fn refused(self, status: u16) {
        assert_eq!(self.status, status, "{}", self.text());
    }
}

async fn send(req: reqwest::RequestBuilder) -> Reply {
    let r = req.send().await.unwrap();
    let (status, headers) = (r.status().as_u16(), r.headers().clone());
    let body = r
        .bytes()
        .await
        .map(|b| b.to_vec())
        .map_err(|e| e.to_string());
    Reply {
        status,
        headers,
        body,
    }
}

fn find(ops: &Ops, name: &str) -> u64 {
    ops.lookup(ROOT_INO, name).unwrap().ino
}

fn file(ops: &Ops, name: &str) -> Vec<u8> {
    let ino = find(ops, name);
    let size = ops.getattr(ino).unwrap().size as usize;
    let mut out = Vec::new();
    while out.len() < size {
        let n = (size - out.len()).min(1 << 20);
        out.extend(ops.read(ino, out.len() as u64, n).unwrap());
    }
    out
}

/// Replaces (or creates) the content of `name` as a mount would: in place, xattrs kept.
fn overwrite(ops: &Ops, name: &str, content: &[u8]) {
    let ino = match ops.lookup(ROOT_INO, name) {
        Ok(a) => a.ino,
        Err(_) => {
            ops.mknode(ROOT_INO, name, NodeType::File, None, 0o644, 0, 0)
                .unwrap()
                .ino
        }
    };
    ops.setattr(
        ino,
        atlas_native::SetAttr {
            size: Some(0),
            ..Default::default()
        },
    )
    .unwrap();
    for (i, c) in content.chunks(512 << 10).enumerate() {
        ops.write(ino, (i * (512 << 10)) as u64, c).unwrap();
    }
    ops.flush(ino).unwrap();
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// GETs `url` whole and in ranges around the segment boundaries, against `data`.
async fn reads_back(http: &reqwest::Client, url: &str, h: &HeaderMap, data: &[u8]) {
    let whole = send(http.get(url).headers(h.clone())).await.ok();
    assert_eq!(whole.bytes(), data, "{url}");
    let head = send(http.head(url).headers(h.clone())).await.ok();
    assert_eq!(head.header("content-length"), data.len().to_string());
    let n = data.len();
    for (a, z) in [
        (0, 0),
        (SEGMENT - 1, SEGMENT),
        (SEGMENT, 2 * SEGMENT - 1),
        (100, 3 * SEGMENT + 5),
        ((5 << 20) - 3, (5 << 20) + 3),
        (n.saturating_sub(10), n.saturating_sub(1)),
    ] {
        if a > z || z >= n {
            continue;
        }
        let r = send(
            http.get(url)
                .headers(h.clone())
                .header("range", format!("bytes={a}-{z}")),
        )
        .await;
        assert_eq!(r.status, 206, "{a}-{z}");
        assert_eq!(r.bytes(), &data[a..=z], "{a}-{z}");
        assert_eq!(r.header("content-range"), format!("bytes {a}-{z}/{n}"));
    }
}

#[test]
fn sse_s3_stores_ciphertext_and_serves_the_content() {
    let (c, ops) = setup();
    let g = gateway(&c, keys());
    let _keep = g.clone();
    let rt = runtime();
    let url = serve(&rt, g, false);
    rt.block_on(async {
        let http = reqwest::Client::new();
        let none = HeaderMap::new();
        for (name, len) in [
            ("empty", 0),
            ("small", 100),
            ("edge", 2 * SEGMENT),
            ("big", 9 * (1 << 20) + 77),
        ] {
            let data = pattern(len, 3);
            let u = format!("{url}/{name}");
            let put = send(http.put(&u).header(SSE.0, SSE.1).body(data.clone()))
                .await
                .ok();
            assert_eq!(put.header(SSE.0), "AES256");
            assert_eq!(
                put.header("etag"),
                format!("\"{}\"", hex(&Md5::checksum(&data)))
            );
            let get = send(http.get(&u)).await.ok();
            assert_eq!(get.header(SSE.0), "AES256");
            reads_back(&http, &u, &none, &data).await;
        }
        let list = send(http.get(format!("{url}?list-type=2&prefix=small")))
            .await
            .ok();
        assert!(list.text().contains("<Size>100</Size>"), "{}", list.text());

        // A wrong Content-MD5 is judged against the plaintext and publishes nothing.
        let bad = http
            .put(format!("{url}/badmd5"))
            .header(SSE.0, SSE.1)
            .header("content-md5", base64(&Md5::checksum(b"other")))
            .body("content");
        send(bad).await.refused(400);
        send(http.get(format!("{url}/badmd5"))).await.refused(404);
        send(
            http.put(format!("{url}/goodmd5"))
                .header(SSE.0, SSE.1)
                .header("content-md5", base64(&Md5::checksum(b"content")))
                .body("content"),
        )
        .await
        .ok();

        // Plain objects are stored as before.
        let plain = pattern(1000, 9);
        let put = send(http.put(format!("{url}/plain")).body(plain.clone()))
            .await
            .ok();
        assert_eq!(put.header(SSE.0), "");
        assert_eq!(
            send(http.get(format!("{url}/plain")))
                .await
                .ok()
                .header(SSE.0),
            ""
        );

        for kms in [
            http.put(format!("{url}/kms")).header(SSE.0, "aws:kms"),
            http.put(format!("{url}/kms"))
                .header(SSE.0, SSE.1)
                .header("x-amz-server-side-encryption-aws-kms-key-id", "k"),
        ] {
            send(kms.body("x")).await.refused(501);
        }
    });
    drop(rt);
    assert_eq!(file(&ops, "plain"), pattern(1000, 9));
    let stored = file(&ops, "edge");
    assert!(stored.starts_with(&MAGIC));
    assert!(!contains(&stored, &pattern(2 * SEGMENT, 3)[..64]));
    assert!(ops.lookup(ROOT_INO, "kms").is_err());
}

#[test]
fn sse_c_needs_tls_and_the_right_key() {
    let (c, ops) = setup();
    let g = gateway(&c, keys());
    let _keep = g.clone();
    let rt = runtime();
    let clear = serve(&rt, g.clone(), false);
    let url = serve(&rt, g, true);
    let data = pattern(3 * SEGMENT + 9, 5);
    rt.block_on(async {
        let http = reqwest::Client::new();
        let key = customer("", 1);
        let u = format!("{url}/obj");
        let put = send(http.put(&u).headers(key.clone()).body(data.clone()))
            .await
            .ok();
        assert_eq!(
            put.header("x-amz-server-side-encryption-customer-algorithm"),
            "AES256"
        );
        assert_eq!(
            put.header("x-amz-server-side-encryption-customer-key-md5"),
            base64(&Md5::checksum(&[1; 32]))
        );
        assert_ne!(
            put.header("etag"),
            format!("\"{}\"", hex(&Md5::checksum(&data)))
        );
        reads_back(&http, &u, &key, &data).await;

        // Plain HTTP, however it claims to have been forwarded.
        for req in [
            http.put(format!("{clear}/clear")).body("x"),
            http.get(format!("{clear}/obj")),
            http.head(format!("{clear}/obj")),
        ] {
            send(
                req.headers(key.clone())
                    .header("x-forwarded-proto", "https"),
            )
            .await
            .refused(400);
        }
        send(http.get(&u)).await.refused(400);
        send(http.head(&u)).await.refused(400);
        send(http.get(&u).headers(customer("", 2)))
            .await
            .refused(403);
        send(http.head(&u).headers(customer("", 2)))
            .await
            .refused(403);

        let mut wrong_md5 = key.clone();
        wrong_md5.insert(
            "x-amz-server-side-encryption-customer-key-md5",
            base64(&Md5::checksum(b"no")).parse().unwrap(),
        );
        send(http.get(&u).headers(wrong_md5)).await.refused(400);
        let mut no_md5 = key.clone();
        no_md5.remove("x-amz-server-side-encryption-customer-key-md5");
        send(http.put(format!("{url}/half")).headers(no_md5).body("x"))
            .await
            .refused(400);
        send(
            http.put(format!("{url}/both"))
                .headers(key.clone())
                .header(SSE.0, SSE.1),
        )
        .await
        .refused(400);

        // A key for a plaintext object is a mistake, not ignored.
        send(http.put(format!("{url}/plain")).body("p")).await.ok();
        send(http.get(format!("{url}/plain")).headers(key.clone()))
            .await
            .refused(400);
    });
    drop(rt);
    assert!(!contains(&file(&ops, "obj"), &data[..64]));
    assert!(ops.lookup(ROOT_INO, "clear").is_err());
}

#[test]
fn encryption_that_is_not_configured_is_refused_not_dropped() {
    let (c, ops) = setup();
    let g = gateway(&c, Sse::default());
    let _keep = g.clone();
    let rt = runtime();
    let url = serve(&rt, g, true);
    rt.block_on(async {
        let http = reqwest::Client::new();
        for req in [
            http.put(format!("{url}/a")).header(SSE.0, SSE.1),
            http.put(format!("{url}/a")).headers(customer("", 1)),
            http.post(format!("{url}/a?uploads")).header(SSE.0, SSE.1),
        ] {
            send(req.body("secret")).await.refused(501);
        }
        send(http.put(format!("{url}/a")).body("fine")).await.ok();
    });
    drop(rt);
    assert_eq!(file(&ops, "a"), b"fine");
}

async fn start_upload(http: &reqwest::Client, url: &str, h: &HeaderMap) -> String {
    let r = send(http.post(format!("{url}?uploads")).headers(h.clone()))
        .await
        .ok();
    let xml = r.text();
    let (_, rest) = xml.split_once("<UploadId>").unwrap();
    rest.split_once("</UploadId>").unwrap().0.to_string()
}

async fn complete(http: &reqwest::Client, url: &str, id: &str, etags: &[String]) -> Reply {
    let parts: String = etags
        .iter()
        .enumerate()
        .map(|(i, e)| {
            format!(
                "<Part><PartNumber>{}</PartNumber><ETag>{e}</ETag></Part>",
                i + 1
            )
        })
        .collect();
    send(http.post(format!("{url}?uploadId={id}")).body(format!(
        "<CompleteMultipartUpload>{parts}</CompleteMultipartUpload>"
    )))
    .await
}

#[test]
fn multipart_uploads_and_copies_stay_encrypted() {
    let (c, ops) = setup();
    let g = gateway(&c, keys());
    let _keep = g.clone();
    let rt = runtime();
    let url = serve(&rt, g, true);
    // 5 MiB and a bit: the second part starts inside a segment of the whole.
    let first = pattern((5 << 20) + 100, 1);
    let second = pattern(2 * SEGMENT + 5, 2);
    let whole = [&first[..], &second].concat();
    rt.block_on(async {
        let http = reqwest::Client::new();
        let none = HeaderMap::new();
        let mut s3 = HeaderMap::new();
        s3.insert(SSE.0, SSE.1.parse().unwrap());
        for (name, create, per_part) in [
            ("mp-s3", s3.clone(), none.clone()),
            ("mp-c", customer("", 7), customer("", 7)),
        ] {
            let u = format!("{url}/{name}");
            let id = start_upload(&http, &u, &create).await;
            let mut etags = Vec::new();
            for (n, body) in [(1, &first), (2, &second)] {
                let part = format!("{u}?partNumber={n}&uploadId={id}");
                let r = send(http.put(part).headers(per_part.clone()).body(body.clone()))
                    .await
                    .ok();
                etags.push(r.header("etag").to_string());
            }
            if name == "mp-c" {
                let part = format!("{u}?partNumber=3&uploadId={id}");
                send(http.put(&part).body("clear")).await.refused(400);
                send(http.put(&part).headers(customer("", 8)).body("x"))
                    .await
                    .refused(403);
            }
            let listed = send(http.get(format!("{u}?uploadId={id}")))
                .await
                .ok()
                .text();
            assert!(
                listed.contains(&format!("<Size>{}</Size>", first.len())),
                "{listed}"
            );
            // Without the customer key, as most clients complete.
            let done = complete(&http, &u, &id, &etags).await.ok();
            assert!(done.text().contains("-2"), "{}", done.text());
            reads_back(&http, &u, &per_part, &whole).await;
        }

        // Parts copied from an encrypted object.
        let copy_range = format!("bytes=10-{}", (5 << 20) + 9);
        let u = format!("{url}/mp-copy");
        let id = start_upload(&http, &u, &customer("", 9)).await;
        let r = send(
            http.put(format!("{u}?partNumber=1&uploadId={id}"))
                .headers(customer("", 9))
                .headers(customer("copy-source-", 7))
                .header("x-amz-copy-source", "/enc/mp-c")
                .header("x-amz-copy-source-range", &copy_range),
        )
        .await
        .ok();
        let tag = r
            .text()
            .split("<ETag>")
            .nth(1)
            .unwrap()
            .split("</ETag>")
            .next()
            .unwrap()
            .replace("&quot;", "\"");
        complete(&http, &u, &id, &[tag]).await.ok();
        reads_back(&http, &u, &customer("", 9), &whole[10..(5 << 20) + 10]).await;
        // Never into a plaintext upload.
        let u = format!("{url}/mp-plain");
        let id = start_upload(&http, &u, &none).await;
        send(
            http.put(format!("{u}?partNumber=1&uploadId={id}"))
                .header("x-amz-copy-source", "/enc/mp-s3"),
        )
        .await
        .refused(400);

        // Whole copies: SSE-S3 stays encrypted unasked; SSE-C becomes what is asked for.
        let copy = |to: &str, from: &str| {
            http.put(format!("{url}/{to}"))
                .header("x-amz-copy-source", format!("/enc/{from}"))
        };
        let r = send(copy("c1", "mp-s3")).await.ok();
        assert_eq!(r.header(SSE.0), "AES256");
        reads_back(&http, &format!("{url}/c1"), &none, &whole).await;
        send(copy("c2", "mp-c")).await.refused(400);
        send(copy("c2", "mp-c").headers(customer("copy-source-", 6)))
            .await
            .refused(403);
        send(copy("c2", "mp-c").headers(customer("copy-source-", 7)))
            .await
            .ok();
        reads_back(&http, &format!("{url}/c2"), &none, &whole).await;
        send(copy("c3", "c1").headers(customer("", 4))).await.ok();
        reads_back(&http, &format!("{url}/c3"), &customer("", 4), &whole).await;

        // Onto itself: metadata may change, encryption may not.
        send(
            copy("c1", "c1")
                .header("x-amz-metadata-directive", "REPLACE")
                .header("x-amz-meta-color", "red"),
        )
        .await
        .ok();
        let head = send(http.head(format!("{url}/c1"))).await.ok();
        assert_eq!(head.header("x-amz-meta-color"), "red");
        assert_eq!(head.header(SSE.0), "AES256");
        reads_back(&http, &format!("{url}/c1"), &none, &whole).await;
        send(
            copy("c1", "c1")
                .header("x-amz-metadata-directive", "REPLACE")
                .headers(customer("", 4)),
        )
        .await
        .refused(409);
    });
    drop(rt);
    for name in ["mp-s3", "mp-c", "mp-copy", "c1", "c2", "c3"] {
        let stored = file(&ops, name);
        assert!(stored.starts_with(&MAGIC), "{name}");
        assert!(!contains(&stored, &first[1000..1064]), "{name}");
    }
}

#[test]
fn damaged_or_foreign_files_are_refused_never_served() {
    let (c, ops) = setup();
    let g = gateway(&c, keys());
    let off = gateway(&c, Sse::default());
    let _keep = (g.clone(), off.clone());
    let rt = runtime();
    let url = serve(&rt, g, false);
    let without_keys = serve(&rt, off, false);
    let data = pattern(3 * SEGMENT, 8);
    let http = reqwest::Client::new();
    let put = |name: &str| {
        let req = http
            .put(format!("{url}/{name}"))
            .header(SSE.0, SSE.1)
            .body(data.clone());
        rt.block_on(async { send(req).await.ok() });
    };
    let get = |name: &str| rt.block_on(send(http.get(format!("{url}/{name}"))));

    put("obj");
    let good = file(&ops, "obj");
    let body = good.len() - (data.len() + 3 * 16);
    let cases: [(&str, Vec<u8>); 6] = [
        ("header bit", {
            let mut b = good.clone();
            b[body - 1] ^= 1;
            b
        }),
        ("first segment bit", {
            let mut b = good.clone();
            b[body + 10] ^= 1;
            b
        }),
        (
            "truncated at a segment",
            good[..good.len() - (SEGMENT + 16)].to_vec(),
        ),
        ("extended", [&good[..], &[0; 16]].concat()),
        (
            "replaced with plaintext",
            b"new content written through a mount".to_vec(),
        ),
        ("emptied", Vec::new()),
    ];
    for (what, bytes) in cases {
        overwrite(&ops, "obj", &bytes);
        let r = get("obj");
        assert_eq!(r.status, 403, "{what}: {}", r.text());
        assert!(
            r.text().contains("InvalidObjectState"),
            "{what}: {}",
            r.text()
        );
    }

    // Damage past the first segment: the response breaks off before the damaged bytes.
    put("late");
    let mut bytes = file(&ops, "late");
    let at = bytes.len() - 100;
    bytes[at] ^= 1;
    overwrite(&ops, "late", &bytes);
    let r = get("late");
    assert!(r.body.is_err(), "{}", r.status);
    let range = http
        .get(format!("{url}/late"))
        .header("range", format!("bytes={}-", 2 * SEGMENT));
    assert_eq!(rt.block_on(send(range)).status, 403);

    // A copy made through a mount has no xattrs: it is still known for what it is.
    put("src");
    let good = file(&ops, "src");
    overwrite(&ops, "copied", &good);
    assert_eq!(get("copied").bytes(), data);
    overwrite(&ops, "cut", &good[..good.len() - 40]);
    assert_eq!(get("cut").status, 403);
    // And its headers can't be rewritten into passing for plaintext.
    let onto_self = http
        .put(format!("{url}/copied"))
        .header("x-amz-copy-source", "/enc/copied")
        .header("x-amz-metadata-directive", "REPLACE");
    assert_eq!(rt.block_on(send(onto_self)).status, 409);

    // Without the keys: refused, for the original and for the copy.
    for name in ["src", "copied"] {
        let r = rt.block_on(send(http.get(format!("{without_keys}/{name}"))));
        assert_eq!(r.status, 403, "{name}");
        assert!(!contains(r.bytes(), &good[..32]), "{name}");
    }
}

/// A bucket whose writes go straight to the data nodes where they can.
fn direct_gateway(c: &Cluster) -> Gateway {
    let cfg = OpsConfig {
        max_io_bytes: 1 << 20,
        cache_leases: true,
        readahead_bytes: 0,
        direct_writes: Some(atlas_native_fuse::direct_write::DirectWrites {
            identity: None,
            timeout: Duration::from_secs(5),
            rdma: None,
        }),
        ..OpsConfig::default()
    };
    let mut bucket = c.bucket("enc", "enc", false);
    bucket.ops = Ops::new(c.client(), "enc", cfg);
    Gateway::new(vec![bucket], None).with_sse(keys())
}

/// Direct writes buffer up to a chunk, and the header of an encrypted object is written over the
/// start of the file after its content.
#[test]
fn encrypted_objects_read_back_with_direct_writes() {
    let (c, _ops) = setup();
    let g = direct_gateway(&c);
    let _keep = g.clone();
    let rt = runtime();
    let url = serve(&rt, g, false);
    rt.block_on(async {
        let http = reqwest::Client::new();
        for (i, len) in [1, 1000, (4 << 20) - 10, (4 << 20) + 5, 9 << 20]
            .into_iter()
            .enumerate()
        {
            let data = pattern(len, i as u8);
            let url = format!("{url}/direct-{len}");
            send(http.put(&url).header(SSE.0, SSE.1).body(data.clone()))
                .await
                .ok();
            reads_back(&http, &url, &HeaderMap::new(), &data).await;
        }
    });
}

#[test]
fn versions_of_encrypted_objects_are_listed_read_and_copied_as_content() {
    let (c, ops) = setup();
    let g = gateway(&c, keys());
    g.buckets().next().unwrap().set_versioning(true).unwrap();
    let _keep = g.clone();
    let rt = runtime();
    let url = serve(&rt, g, false);
    let (first, second) = (pattern(3 * SEGMENT + 7, 1), pattern(1000, 2));
    rt.block_on(async {
        let http = reqwest::Client::new();
        let object = format!("{url}/a");
        let put = send(http.put(&object).header(SSE.0, SSE.1).body(first.clone()))
            .await
            .ok();
        let v1 = put.header("x-amz-version-id").to_string();
        assert!(!v1.is_empty());
        send(http.put(&object).header(SSE.0, SSE.1).body(second.clone()))
            .await
            .ok();

        let old = format!("{object}?versionId={v1}");
        reads_back(&http, &old, &HeaderMap::new(), &first).await;
        let head = send(http.head(&old)).await.ok();
        assert_eq!(head.header(SSE.0), SSE.1);
        assert_eq!(head.header("x-amz-version-id"), v1);

        let listed = send(http.get(format!("{url}?versions"))).await.ok().text();
        for n in [first.len(), second.len()] {
            assert!(listed.contains(&format!("<Size>{n}</Size>")), "{listed}");
        }

        // A copy of an old version that asks for nothing is still not stored in the clear.
        let copied = send(
            http.put(format!("{url}/b"))
                .header("x-amz-copy-source", format!("/enc/a?versionId={v1}")),
        )
        .await
        .ok();
        assert_eq!(copied.header(SSE.0), SSE.1);
        reads_back(&http, &format!("{url}/b"), &HeaderMap::new(), &first).await;

        // In a versioned bucket a copy onto itself writes a new, encrypted version.
        send(
            http.put(&object)
                .header("x-amz-copy-source", "/enc/a")
                .header("x-amz-metadata-directive", "REPLACE"),
        )
        .await
        .ok();
        reads_back(&http, &object, &HeaderMap::new(), &second).await;
        reads_back(&http, &old, &HeaderMap::new(), &first).await;

        // SSE-C versions keep their own keys.
        let secret = format!("{url}/c");
        let key = customer("", 7);
        let put = send(http.put(&secret).headers(key.clone()).body(first.clone())).await;
        // Customer keys are only taken over TLS.
        assert_eq!(put.status, 400, "{}", put.text());
    });
    for name in ["a", "b"] {
        assert!(!contains(&file(&ops, name), &second[..64]));
        assert!(!contains(&file(&ops, name), &first[..64]));
    }
}

#[test]
fn lifecycle_size_filters_judge_the_content_of_an_encrypted_object() {
    let (c, _ops) = setup();
    let g = gateway(&c, keys());
    let bucket = g.buckets().next().unwrap().clone();
    let _keep = g.clone();
    let rt = runtime();
    let url = serve(&rt, g, false);
    rt.block_on(async {
        let http = reqwest::Client::new();
        send(
            http.put(format!("{url}/small"))
                .header(SSE.0, SSE.1)
                .body(pattern(1000, 3)),
        )
        .await
        .ok();
        // The file is longer than 1001 bytes; its content is not.
        let rules = "<LifecycleConfiguration><Rule><ID>small</ID><Status>Enabled</Status>\
            <Filter><ObjectSizeLessThan>1001</ObjectSizeLessThan></Filter>\
            <Expiration><Date>2020-01-01T00:00:00Z</Date></Expiration></Rule></LifecycleConfiguration>";
        send(
            http.put(format!("{url}?lifecycle"))
                .header("content-md5", base64(&Md5::checksum(rules.as_bytes())))
                .body(rules),
        )
        .await
        .ok();
    });
    let stop = std::sync::atomic::AtomicBool::new(false);
    let report = bucket.apply_lifecycle(None, false, &stop).unwrap();
    assert_eq!(report.expired, 1, "{report:?}");
}
