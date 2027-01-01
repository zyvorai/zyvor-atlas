// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Conditional deletes (`If-Match` and per-entry `ETag`) and bucket tagging against an in-process
//! cluster.

#[allow(dead_code)]
mod harness;

use std::{
    collections::{BTreeSet, HashMap},
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpStream},
    sync::{
        atomic::{AtomicU16, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use atlas_native_fuse::{
    client::{Client, ClientConfig},
    ops::{Ops, OpsConfig},
};
use atlas_native_s3::{
    iam::{self, Iam},
    object_lock::LockConfig,
    service::{Gateway, Grant},
    store::Bucket,
    tagging::Tags,
};
use harness::*;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as ConnBuilder,
};
use s3s::{auth::SimpleAuth, crypto::Checksum as _, crypto::Md5};
use serde_json::{json, Value};

fn gateway(c: &Cluster) -> Gateway {
    let grants = HashMap::from([(ADMIN.0.to_string(), Grant::default())]);
    Gateway::new(vec![c.bucket("data", "data", false)], Some(grants))
}

fn serve(rt: &tokio::runtime::Runtime, gateway: Gateway) -> S3 {
    let mut keys = SimpleAuth::new();
    keys.register(ADMIN.0.into(), ADMIN.1.into());
    let service = iam::service_builder(gateway, keys).build();
    let listener = bind();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    rt.spawn(async move {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let http = ConnBuilder::new(TokioExecutor::new());
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let conn = http
                .serve_connection(TokioIo::new(socket), service.clone())
                .into_owned();
            tokio::spawn(async move {
                let _ = conn.await;
            });
        }
    });
    S3 {
        base: format!("http://{addr}"),
        http: reqwest::Client::new(),
    }
}

fn setup() -> (Cluster, tokio::runtime::Runtime, Bucket) {
    let c = Cluster::start();
    c.create_fs("data");
    let fs = c.bucket("data", "data", false);
    (c, runtime(), fs)
}

async fn put(s3: &S3, key: &str, body: &str) -> (String, String) {
    let r = s3.put(&format!("/data/{key}"), &[], body).await.ok();
    (r.header("etag"), r.header("x-amz-version-id"))
}

async fn delete(s3: &S3, key: &str, if_match: &str) -> Reply {
    let h = header("if-match", if_match);
    s3.send("DELETE", &format!("/data/{key}"), "", &h, "").await
}

/// `DeleteObjects` of `(key, etag, version)` entries.
async fn delete_many(s3: &S3, entries: &[(&str, &str, Option<&str>)]) -> Reply {
    let mut xml = String::from("<Delete>");
    for (key, etag, version) in entries {
        xml += &format!("<Object><Key>{key}</Key><ETag>{etag}</ETag>");
        if let Some(v) = version {
            xml += &format!("<VersionId>{v}</VersionId>");
        }
        xml += "</Object>";
    }
    xml += "</Delete>";
    let md5 = header("content-md5", &base64(&Md5::checksum(xml.as_bytes())));
    s3.send("POST", "/data", "delete=", &md5, xml).await
}

