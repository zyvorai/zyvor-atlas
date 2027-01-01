// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! An in-process cluster and a SigV4 client that can send any header, for the tests that combine
//! features (`combined.rs`) and the ones that run the real binary (`binary.rs`).

use std::{
    collections::BTreeMap, io::Write, net::TcpListener, path::Path, sync::Arc, sync::Mutex,
    time::Duration,
};

use atlas_native::node::{
    DataNodeRole, DataNodeSpec, Listeners, MetadataRole, NativeNode, NodeConfig,
};
use atlas_native_fuse::{
    client::{Body, Client, ClientConfig, Retry},
    ops::{Ops, OpsConfig},
};
use atlas_native_s3::store::Bucket;
use reqwest::{header::HeaderMap, Method};
use ring::{digest, hmac};
use s3s::crypto::{Checksum as _, Md5};
use serde_json::{json, Value};

pub const TOKEN: &str = "s3-combined-cluster-token";
pub const ADMIN: (&str, &str) = ("admin", "admin-secret-0123456789");

pub fn bind() -> TcpListener {
    TcpListener::bind("127.0.0.1:0").unwrap()
}

pub struct Cluster {
    _td: tempfile::TempDir,
    meta: Vec<NativeNode>,
    _data: Vec<NativeNode>,
}

