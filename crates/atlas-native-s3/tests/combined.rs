// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Features used together: encryption with versioning and copies, policies with notifications
//! and the audit log, lifecycle with Object Lock. Served the way the binary serves them; a
//! connection marked as TLS stands in for TLS (`binary.rs` uses the real thing).

mod harness;

use std::{
    collections::{BTreeSet, HashMap},
    io::{Read, Write},
    net::TcpListener,
    sync::{atomic::AtomicBool, Arc, Mutex},
    time::Duration,
};

use atlas_native_s3::{
    audit::{AuditLog, ConnInfo, Front},
    iam::{self, Iam},
    lifecycle::{Lifecycle, Rule},
    notify::{NotificationsSpec, Notifier},
    object_lock::LockConfig,
    service::{Gateway, Grant},
    sse::{LocalKeys, Sse},
};
use harness::*;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as ConnBuilder,
};
use s3s::auth::SimpleAuth;
use serde_json::{json, Value};

const MIB: usize = 1 << 20;

fn sse() -> Sse {
    let file = format!(r#"{{"active":"k1","keys":{{"k1":"{}"}}}}"#, "5a".repeat(32));
    Sse::new(
        Some(Arc::new(LocalKeys::parse(file.as_bytes()).unwrap())),
        true,
    )
}

fn gateway(c: &Cluster) -> Gateway {
    let grants = HashMap::from([(ADMIN.0.to_string(), Grant::default())]);
    Gateway::new(vec![c.bucket("data", "data", false)], Some(grants)).with_sse(sse())
}

/// Serves `gateway` with its audit log; `tls` says its connections count as TLS.
fn serve(rt: &tokio::runtime::Runtime, gateway: Gateway, tls: bool, log: &Captured) -> S3 {
    let mut keys = SimpleAuth::new();
    keys.register(ADMIN.0.into(), ADMIN.1.into());
    let service = iam::service_builder(gateway, keys).build();
    let log = AuditLog::new(log.clone());
    let listener = bind();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    rt.spawn(async move {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let http = ConnBuilder::new(TokioExecutor::new());
        loop {
            let (socket, peer) = listener.accept().await.unwrap();
            let conn = ConnInfo {
                peer: Some(peer.ip()),
                tls,
            };
            let front = Front::new(service.clone(), conn, Some(log.clone()));
            let conn = http
                .serve_connection(TokioIo::new(socket), front)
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

/// A webhook that accepts everything and keeps each request body.
fn webhook() -> (String, Arc<Mutex<Vec<Value>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/hook", listener.local_addr().unwrap());
    let got = Arc::new(Mutex::new(Vec::new()));
    let kept = got.clone();
    std::thread::spawn(move || {
        for socket in listener.incoming() {
            let mut socket = socket.unwrap();
            let kept = kept.clone();
            std::thread::spawn(move || {
                let mut buf = Vec::new();
                let mut chunk = [0; 4096];
                loop {
                    let n = socket.read(&mut chunk).unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    while let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..at]).to_ascii_lowercase();
                        let len: usize = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .map_or(0, |v| v.trim().parse().unwrap());
                        if buf.len() < at + 4 + len {
                            break;
                        }
                        let body = serde_json::from_slice(&buf[at + 4..at + 4 + len]).unwrap();
                        kept.lock().unwrap().push(body);
                        buf.drain(..at + 4 + len);
                        let _ = socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n");
                    }
                }
            });
        }
    });
    (url, got)
}

fn notifier(url: &str) -> Arc<Notifier> {
    let spec: NotificationsSpec = serde_json::from_value(json!({ "destinations": [{
        "id": "all", "url": url, "bucket": "data", "allow_http": true,
        "events": ["s3:ObjectCreated:*", "s3:ObjectRemoved:*"],
        "secret": "webhook-secret-0123456789",
    }]}))
    .unwrap();
    Notifier::start(spec, &BTreeSet::from(["data"])).unwrap()
}

/// `(event, key)` of every event delivered once the queue has drained.
fn events(
    rt: &tokio::runtime::Runtime,
    n: &Notifier,
    got: &Mutex<Vec<Value>>,
) -> Vec<(String, String)> {
    rt.block_on(n.shutdown(Duration::from_secs(10)));
    got.lock()
        .unwrap()
        .iter()
        .map(|v| {
            let r = &v["Records"][0];
            (
                r["eventName"].as_str().unwrap().to_string(),
                r["s3"]["object"]["key"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

/// The id of `key`'s latest version, as a client lists it.
async fn latest(s3: &S3, key: &str) -> String {
    let r = s3
        .get("/data", &format!("prefix={key}&versions="), &[])
        .await
        .ok();
    let first = tags(&r.text(), "Version").remove(0);
    assert_eq!(tags(&first, "Key"), [key]);
    tags(&first, "VersionId").remove(0)
}

fn setup() -> Cluster {
    let c = Cluster::start();
    c.create_fs("data");
    c
}

/// Reads version `id` of `key` with `extra` headers and compares it with `data`.
async fn reads(s3: &S3, key: &str, id: &str, extra: &[(String, String)], data: &[u8]) {
    let r = s3
        .get(&format!("/data/{key}"), &format!("versionId={id}"), extra)
        .await
        .ok();
    assert_eq!(r.body.len(), data.len(), "{key} {id}");
    assert!(r.body == data, "{key} {id}: the content differs");
}

#[test]
fn encrypted_multipart_versions_are_kept_and_copied() {
    let c = setup();
    let b = c.bucket("data", "data", false);
    b.set_versioning(true).unwrap();
    let rt = runtime();
    let log = Captured::default();
    let s3 = serve(&rt, gateway(&c), true, &log);
    rt.block_on(async {
        let s3_header = header("x-amz-server-side-encryption", "AES256");
        for (key, create, each, read) in [
            ("s3", s3_header.clone(), vec![], vec![]),
            (
                "c",
                customer("", 0x41),
                customer("", 0x41),
                customer("", 0x41),
            ),
        ] {
            let first = [pattern(5 * MIB, 1), pattern(70_000, 2)];
            s3.multipart(&format!("/data/{key}"), &create, &each, &first)
                .await;
            let v1 = latest(&s3, key).await;
            let second = [pattern(5 * MIB + 3, 3), pattern(10, 4)];
            s3.multipart(&format!("/data/{key}"), &create, &each, &second)
                .await;
            let v2 = latest(&s3, key).await;
            assert!(!v1.is_empty() && !v2.is_empty() && v1 != v2);
            let (first, second) = (first.concat(), second.concat());
            reads(&s3, key, &v1, &read, &first).await;
            reads(&s3, key, &v2, &read, &second).await;

            // The noncurrent version, copied: still encrypted, and the source named.
            let mut extra = header("x-amz-copy-source", &format!("/data/{key}?versionId={v1}"));
            if key == "c" {
                // Without the source's key nothing is copied, and with another key neither.
                s3.put("/data/c-copy", &extra, "").await.expect(400);
                let mut wrong = extra.clone();
                wrong.extend(customer("copy-source-", 0x42));
                wrong.extend(customer("", 0x43));
                s3.put("/data/c-copy", &wrong, "").await.expect(403);
                extra.extend(customer("copy-source-", 0x41));
                // A copy of an encrypted object is not stored in the clear.
                let plain = s3.put("/data/c-copy", &extra, "").await.ok();
                assert_eq!(plain.header("x-amz-server-side-encryption"), "AES256");
                reads(
                    &s3,
                    "c-copy",
                    &plain.header("x-amz-version-id"),
                    &[],
                    &first,
                )
                .await;
                extra.extend(customer("", 0x43));
            }
            let copy = s3.put(&format!("/data/{key}-copy"), &extra, "").await.ok();
            assert_eq!(copy.header("x-amz-copy-source-version-id"), v1);
            let read_copy = if key == "c" {
                customer("", 0x43)
            } else {
                vec![]
            };
            reads(
                &s3,
                &format!("{key}-copy"),
                &copy.header("x-amz-version-id"),
                &read_copy,
                &first,
            )
            .await;

            // A range of the noncurrent version becomes part of a new encrypted upload.
            let path = format!("/data/{key}-part");
            let created = s3.send("POST", &path, "uploads=", &create, "").await.ok();
            let id = tags(&created.text(), "UploadId").remove(0);
            let mut extra = header("x-amz-copy-source", &format!("/data/{key}?versionId={v1}"));
            extra.extend(header("x-amz-copy-source-range", "bytes=65530-200000"));
            extra.extend(each.clone());
            if key == "c" {
                extra.extend(customer("copy-source-", 0x41));
            }
            let part = s3
                .send(
                    "PUT",
                    &path,
                    &format!("partNumber=1&uploadId={id}"),
                    &extra,
                    "",
                )
                .await
                .ok();
            let etag = tags(&part.text(), "ETag").remove(0);
            s3.send(
                "POST",
                &path,
                &format!("uploadId={id}"),
                &[],
                format!(
                    "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{etag}</ETag>\
                     </Part></CompleteMultipartUpload>"
                ),
            )
            .await
            .ok();
            let got = s3.get(&path, "", &read).await.ok();
            assert!(
                got.body == first[65530..=200_000],
                "{key}: the part differs"
            );

            // Restoring the old version onto its own key makes a third version.
            let mut extra = header("x-amz-copy-source", &format!("/data/{key}?versionId={v1}"));
            if key == "c" {
                extra.extend(customer("copy-source-", 0x41));
                extra.extend(customer("", 0x41));
            }
            let restored = s3.put(&format!("/data/{key}"), &extra, "").await.ok();
            let v3 = restored.header("x-amz-version-id");
            reads(&s3, key, &v3, &read, &first).await;
            reads(&s3, key, &v2, &read, &second).await;
        }
    });
    let text = log.text();
    for byte in [0x41, 0x42, 0x43] {
        assert!(!text.contains(&customer_key(byte)), "a key was logged");
        for (name, value) in customer("", byte) {
            if name.ends_with("md5") {
                assert!(!text.contains(&value), "a key digest was logged");
            }
        }
    }
    assert!(!text.contains(ADMIN.1));
}

#[test]
fn upload_part_copy_names_the_source_version() {
    let c = setup();
    c.bucket("data", "data", false)
        .set_versioning(true)
        .unwrap();
    let rt = runtime();
    let s3 = serve(&rt, gateway(&c), true, &Captured::default());
    rt.block_on(async {
        let v1 = s3
            .put("/data/src", &[], "one")
            .await
            .ok()
            .header("x-amz-version-id");
        let v2 = s3
            .put("/data/src", &[], "two")
            .await
            .ok()
            .header("x-amz-version-id");
        let created = s3.send("POST", "/data/dst", "uploads=", &[], "").await.ok();
        let id = tags(&created.text(), "UploadId").remove(0);
        for (source, want) in [
            ("/data/src".to_string(), &v2),
            (format!("/data/src?versionId={v1}"), &v1),
        ] {
            let r = s3
                .send(
                    "PUT",
                    "/data/dst",
                    &format!("partNumber=1&uploadId={id}"),
                    &header("x-amz-copy-source", &source),
                    "",
                )
                .await
                .ok();
            assert_eq!(&r.header("x-amz-copy-source-version-id"), want, "{source}");
        }
    });
}

#[test]
fn versioned_deletes_under_a_policy_are_recorded_and_notified() {
    let c = setup();
    let b = c.bucket("data", "data", false);
    b.set_versioning(true).unwrap();
    let rt = runtime();
    let (url, got) = webhook();
    let policy = json!({ "keys": { "admin": { "Statement": [
        { "Effect": "Allow", "Action": ["s3:PutObject", "s3:GetObject", "s3:DeleteObject"],
          "Resource": "arn:aws:s3:::data/*" },
        { "Effect": "Deny", "Action": "s3:DeleteObject", "Resource": "arn:aws:s3:::data/keep/*" },
    ] } } });
    let iam = Iam::parse(
        policy.to_string().as_bytes(),
        std::path::Path::new("."),
        &BTreeSet::from(["admin"]),
        &BTreeSet::from(["data"]),
        None,
    )
    .unwrap();
    let log = Captured::default();
    let notify = {
        let _in = rt.enter();
        notifier(&url)
    };
    let gateway = gateway(&c).with_iam(iam).with_notifications(notify.clone());
    let s3 = serve(&rt, gateway, false, &log);
    let version = rt.block_on(async {
        let version = s3
            .put("/data/a", &[], "a")
            .await
            .ok()
            .header("x-amz-version-id");
        s3.put("/data/keep/b", &[], "b").await.ok();
        // Removing a version is not something a policy can allow: refused key by key.
        let r = s3
            .delete_objects(
                "data",
                &[("a", None), ("keep/b", None), ("a", Some(&version))],
            )
            .await
            .ok();
        assert_eq!(tags(&r.text(), "Deleted").len(), 1, "{}", r.text());
        assert_eq!(tags(&r.text(), "Code"), ["AccessDenied", "AccessDenied"]);
        s3.send(
            "DELETE",
            "/data/a",
            &format!("versionId={version}"),
            &[],
            "",
        )
        .await
        .expect(403);
        version
    });
    assert_eq!(b.head("keep/b").unwrap().size, 1);
    assert!(b.version("a", &version).is_ok(), "the version survives");
    assert_eq!(b.versions("a").unwrap().len(), 2);
    assert_eq!(b.versions("keep/b").unwrap().len(), 1);
    let marker = b.delete_marker("a").unwrap().unwrap();

    let record = log
        .records()
        .into_iter()
        .find(|r| r["operation"] == "DeleteObjects")
        .unwrap();
    assert_eq!(
        record["objects"],
        json!([
            { "key": "a", "result": "deleted", "delete_marker": true, "version_id": marker },
            { "key": "keep/b", "result": "AccessDenied" },
            { "key": "a", "result": "AccessDenied", "version_id": version },
        ])
    );
    let got = events(&rt, &notify, &got);
    assert_eq!(
        got,
        [
            ("ObjectCreated:Put".into(), "a".into()),
            ("ObjectCreated:Put".into(), "keep/b".into()),
            ("ObjectRemoved:Delete".into(), "a".into()),
        ]
    );
}

/// `docs/NATIVE_S3.md`: deleting what does not exist sends nothing.
#[test]
fn removing_a_version_that_does_not_exist_sends_nothing() {
    let c = setup();
    let b = c.bucket("data", "data", false);
    let rt = runtime();
    let (url, got) = webhook();
    let notify = {
        let _in = rt.enter();
        notifier(&url)
    };
    let gateway = gateway(&c).with_notifications(notify.clone());
    let s3 = serve(&rt, gateway, false, &Captured::default());
    let ghost = "0".repeat(32);
    let ghost_query = format!("versionId={ghost}");
    rt.block_on(async {
        // Never versioned: the only version there can be is `null`.
        s3.send("DELETE", "/data/never", "versionId=null", &[], "")
            .await
            .expect(204);
        s3.delete_objects("data", &[("never", Some("null"))])
            .await
            .ok();
    });
    b.set_versioning(true).unwrap();
    let version = rt.block_on(async {
        let version = s3
            .put("/data/real", &[], "x")
            .await
            .ok()
            .header("x-amz-version-id");
        for key in ["never", "real"] {
            s3.send("DELETE", &format!("/data/{key}"), &ghost_query, &[], "")
                .await
                .expect(204);
            s3.delete_objects("data", &[(key, Some(&ghost))]).await.ok();
        }
        // One that does exist is reported.
        s3.send(
            "DELETE",
            "/data/real",
            &format!("versionId={version}"),
            &[],
            "",
        )
        .await
        .expect(204);
        version
    });
    assert!(b.version("real", &version).is_err());
    assert_eq!(
        events(&rt, &notify, &got),
        [
            ("ObjectCreated:Put".into(), "real".into()),
            ("ObjectRemoved:Delete".into(), "real".into()),
        ]
    );
}

/// S3 answers a completion in a versioned bucket with `x-amz-version-id`, a header, so the
/// gateway answers only once the object is assembled. An unversioned bucket is answered at once,
/// and the connection kept alive.
#[test]
fn a_multipart_completion_names_its_version() {
    let c = setup();
    let b = c.bucket("data", "data", false);
    let rt = runtime();
    let log = Captured::default();
    let s3 = serve(&rt, gateway(&c), false, &log);
    let part = [b"part".to_vec()];
    rt.block_on(async {
        let done = s3.multipart("/data/plain", &[], &[], &part).await;
        assert_eq!(done.header("x-amz-version-id"), "");
        assert_eq!(done.header("transfer-encoding"), "chunked");
    });
    b.set_versioning(true).unwrap();
    let version = rt.block_on(async {
        let done = s3.multipart("/data/k", &[], &[], &part).await;
        let version = done.header("x-amz-version-id");
        assert_eq!(version, latest(&s3, "k").await);
        version
    });
    assert!(records(&log)
        .iter()
        .any(|r| r["operation"] == "CompleteMultipartUpload" && r["version_id"] == *version));
    b.set_versioning(false).unwrap();
    rt.block_on(async {
        let done = s3.multipart("/data/k", &[], &[], &part).await;
        // As on a write: a suspended bucket names no version.
        assert_eq!(done.header("x-amz-version-id"), "");
        assert_eq!(done.header("transfer-encoding"), "");
    });
}

fn records(log: &Captured) -> Vec<Value> {
    let text = log.text();
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[test]
fn audit_records_say_which_version_was_removed() {
    let c = setup();
    c.bucket("data", "data", false)
        .set_versioning(true)
        .unwrap();
    let rt = runtime();
    let log = Captured::default();
    let s3 = serve(&rt, gateway(&c), false, &log);
    let (v1, v2) = rt.block_on(async {
        let put = |data: &'static str| s3.put("/data/k", &[], data);
        let v1 = put("1").await.ok().header("x-amz-version-id");
        let v2 = put("2").await.ok().header("x-amz-version-id");
        s3.send("DELETE", "/data/k", &format!("versionId={v1}"), &[], "")
            .await
            .expect(204);
        s3.delete_objects("data", &[("k", Some(&v2))]).await.ok();
        (v1, v2)
    });
    let (marker, listed) = rt.block_on(async {
        s3.put("/data/k", &[], "3").await.ok();
        let marker = s3
            .send("DELETE", "/data/k", "", &[], "")
            .await
            .expect(204)
            .header("x-amz-version-id");
        let listed = s3.delete_objects("data", &[("k", None)]).await.ok();
        // Removing a marker is a removal, not a new marker.
        s3.send("DELETE", "/data/k", &format!("versionId={marker}"), &[], "")
            .await
            .expect(204);
        (
            marker,
            tags(&listed.text(), "DeleteMarkerVersionId").remove(0),
        )
    });
    let records = records(&log);
    let deletes: Vec<&Value> = records.iter().filter(|r| r["method"] == "DELETE").collect();
    let said = |r: &Value| (r["version_id"].clone(), r["delete_marker"].clone());
    assert_eq!(
        deletes.iter().map(|r| said(r)).collect::<Vec<_>>(),
        [
            (json!(v1), Value::Null),
            (json!(marker), json!(true)),
            (json!(marker), Value::Null),
        ]
    );
    let many: Vec<_> = records
        .iter()
        .filter(|r| r["operation"] == "DeleteObjects")
        .map(|r| said(&r["objects"][0]))
        .collect();
    assert_eq!(
        many,
        [(json!(v2), Value::Null), (json!(listed), json!(true))]
    );
}

#[test]
fn audit_records_hold_no_keys_tokens_or_signatures() {
    let c = setup();
    let rt = runtime();
    let (tls_log, plain_log) = (Captured::default(), Captured::default());
    let tls = serve(&rt, gateway(&c), true, &tls_log);
    let plain = serve(&rt, gateway(&c), false, &plain_log);
    let token = "mr:7f3a00001000:400000:audit-secret-rkey";
    let rdma = header("x-amz-rdma-token", token);
    rt.block_on(async {
        // Accepted over TLS, refused without it, and refused wrong or incomplete.
        tls.put("/data/k", &customer("", 0x61), "secret content")
            .await
            .ok();
        tls.get("/data/k", "", &customer("", 0x62))
            .await
            .expect(403);
        tls.put("/data/bad", &customer("", 0x63)[..2], "x")
            .await
            .expect(400);
        plain
            .put("/data/plain", &customer("", 0x64), "x")
            .await
            .expect(400);
        plain
            .get("/data/k", "", &customer("", 0x61))
            .await
            .expect(400);
        plain.put("/data/r", &rdma, "").await.expect(501);
        let declined = tls
            .get("/data/k", "", &[customer("", 0x61), rdma.clone()].concat())
            .await
            .ok();
        assert_eq!(declined.header("x-amz-rdma-reply"), "501");
        assert_eq!(declined.body, b"secret content");
    });
    let b = c.bucket("data", "data", false);
    for absent in ["bad", "plain", "r"] {
        assert!(b.head(absent).is_err(), "{absent} was stored");
    }
    for log in [tls_log.text(), plain_log.text()] {
        assert!(log.lines().count() >= 3, "{log}");
        for byte in 0x61..=0x64 {
            assert!(!log.contains(&customer_key(byte)), "a key was logged");
        }
        for (i, secret) in [
            token,
            "audit-secret-rkey",
            ADMIN.1,
            "Signature",
            "secret content",
        ]
        .into_iter()
        .enumerate()
        {
            assert!(!log.contains(secret), "secret #{i} was logged");
        }
    }
}

#[test]
fn lifecycle_leaves_locked_versions_and_still_aborts_uploads() {
    let c = setup();
    let b = c.bucket("data", "data", false);
    b.set_versioning(true).unwrap();
    b.set_object_lock(&LockConfig::default()).unwrap();
    let rt = runtime();
    let s3 = serve(&rt, gateway(&c), true, &Captured::default());
    let day = 86_400;
    let now = time::OffsetDateTime::now_utc().unix_timestamp();
    let until = time::OffsetDateTime::from_unix_timestamp(now + 30 * day)
        .unwrap()
        .format(&time::format_description::well_known::Rfc3339)
        .unwrap();
    let mut retained = header("x-amz-object-lock-mode", "COMPLIANCE");
    retained.extend(header("x-amz-object-lock-retain-until-date", &until));
    let held = header("x-amz-object-lock-legal-hold", "ON");
    let versions = rt.block_on(async {
        let mut versions = Vec::new();
        for (key, lock) in [("retained", &retained), ("held", &held)] {
            let mut create = customer("", 0x71);
            create.extend(lock.clone());
            let parts = [pattern(1000, 5)];
            s3.multipart(
                &format!("/data/{key}"),
                &create,
                &customer("", 0x71),
                &parts,
            )
            .await;
            let locked = latest(&s3, key).await;
            // Hidden behind a newer version.
            s3.put(&format!("/data/{key}"), &[], "newer").await.ok();
            versions.push((key, locked));
        }
        s3.send(
            "POST",
            "/data/unfinished",
            "uploads=",
            &customer("", 0x71),
            "",
        )
        .await
        .ok();
        versions
    });
    b.set_lifecycle(&Lifecycle {
        rules: vec![Rule {
            id: "all".into(),
            enabled: true,
            prefix: Some(String::new()),
            expire_days: Some(1),
            abort_upload_days: Some(1),
            ..Rule::default()
        }],
    })
    .unwrap();
    let report = b
        .apply_lifecycle(Some(now + 400 * day), false, &AtomicBool::new(false))
        .unwrap();
    // Current objects expire behind a delete marker; no version is destroyed.
    assert_eq!(
        (report.expired, report.delete_markers),
        (0, 2),
        "{report:?}"
    );
    assert_eq!(report.aborted_uploads, 1, "{report:?}");
    for (key, locked) in &versions {
        assert!(
            b.head(key).is_err(),
            "{key}: the current object did not expire"
        );
        assert!(
            b.version(key, locked).is_ok(),
            "{key}: a locked version is gone"
        );
        rt.block_on(async {
            s3.send(
                "DELETE",
                &format!("/data/{key}"),
                &format!("versionId={locked}"),
                &[],
                "",
            )
            .await
            .expect(403);
            let r = s3.delete_objects("data", &[(key, Some(locked))]).await.ok();
            assert_eq!(tags(&r.text(), "Code"), ["AccessDenied"]);
            reads(&s3, key, locked, &customer("", 0x71), &pattern(1000, 5)).await;
        });
    }
}