#[test]
fn unversioned_deletes_need_the_current_etag() {
    let (c, rt, fs) = setup();
    let s3 = serve(&rt, gateway(&c));
    rt.block_on(async {
        let (etag, _) = put(&s3, "dir/a", "one").await;
        delete(&s3, "dir/a", "\"0123456789abcdef0123456789abcdef\"")
            .await
            .expect(412);
        delete(&s3, "dir/a", &format!("W/{etag}")).await.expect(412);
        delete(&s3, "gone", &etag).await.expect(404);
        delete(&s3, "gone", "*").await.expect(404);
        // A prefix is not an object.
        delete(&s3, "dir", "*").await.expect(404);
        for h in ["x-amz-if-match-size", "x-amz-if-match-last-modified-time"] {
            let value = if h.ends_with("size") {
                "3"
            } else {
                "Tue, 01 Dec 2026 00:00:00 GMT"
            };
            s3.send("DELETE", "/data/dir/a", "", &header(h, value), "")
                .await
                .expect(501);
        }
        s3.get("/data/dir/a", "", &[]).await.ok();
        delete(&s3, "dir/a", &etag).await.expect(204);
        s3.get("/data/dir/a", "", &[]).await.expect(404);

        put(&s3, "b", "two").await;
        delete(&s3, "b", "*").await.expect(204);
        s3.get("/data/b", "", &[]).await.expect(404);

        // Directory markers cannot be removed atomically, so they are refused.
        s3.put("/data/marker/", &[], "").await.ok();
        delete(&s3, "marker/", "*").await.expect(501);
        s3.get("/data/marker/", "", &[]).await.ok();

        // A retained object stays.
        let (etag, _) = put(&s3, "locked", "three").await;
        fs.set_retention("locked", None, 4_000_000_000).unwrap();
        delete(&s3, "locked", &etag).await.expect(403);
        delete(&s3, "locked", "*").await.expect(403);
        delete(&s3, "locked", "\"beef\"").await.expect(412);
        s3.get("/data/locked", "", &[]).await.ok();
    });
    // The emptied directory went with its last object.
    assert!(fs.head("dir/a").is_err());
    assert!(fs.list("dir/", None, None, 10).unwrap().0.is_empty());
}

#[test]
fn a_batch_judges_each_entry() {
    let (c, rt, fs) = setup();
    let s3 = serve(&rt, gateway(&c));
    rt.block_on(async {
        let (a, _) = put(&s3, "a", "a").await;
        put(&s3, "b", "b").await;
        put(&s3, "c", "c").await;
        put(&s3, "d", "d").await;
        let r = delete_many(
            &s3,
            &[
                ("a", &a, None),
                ("b", "\"beef\"", None),
                ("c", "*", None),
                ("gone", "*", None),
                ("d", "*", Some("null")),
            ],
        )
        .await
        .ok();
        let text = r.text();
        assert_eq!(tags(&text, "Deleted").len(), 2, "{text}");
        assert_eq!(
            tags(&text, "Code"),
            ["PreconditionFailed", "NoSuchKey", "NotImplemented"],
            "{text}"
        );
    });
    for (key, there) in [("a", false), ("b", true), ("c", false), ("d", true)] {
        assert_eq!(fs.head(key).is_ok(), there, "{key}");
    }
}

#[test]
fn versioned_deletes_add_a_marker_only_when_the_condition_holds() {
    let (c, rt, fs) = setup();
    let s3 = serve(&rt, gateway(&c));
    fs.set_versioning(true).unwrap();
    fs.set_object_lock(&LockConfig::default()).unwrap();
    rt.block_on(async {
        let (old, _) = put(&s3, "a", "one").await;
        let (new, v2) = put(&s3, "a", "two").await;
        // Only the current version is judged.
        delete(&s3, "a", &old).await.expect(412);
        assert_eq!(fs.versions("a").unwrap().len(), 2);
        // Naming a version and a condition is refused.
        let h = header("if-match", &new);
        s3.send("DELETE", "/data/a", &format!("versionId={v2}"), &h, "")
            .await
            .expect(501);
        assert_eq!(fs.versions("a").unwrap().len(), 2);

        let r = delete(&s3, "a", &new).await.expect(204);
        assert_eq!(r.header("x-amz-delete-marker"), "true");
        let marker = r.header("x-amz-version-id");
        assert_eq!(fs.delete_marker("a").unwrap(), Some(marker));
        s3.get("/data/a", "", &[]).await.expect(404);
        let r = s3
            .get("/data/a", &format!("versionId={v2}"), &[])
            .await
            .ok();
        assert_eq!(r.body, b"two");
        // Behind a delete marker there is no object, and no second marker is added.
        delete(&s3, "a", "*").await.expect(412);
        delete(&s3, "a", &new).await.expect(412);
        delete(&s3, "never", "*").await.expect(404);
        assert_eq!(fs.versions("a").unwrap().len(), 3);
        assert!(fs.versions("never").unwrap().is_empty());

        // A retained, held version is kept behind the marker, as without a condition.
        let (etag, v) = put(&s3, "held", "keep").await;
        fs.set_retention("held", None, 4_000_000_000).unwrap();
        fs.set_legal_hold("held", None, true).unwrap();
        delete(&s3, "held", &etag).await.expect(204);
        let r = s3
            .get("/data/held", &format!("versionId={v}"), &[])
            .await
            .ok();
        assert_eq!(r.body, b"keep");
        assert_eq!(fs.legal_hold("held", Some(&v)).unwrap(), Some(true));
        assert_eq!(fs.retention("held", Some(&v)).unwrap(), 4_000_000_000);
    });
}