impl Cluster {
    pub fn start() -> Self {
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

    pub fn endpoints(&self) -> Vec<String> {
        self.meta
            .iter()
            .map(|n| format!("http://{}", n.http_addr()))
            .collect()
    }

    pub fn client(&self) -> Client {
        let mut cfg = ClientConfig::new(self.endpoints());
        cfg.token = Some(TOKEN.into());
        cfg.retry_for = Duration::from_secs(20);
        Client::new(cfg).unwrap()
    }

    pub fn create_fs(&self, id: &str) {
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
    pub fn ops(&self, fs: &str) -> Ops {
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

    pub fn bucket(&self, name: &str, fs: &str, read_only: bool) -> Bucket {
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

pub fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn base64(b: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(b)
}

pub fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8 ^ seed).collect()
}

/// The SSE-C key every byte of which is `byte`, as its header carries it.
pub fn customer_key(byte: u8) -> String {
    base64(&[byte; 32])
}

/// The three SSE-C headers for that key; `prefix` is `""` or `"copy-source-"`.
pub fn customer(prefix: &str, byte: u8) -> Vec<(String, String)> {
    let name = |n: &str| format!("x-amz-{prefix}server-side-encryption-customer-{n}");
    vec![
        (name("algorithm"), "AES256".into()),
        (name("key"), customer_key(byte)),
        (name("key-md5"), base64(&Md5::checksum(&[byte; 32]))),
    ]
}

pub fn header(name: &str, value: &str) -> Vec<(String, String)> {
    vec![(name.into(), value.into())]
}

/// The text of every `<tag>` element.
pub fn tags(xml: &str, tag: &str) -> Vec<String> {
    let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
    xml.split(&open)
        .skip(1)
        .filter_map(|s| s.split_once(&close).map(|(v, _)| v.to_string()))
        .collect()
}

pub struct Reply {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
}

impl Reply {
    pub fn header(&self, name: &str) -> String {
        self.headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    #[track_caller]
    pub fn ok(self) -> Reply {
        self.expect(200)
    }

    #[track_caller]
    pub fn expect(self, status: u16) -> Reply {
        assert_eq!(self.status, status, "{}", self.text());
        self
    }
}

/// A signing client for one endpoint (`http://host:port` or `https://...`).
#[derive(Clone)]
pub struct S3 {
    pub base: String,
    pub http: reqwest::Client,
}

fn mac(key: &[u8], data: &str) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data.as_bytes())
        .as_ref()
        .to_vec()
}

impl S3 {
    /// Sends a signed request. `query` is canonical: sorted, encoded, every name followed by
    /// `=`. The path needs no encoding. Every header is signed.
    pub async fn send(
        &self,
        method: &str,
        path: &str,
        query: &str,
        extra: &[(String, String)],
        body: impl Into<Vec<u8>>,
    ) -> Reply {
        let body: Vec<u8> = body.into();
        let (access, secret) = ADMIN;
        let now = time::OffsetDateTime::now_utc();
        let day = format!(
            "{:04}{:02}{:02}",
            now.year(),
            u8::from(now.month()),
            now.day()
        );
        let stamp = format!(
            "{day}T{:02}{:02}{:02}Z",
            now.hour(),
            now.minute(),
            now.second()
        );
        let host = self.base.split("//").nth(1).unwrap().to_string();
        let payload = hex(digest::digest(&digest::SHA256, &body).as_ref());
        let mut headers: Vec<(String, String)> = vec![
            ("host".into(), host),
            ("x-amz-content-sha256".into(), payload.clone()),
            ("x-amz-date".into(), stamp.clone()),
        ];
        headers.extend_from_slice(extra);
        headers.sort();
        let signed = headers
            .iter()
            .map(|h| h.0.as_str())
            .collect::<Vec<_>>()
            .join(";");
        let canonical: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
        let canonical = format!("{method}\n{path}\n{query}\n{canonical}\n{signed}\n{payload}");
        let scope = format!("{day}/us-east-1/s3/aws4_request");
        let to_sign = format!(
            "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
            hex(digest::digest(&digest::SHA256, canonical.as_bytes()).as_ref())
        );
        let mut key = mac(format!("AWS4{secret}").as_bytes(), &day);
        for part in ["us-east-1", "s3", "aws4_request"] {
            key = mac(&key, part);
        }
        let authorization = format!(
            "AWS4-HMAC-SHA256 Credential={access}/{scope}, SignedHeaders={signed}, Signature={}",
            hex(&mac(&key, &to_sign))
        );
        let mut url = format!("{}{path}", self.base);
        if !query.is_empty() {
            url = format!("{url}?{query}");
        }
        let mut req = self
            .http
            .request(Method::from_bytes(method.as_bytes()).unwrap(), url)
            .header("authorization", authorization)
            .body(body);
        for (k, v) in headers.iter().filter(|h| h.0 != "host") {
            req = req.header(k, v);
        }
        let r = req.send().await.unwrap();
        let (status, headers) = (r.status().as_u16(), r.headers().clone());
        let body = r.bytes().await.unwrap().to_vec();
        Reply {
            status,
            headers,
            body,
        }
    }

    pub async fn put(
        &self,
        path: &str,
        extra: &[(String, String)],
        body: impl Into<Vec<u8>>,
    ) -> Reply {
        self.send("PUT", path, "", extra, body).await
    }

    pub async fn get(&self, path: &str, query: &str, extra: &[(String, String)]) -> Reply {
        self.send("GET", path, query, extra, Vec::new()).await
    }

    /// A multipart upload of `parts` to `path`; `create` and `each` are the headers of the
    /// creation and of every part. Returns the completion's reply.
    pub async fn multipart(
        &self,
        path: &str,
        create: &[(String, String)],
        each: &[(String, String)],
        parts: &[Vec<u8>],
    ) -> Reply {
        let created = self.send("POST", path, "uploads=", create, "").await.ok();
        let id = tags(&created.text(), "UploadId").remove(0);
        let mut listed = String::new();
        for (i, data) in parts.iter().enumerate() {
            let n = i + 1;
            let r = self
                .send(
                    "PUT",
                    path,
                    &format!("partNumber={n}&uploadId={id}"),
                    each,
                    data.clone(),
                )
                .await
                .ok();
            listed += &format!(
                "<Part><PartNumber>{n}</PartNumber><ETag>{}</ETag></Part>",
                r.header("etag")
            );
        }
        let done = self
            .send(
                "POST",
                path,
                &format!("uploadId={id}"),
                &[],
                format!("<CompleteMultipartUpload>{listed}</CompleteMultipartUpload>"),
            )
            .await
            .ok();
        assert!(!done.text().contains("<Error>"), "{}", done.text());
        done
    }

    /// `DeleteObjects` of `(key, version)` pairs.
    pub async fn delete_objects(&self, bucket: &str, objects: &[(&str, Option<&str>)]) -> Reply {
        let mut xml = String::from("<Delete>");
        for (key, version) in objects {
            xml += &format!("<Object><Key>{key}</Key>");
            if let Some(v) = version {
                xml += &format!("<VersionId>{v}</VersionId>");
            }
            xml += "</Object>";
        }
        xml += "</Delete>";
        let md5 = header("content-md5", &base64(&Md5::checksum(xml.as_bytes())));
        self.send("POST", &format!("/{bucket}"), "delete=", &md5, xml)
            .await
    }
}

/// Where a test's audit log goes.
#[derive(Clone, Default)]
pub struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    pub fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
    pub fn records(&self) -> Vec<Value> {
        self.text()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}
