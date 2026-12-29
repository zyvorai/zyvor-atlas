// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Default bucket encryption against an in-process cluster: every way of writing, what is on the
//! filesystem afterwards, refusals, and the policy actions. A connection marked as TLS stands in
//! for TLS.

#[allow(dead_code)]
mod harness;

use std::{
    collections::{BTreeSet, HashMap},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

use atlas_native::ROOT_INO;
use atlas_native_s3::{
    audit::{ConnInfo, Front},
    iam::{self, Iam},
    rdma::{ClientMemory, ObjectTransfer, RdmaToken, TransferError},
    service::{Gateway, Grant},
    sse::{LocalKeys, Sse},
    store::{Bucket, ObjectSpec, StoreError},
};
use harness::*;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as ConnBuilder,
};
use s3s::auth::SimpleAuth;

const XATTR: &str = "user.atlas.s3.encryption";
const SECRET: &str = "plaintext-that-must-not-reach-the-filesystem ";
const SSE_HEADER: &str = "x-amz-server-side-encryption";

fn sse() -> Sse {
    let file = format!(r#"{{"active":"k1","keys":{{"k1":"{}"}}}}"#, "5a".repeat(32));
    Sse::new(
        Some(Arc::new(LocalKeys::parse(file.as_bytes()).unwrap())),
        true,
    )
}

fn gateway(c: &Cluster, sse: Sse) -> Gateway {
    let grants = HashMap::from([(ADMIN.0.to_string(), Grant::default())]);
    Gateway::new(vec![c.bucket("data", "data", false)], Some(grants)).with_sse(sse)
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
            let (socket, peer) = listener.accept().await.unwrap();
            let conn = ConnInfo {
                peer: Some(peer.ip()),
                tls: true,
            };
            let front = Front::new(service.clone(), conn, None);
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

fn setup() -> (Cluster, tokio::runtime::Runtime, Bucket) {
    let c = Cluster::start();
    c.create_fs("data");
    let fs = c.bucket("data", "data", false);
    (c, runtime(), fs)
}

fn config(algorithm: &str, extra: &str) -> String {
    format!(
        "<ServerSideEncryptionConfiguration><Rule><ApplyServerSideEncryptionByDefault>\
         <SSEAlgorithm>{algorithm}</SSEAlgorithm>{extra}</ApplyServerSideEncryptionByDefault>\
         </Rule></ServerSideEncryptionConfiguration>"
    )
}

async fn set_default(s3: &S3) {
    s3.send("PUT", "/data", "encryption=", &[], config("AES256", ""))
        .await
        .ok();
}

fn content() -> Vec<u8> {
    SECRET.repeat(100).into_bytes()
}

/// Asserts the object at `key` is an SSE-S3 one and its file does not hold the content.
#[track_caller]
fn assert_sealed(fs: &Bucket, key: &str) {
    let o = fs.head(key).unwrap();
    assert!(o.sse.is_some(), "{key} is recorded as plaintext");
    let file = fs.read(o.ino, 0, o.size as usize).unwrap();
    assert!(file.starts_with(b"\x89ATLAS-SSE"), "{key}");
    let needle = &SECRET.as_bytes()[..20];
    assert!(!file.windows(needle.len()).any(|w| w == needle), "{key}");
}

fn source(path: &str) -> Vec<(String, String)> {
    header("x-amz-copy-source", path)
}

#[test]
fn a_default_is_set_reported_and_removed() {
    let (c, rt, fs) = setup();
    let s3 = serve(&rt, gateway(&c, sse()));
    rt.block_on(async {
        let none = s3.get("/data", "encryption=", &[]).await.expect(404);
        assert!(
            none.text()
                .contains("ServerSideEncryptionConfigurationNotFoundError"),
            "{}",
            none.text()
        );

        for (body, status) in [
            (config("aws:kms", ""), 501),
            (config("aws:kms:dsse", ""), 501),
            (config("DES", ""), 400),
            (config("AES256", "<KMSMasterKeyID>k</KMSMasterKeyID>"), 400),
            (
                "<ServerSideEncryptionConfiguration><Rule></Rule></ServerSideEncryptionConfiguration>"
                    .to_string(),
                400,
            ),
        ] {
            s3.send("PUT", "/data", "encryption=", &[], body)
                .await
                .expect(status);
        }
        s3.get("/data", "encryption=", &[]).await.expect(404);

        set_default(&s3).await;
        let got = s3.get("/data", "encryption=", &[]).await.ok();
        assert_eq!(tags(&got.text(), "SSEAlgorithm"), ["AES256"]);

        for _ in 0..2 {
            s3.send("DELETE", "/data", "encryption=", &[], "")
                .await
                .expect(204);
        }
        s3.get("/data", "encryption=", &[]).await.expect(404);
        let r = s3.put("/data/after", &[], content()).await.ok();
        assert_eq!(r.header(SSE_HEADER), "");
    });
    assert!(fs.head("after").unwrap().sse.is_none());
}

#[test]
fn every_write_is_encrypted() {
    let (c, rt, fs) = setup();
    let s3 = serve(&rt, gateway(&c, sse()));
    rt.block_on(async {
        // Written before the default: plaintext, with a noncurrent version in the clear.
        s3.put("/data/old", &[], content()).await.ok();
        let versioning = "<VersioningConfiguration><Status>Enabled</Status>\
                          </VersioningConfiguration>";
        s3.put("/data/unversioned", &[], content()).await.ok();
        set_default(&s3).await;

        // Onto itself in an unversioned bucket: written again, encrypted.
        let onto = |key: &str| {
            let mut h = source(&format!("/data/{key}"));
            h.extend(header("x-amz-metadata-directive", "REPLACE"));
            h
        };
        let mut h = onto("unversioned");
        h.extend(header("x-amz-meta-color", "red"));
        let r = s3.put("/data/unversioned", &h, "").await.ok();
        assert_eq!(r.header(SSE_HEADER), "AES256");
        // And once encrypted, only its metadata changes.
        let r = s3
            .put("/data/unversioned", &onto("unversioned"), "")
            .await
            .ok();
        assert_eq!(r.header(SSE_HEADER), "AES256");
        let r = s3.get("/data/unversioned", "", &[]).await.ok();
        assert_eq!(r.body, content());

        s3.send("PUT", "/data", "versioning=", &[], versioning)
            .await
            .ok();
        let r = s3.put("/data/put", &[], content()).await.ok();
        assert_eq!(r.header(SSE_HEADER), "AES256");
        let r = s3.get("/data/put", "", &[]).await.ok();
        assert_eq!(
            (r.header(SSE_HEADER).as_str(), r.body),
            ("AES256", content())
        );

        // Explicit headers still decide the mode.
        let r = s3
            .put("/data/own-key", &customer("", 7), content())
            .await
            .ok();
        assert_eq!(r.header(SSE_HEADER), "");
        assert_eq!(
            r.header("x-amz-server-side-encryption-customer-algorithm"),
            "AES256"
        );
        s3.put("/data/kms", &header(SSE_HEADER, "aws:kms"), content())
            .await
            .expect(501);

        // A directory marker holds nothing and is still accepted.
        s3.put("/data/dir/", &[], "").await.ok();

        let r = s3.put("/data/copy", &source("/data/old"), "").await.ok();
        assert_eq!(r.header(SSE_HEADER), "AES256");

        // The plaintext version that predates the default, copied back and elsewhere.
        let listed = s3.get("/data", "prefix=old&versions=", &[]).await.ok();
        let version = tags(&listed.text(), "VersionId").remove(0);
        s3.put("/data/old", &[], "newer").await.ok();
        for to in ["restored", "old"] {
            let from = source(&format!("/data/old?versionId={version}"));
            let r = s3.put(&format!("/data/{to}"), &from, "").await.ok();
            assert_eq!(r.header(SSE_HEADER), "AES256", "{to}");
        }
        // A versioned copy of the current object onto itself.
        s3.put("/data/old", &onto("old"), "").await.ok();

        let part = content();
        let done = s3
            .multipart("/data/parts", &[], &[], std::slice::from_ref(&part))
            .await;
        assert_eq!(done.header(SSE_HEADER), "AES256");
        assert_eq!(s3.get("/data/parts", "", &[]).await.ok().body, part);

        // A part copied from a plaintext object lands encrypted.
        let created = s3
            .send("POST", "/data/part-copy", "uploads=", &[], "")
            .await
            .ok();
        assert_eq!(created.header(SSE_HEADER), "AES256");
        let id = tags(&created.text(), "UploadId").remove(0);
        let copied = s3
            .send(
                "PUT",
                "/data/part-copy",
                &format!("partNumber=1&uploadId={id}"),
                &source(&format!("/data/old?versionId={version}")),
                "",
            )
            .await;
        let tag = tags(&copied.text(), "ETag").remove(0);
        let list = format!(
            "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{tag}</ETag>\
             </Part></CompleteMultipartUpload>"
        );
        let done = s3
            .send(
                "POST",
                "/data/part-copy",
                &format!("uploadId={id}"),
                &[],
                list,
            )
            .await
            .ok();
        assert!(!done.text().contains("<Error>"), "{}", done.text());
    });
    for key in [
        "unversioned",
        "put",
        "copy",
        "restored",
        "old",
        "parts",
        "part-copy",
    ] {
        assert_sealed(&fs, key);
    }
    assert!(fs.head("own-key").unwrap().sse.is_some());
}

/// Counts how often the gateway reaches for a client's memory.
#[derive(Debug, Default)]
struct Opens(AtomicUsize);

impl ObjectTransfer for Opens {
    fn open(&self, _: &RdmaToken) -> Result<Box<dyn ClientMemory>, TransferError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Err(TransferError::Declined)
    }
}

#[test]
fn what_cannot_be_encrypted_is_refused() {
    let (c, rt, fs) = setup();
    let opens = Arc::new(Opens::default());
    let s3 = serve(&rt, gateway(&c, sse()).with_object_transfer(opens.clone()));
    let keyless = serve(&rt, gateway(&c, Sse::default()));
    rt.block_on(async {
        keyless
            .send("PUT", "/data", "encryption=", &[], config("AES256", ""))
            .await
            .expect(501);
        s3.put("/data/old", &[], content()).await.ok();
        // Uploads that began in the clear, before the default.
        let created = s3
            .send("POST", "/data/early", "uploads=", &[], "")
            .await
            .ok();
        let id = tags(&created.text(), "UploadId").remove(0);
        let part = s3
            .send(
                "PUT",
                "/data/early",
                &format!("partNumber=1&uploadId={id}"),
                &source("/data/old"),
                "",
            )
            .await;
        let tag = tags(&part.text(), "ETag").remove(0);
        set_default(&s3).await;

        let number = format!("partNumber=2&uploadId={id}");
        let r = s3
            .send("PUT", "/data/early", &number, &[], content())
            .await
            .expect(400);
        assert!(r.text().contains("abort it"), "{}", r.text());
        s3.send("PUT", "/data/early", &number, &source("/data/old"), "")
            .await
            .expect(400);
        let list = format!(
            "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{tag}</ETag>\
             </Part></CompleteMultipartUpload>"
        );
        let done = s3
            .send("POST", "/data/early", &format!("uploadId={id}"), &[], list)
            .await;
        assert!(done.text().contains("abort it"), "{}", done.text());

        let mut rdma = header("x-amz-rdma-token", "client");
        rdma.extend(header("x-amz-checksum-crc32", "AAAAAA=="));
        let r = s3.put("/data/rdma", &rdma, "").await.expect(501);
        assert_eq!(r.header("x-amz-rdma-reply"), "501");
        assert_eq!(opens.0.load(Ordering::SeqCst), 0);

        // A gateway without the keys stores nothing.
        keyless
            .put("/data/keyless", &[], content())
            .await
            .expect(501);
        keyless
            .put("/data/keyless", &source("/data/old"), "")
            .await
            .expect(501);
        let mut onto = source("/data/old");
        onto.extend(header("x-amz-metadata-directive", "REPLACE"));
        keyless.put("/data/old", &onto, "").await.expect(501);
        keyless
            .send("POST", "/data/keyless", "uploads=", &[], "")
            .await
            .expect(501);
        // It can still report the setting.
        keyless.get("/data", "encryption=", &[]).await.ok();
    });
    for key in ["early", "rdma", "keyless"] {
        assert!(matches!(fs.head(key), Err(StoreError::NoSuchKey)), "{key}");
    }
    assert!(fs.head("old").unwrap().sse.is_none());

    // The last check, at publish: a plaintext write that raced the setting.
    let spec = ObjectSpec {
        headers: Default::default(),
        tags: Default::default(),
        condition: atlas_native_s3::store::Condition::Always,
        lock: Default::default(),
        sse: None,
    };
    let (parent, name) = fs.prepare_put("raced", &spec).unwrap().unwrap();
    let mut w = fs.writer(parent).unwrap();
    fs.write(&mut w, &content()).unwrap();
    let r = fs.commit(w, "raced", &name, None, None, spec);
    assert!(matches!(r, Err(StoreError::InvalidRequest(_))));
    assert!(matches!(fs.head("raced"), Err(StoreError::NoSuchKey)));

    // A setting that cannot be read is not the same as none.
    fs.ops
        .setxattr(ROOT_INO, XATTR, b"aws:kms", false, false)
        .unwrap();
    rt.block_on(async {
        s3.put("/data/unread", &[], content()).await.expect(500);
        s3.put("/data/unread", &source("/data/old"), "")
            .await
            .expect(500);
        s3.send("POST", "/data/unread", "uploads=", &[], "")
            .await
            .expect(500);
        s3.put("/data/unread", &rdma_headers(), "")
            .await
            .expect(500);
        s3.get("/data", "encryption=", &[]).await.expect(500);
    });
    assert!(matches!(fs.head("unread"), Err(StoreError::NoSuchKey)));
}

fn rdma_headers() -> Vec<(String, String)> {
    header("x-amz-rdma-token", "client")
}

#[test]
fn policies_guard_the_setting() {
    let (c, rt, fs) = setup();
    let policed = |statements: &str| {
        let json = format!(
            r#"{{"keys":{{"{}":{{"Statement":[{statements}]}}}}}}"#,
            ADMIN.0
        );
        let iam = Iam::parse(
            json.as_bytes(),
            std::path::Path::new("."),
            &BTreeSet::from([ADMIN.0]),
            &BTreeSet::from(["data"]),
            None,
        )
        .unwrap();
        serve(&rt, gateway(&c, sse()).with_iam(iam))
    };
    let allow = |action: &str| {
        format!(r#"{{"Effect":"Allow","Action":"{action}","Resource":"arn:aws:s3:::*"}}"#)
    };
    let objects_only = policed(&allow("s3:PutObject"));
    let denied = policed(&format!(
        r#"{},{{"Effect":"Deny","Action":"s3:PutEncryptionConfiguration","Resource":"arn:aws:s3:::data"}}"#,
        allow("s3:*")
    ));
    let reader = policed(&allow("s3:GetEncryptionConfiguration"));
    let writer = policed(&allow("s3:PutEncryptionConfiguration"));
    rt.block_on(async {
        set_default(&writer).await;
        for s3 in [&objects_only, &denied, &reader] {
            s3.send("PUT", "/data", "encryption=", &[], config("AES256", ""))
                .await
                .expect(403);
            s3.send("DELETE", "/data", "encryption=", &[], "")
                .await
                .expect(403);
        }
        objects_only
            .get("/data", "encryption=", &[])
            .await
            .expect(403);
        writer.get("/data", "encryption=", &[]).await.expect(403);
        reader.get("/data", "encryption=", &[]).await.ok();
        denied.get("/data", "encryption=", &[]).await.ok();
        assert!(fs.default_encryption().unwrap());
        writer
            .send("DELETE", "/data", "encryption=", &[], "")
            .await
            .expect(204);
    });
    assert!(!fs.default_encryption().unwrap());
}