#[test]
fn a_suspended_bucket_replaces_the_null_version_and_respects_its_lock() {
    let (c, rt, fs) = setup();
    let s3 = serve(&rt, gateway(&c));
    fs.set_versioning(true).unwrap();
    let (_, kept) = rt.block_on(put(&s3, "a", "enabled"));
    fs.set_versioning(false).unwrap();
    rt.block_on(async {
        let (etag, _) = put(&s3, "a", "null").await;
        delete(&s3, "a", "\"beef\"").await.expect(412);
        let r = delete(&s3, "a", &etag).await.expect(204);
        assert_eq!(r.header("x-amz-version-id"), "null");
        // The null version is gone; the one from before the suspension is not.
        s3.get("/data/a", "versionId=null", &[]).await.expect(405);
        let r = s3
            .get("/data/a", &format!("versionId={kept}"), &[])
            .await
            .ok();
        assert_eq!(r.body, b"enabled");

        let (etag, _) = put(&s3, "locked", "null").await;
        fs.set_retention("locked", None, 4_000_000_000).unwrap();
        delete(&s3, "locked", &etag).await.expect(403);
        s3.get("/data/locked", "", &[]).await.ok();
    });
    assert_eq!(fs.versions("locked").unwrap().len(), 1);
}

type Hook = Box<dyn FnOnce() + Send>;

/// What [`proxy`] does with the next conditional unlink.
#[derive(Default)]
struct Fault {
    /// Runs before the next one is forwarded: a change that lands after the object was judged.
    before: Mutex<Option<Hook>>,
    /// If not zero, the status of a cluster that cannot do it: 404 or 409.
    refuse: AtomicU16,
}

/// Forwards to one metadata node, applying `fault` to conditional unlinks.
fn proxy(upstream: SocketAddr, fault: Arc<Fault>) -> String {
    fn relay(mut client: TcpStream, upstream: SocketAddr, fault: &Fault) -> std::io::Result<()> {
        let mut reader = BufReader::new(client.try_clone()?);
        let (mut head, mut len) = (String::new(), 0usize);
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line)? == 0 {
                return Ok(());
            }
            if line == "\r\n" {
                break;
            }
            let lower = line.to_ascii_lowercase();
            if let Some(v) = lower.strip_prefix("content-length:") {
                len = v.trim().parse().unwrap();
            }
            if !lower.starts_with("connection:") {
                head.push_str(&line);
            }
        }
        let mut body = vec![0; len];
        reader.read_exact(&mut body)?;
        if head.lines().next().unwrap_or("").contains("/unlink-if") {
            let refuse = fault.refuse.load(Ordering::SeqCst);
            if refuse != 0 {
                let (reason, text) = match refuse {
                    404 => ("Not Found", "no such route"),
                    _ => ("Conflict", r#"{"code":"unsupported","error":"not yet"}"#),
                };
                return write!(
                    client,
                    "HTTP/1.1 {refuse} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
                    text.len()
                );
            }
            let hook = fault.before.lock().unwrap().take();
            if let Some(hook) = hook {
                hook();
            }
        }
        let mut node = TcpStream::connect(upstream)?;
        write!(node, "{head}Connection: close\r\n\r\n")?;
        node.write_all(&body)?;
        std::io::copy(&mut node, &mut client)?;
        Ok(())
    }
    let listener = bind();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let fault = fault.clone();
            std::thread::spawn(move || relay(conn, upstream, &fault));
        }
    });
    format!("http://{addr}")
}

/// A gateway whose conditional unlinks go through `fault`.
fn faulty(c: &Cluster, rt: &tokio::runtime::Runtime, fault: &Arc<Fault>) -> S3 {
    let endpoints = c
        .endpoints()
        .iter()
        .map(|e| {
            proxy(
                e.trim_start_matches("http://").parse().unwrap(),
                fault.clone(),
            )
        })
        .collect();
    let mut cfg = ClientConfig::new(endpoints);
    cfg.token = Some(TOKEN.into());
    cfg.retry_for = Duration::from_secs(20);
    let ops = Ops::new(
        Client::new(cfg).unwrap(),
        "data",
        OpsConfig {
            max_io_bytes: 1 << 20,
            cache_leases: true,
            readahead_bytes: 0,
            ..OpsConfig::default()
        },
    );
    let mut bucket = c.bucket("data", "data", false);
    bucket.ops = ops;
    let grants = HashMap::from([(ADMIN.0.to_string(), Grant::default())]);
    serve(rt, Gateway::new(vec![bucket], Some(grants)))
}

/// The object changes between being judged and being removed: the cluster refuses the removal
/// and the delete is judged again.
#[test]
fn a_change_after_the_judgement_stops_the_removal() {
    let (c, rt, fs) = setup();
    let fs = Arc::new(fs);
    let direct = serve(&rt, gateway(&c));
    let fault: Arc<Fault> = Arc::default();
    let held = faulty(&c, &rt, &fault);
    let arm = |hook: Hook| *fault.before.lock().unwrap() = Some(hook);
    let ran = || assert!(fault.before.lock().unwrap().is_none(), "not intercepted");
    let overwrite = |key: &str| -> Hook {
        let (s3, path, handle) = (direct.clone(), format!("/data/{key}"), rt.handle().clone());
        Box::new(move || {
            handle.block_on(s3.put(&path, &[], "newer")).ok();
        })
    };

    let (etag, _) = rt.block_on(put(&direct, "plain", "older"));
    let b = fs.clone();
    arm(Box::new(move || {
        b.set_retention("plain", None, 4_000_000_000).unwrap();
    }));
    rt.block_on(delete(&held, "plain", &etag)).expect(403);
    ran();
    assert!(fs.head("plain").is_ok());

    for versioned in [false, true] {
        if versioned {
            fs.set_versioning(true).unwrap();
        }
        let key = format!("overwritten-{versioned}");
        let (etag, _) = rt.block_on(put(&direct, &key, "older"));
        arm(overwrite(&key));
        rt.block_on(delete(&held, &key, &etag)).expect(412);
        ran();
        let got = rt
            .block_on(direct.get(&format!("/data/{key}"), "", &[]))
            .ok();
        assert_eq!(got.body, b"newer");
        assert_eq!(fs.delete_marker(&key).unwrap(), None);

        // `*` still holds for the newer object, which is what goes.
        let key = format!("any-{versioned}");
        rt.block_on(put(&direct, &key, "older"));
        arm(overwrite(&key));
        rt.block_on(delete(&held, &key, "*")).expect(204);
        ran();
        assert!(fs.head(&key).is_err());

        // A change that leaves the ETag alone only means judging again.
        let key = format!("tagged-{versioned}");
        let (etag, _) = rt.block_on(put(&direct, &key, "older"));
        let (b, k) = (fs.clone(), key.clone());
        arm(Box::new(move || {
            b.set_tags(&k, None, &Tags::from([("a".into(), "b".into())]))
                .unwrap();
        }));
        rt.block_on(delete(&held, &key, &etag)).expect(204);
        ran();
        assert!(fs.head(&key).is_err());
    }

    // A lock placed after the judgement holds where the delete would destroy the object.
    // Suspended: the current object is the `null` version, which a delete destroys.
    fs.set_versioning(false).unwrap();
    let (etag, _) = rt.block_on(put(&direct, "locked", "older"));
    let b = fs.clone();
    arm(Box::new(move || {
        b.set_retention("locked", None, 4_000_000_000).unwrap();
    }));
    rt.block_on(delete(&held, "locked", &etag)).expect(403);
    ran();
    assert!(fs.head("locked").is_ok());
}

#[test]
fn a_cluster_without_conditional_unlink_refuses_the_delete() {
    let (c, rt, fs) = setup();
    let fault: Arc<Fault> = Arc::default();
    let s3 = faulty(&c, &rt, &fault);
    for versioned in [false, true] {
        if versioned {
            fs.set_versioning(true).unwrap();
        }
        for (refuse, status) in [(404, 501), (409, 503)] {
            fault.refuse.store(refuse, Ordering::SeqCst);
            rt.block_on(async {
                let key = format!("k-{versioned}-{refuse}");
                let (etag, _) = put(&s3, &key, "v").await;
                delete(&s3, &key, &etag).await.expect(status);
                s3.get(&format!("/data/{key}"), "", &[]).await.ok();
                assert_eq!(fs.delete_marker(&key).unwrap(), None);
            });
        }
    }
}

/// An overwrite and a delete, each on the same ETag and through its own gateway: exactly one of
/// the two takes effect.
#[test]
fn a_conditional_delete_races_conditional_writes_atomically() {
    let (c, rt, fs) = setup();
    let one = serve(&rt, gateway(&c));
    let two = serve(&rt, gateway(&c));
    for versioned in [false, true] {
        if versioned {
            fs.set_versioning(true).unwrap();
        }
        rt.block_on(async {
            let mut deletes = 0;
            for i in 0..16 {
                let key = format!("race-{versioned}-{i}");
                let (etag, _) = put(&one, &key, "before").await;
                let h = header("if-match", &etag);
                let path = format!("/data/{key}");
                let (w, d) = tokio::join!(one.put(&path, &h, "after"), async {
                    tokio::time::sleep(Duration::from_millis(20 * i)).await;
                    two.send("DELETE", &path, "", &h, "").await
                });
                let after = one.get(&path, "", &[]).await;
                match (w.status, d.status) {
                    (200, 412) => assert_eq!(after.body, b"after", "{key}"),
                    (404 | 412, 204) => {
                        deletes += 1;
                        assert_eq!(after.status, 404, "{key}");
                    }
                    other => panic!("{key}: {other:?}: {} {}", w.text(), d.text()),
                }
            }
            println!("versioned {versioned}: the delete won {deletes} of 16");
        });
    }
}

/// An unconditional overwrite is never removed by a delete conditional on the old content.
#[test]
fn a_conditional_delete_never_removes_a_newer_object() {
    let (c, rt, fs) = setup();
    let one = serve(&rt, gateway(&c));
    let two = serve(&rt, gateway(&c));
    for versioned in [false, true] {
        if versioned {
            fs.set_versioning(true).unwrap();
        }
        rt.block_on(async {
            for i in 0..16 {
                let key = format!("newer-{versioned}-{i}");
                let (etag, _) = put(&one, &key, "before").await;
                let path = format!("/data/{key}");
                let (w, d) = tokio::join!(one.put(&path, &[], "after"), delete(&two, &key, &etag));
                w.ok();
                assert!(matches!(d.status, 204 | 412 | 404), "{}", d.text());
                let after = one.get(&path, "", &[]).await;
                // The delete came first or lost: either way the newer object is there.
                assert_eq!(after.body, b"after", "{key} {}", d.status);
            }
        });
    }
}

#[test]
fn bucket_tags_are_set_replaced_read_and_removed() {
    let (c, rt, fs) = setup();
    let s3 = serve(&rt, gateway(&c));
    let body = |tags: &[(String, String)]| {
        let set: String = tags
            .iter()
            .map(|(k, v)| format!("<Tag><Key>{k}</Key><Value>{v}</Value></Tag>"))
            .collect();
        format!("<Tagging><TagSet>{set}</TagSet></Tagging>")
    };
    let numbered = |n: usize| -> Vec<(String, String)> {
        (0..n).map(|i| (format!("k{i}"), "v".into())).collect()
    };
    let one = |k: &str, v: &str| vec![(k.to_string(), v.to_string())];
    rt.block_on(async {
        let put = |xml: String| {
            let s3 = s3.clone();
            async move {
                let md5 = header("content-md5", &base64(&Md5::checksum(xml.as_bytes())));
                s3.send("PUT", "/data", "tagging=", &md5, xml).await
            }
        };
        let get = || s3.get("/data", "tagging=", &[]);
        let none = get().await.expect(404);
        assert!(none.text().contains("NoSuchTagSet"), "{}", none.text());

        put(body(&numbered(50))).await.ok();
        assert_eq!(tags(&get().await.ok().text(), "Key").len(), 50);
        put(body(&one("team", "storage"))).await.ok();
        let got = get().await.ok().text();
        assert_eq!(tags(&got, "Key"), ["team"]);
        assert_eq!(tags(&got, "Value"), ["storage"]);

        let long = "x".repeat(129);
        for bad in [
            numbered(51),
            one("aws:x", "v"),
            one(&long, "v"),
            one("k", &"x".repeat(257)),
            one("k", "a,b"),
            [one("k", "1"), one("k", "2")].concat(),
        ] {
            let r = put(body(&bad)).await.expect(400);
            assert!(r.text().contains("InvalidTag"), "{}", r.text());
        }
        // Refused requests changed nothing.
        assert_eq!(tags(&get().await.ok().text(), "Key"), ["team"]);
        assert_eq!(fs.bucket_tags().unwrap(), one("team", "storage"));

        for _ in 0..2 {
            s3.send("DELETE", "/data", "tagging=", &[], "")
                .await
                .expect(204);
        }
        get().await.expect(404);
        put(body(&one("a", "b"))).await.ok();
        put(body(&[])).await.ok();
        get().await.expect(404);
    });
}

fn policed(c: &Cluster, actions: Value, deny: Value) -> Gateway {
    let mut statements = vec![json!({ "Effect": "Allow", "Action": actions,
        "Resource": ["arn:aws:s3:::data", "arn:aws:s3:::data/*"] })];
    if !deny.is_null() {
        statements
            .push(json!({ "Effect": "Deny", "Action": deny, "Resource": "arn:aws:s3:::data*" }));
    }
    let policy = json!({ "keys": { "admin": { "Statement": statements } } });
    let iam = Iam::parse(
        policy.to_string().as_bytes(),
        std::path::Path::new("."),
        &BTreeSet::from(["admin"]),
        &BTreeSet::from(["data"]),
        None,
    )
    .unwrap();
    gateway(c).with_iam(iam)
}

#[test]
fn policies_cover_bucket_tags_and_etag_comparison() {
    let (c, rt, fs) = setup();
    let writer = serve(
        &rt,
        policed(&c, json!(["s3:PutObject", "s3:DeleteObject"]), Value::Null),
    );
    let tagger = serve(
        &rt,
        policed(
            &c,
            json!(["s3:GetBucketTagging", "s3:PutBucketTagging"]),
            Value::Null,
        ),
    );
    let denied = serve(
        &rt,
        policed(&c, json!("s3:*"), json!("s3:PutBucketTagging")),
    );
    let xml = "<Tagging><TagSet><Tag><Key>a</Key><Value>b</Value></Tag></TagSet></Tagging>";
    rt.block_on(async {
        // Without the actions nothing is allowed.
        for (method, body) in [("PUT", xml), ("GET", ""), ("DELETE", "")] {
            writer
                .send(method, "/data", "tagging=", &[], body)
                .await
                .expect(403);
        }
        tagger.send("PUT", "/data", "tagging=", &[], xml).await.ok();
        // Removing is the same permission as setting.
        denied
            .send("DELETE", "/data", "tagging=", &[], "")
            .await
            .expect(403);
        denied.get("/data", "tagging=", &[]).await.ok();
        tagger
            .send("DELETE", "/data", "tagging=", &[], "")
            .await
            .expect(204);

        // Comparing an ETag needs s3:GetObject; `*` does not.
        let (etag, _) = put(&writer, "a", "a").await;
        delete(&writer, "a", &etag).await.expect(403);
        delete(&writer, "a", "\"beef\"").await.expect(403);
        let r = delete_many(&writer, &[("a", &etag, None)]).await.ok();
        assert_eq!(tags(&r.text(), "Code"), ["AccessDenied"]);
        assert!(fs.head("a").is_ok());
        delete(&writer, "a", "*").await.expect(204);
    });
}
