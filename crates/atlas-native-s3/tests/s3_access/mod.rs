// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Policies, temporary credentials and the audit log over HTTP, served the way the binary serves
//! them.

use std::{
    collections::{BTreeSet, HashMap},
    io::Write,
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use atlas_native_s3::{
    audit::{AuditLog, ConnInfo, Front},
    iam::{self, Iam},
    service::{Gateway, Grant},
};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as ConnBuilder,
};
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use reqwest::Method;
use ring::{
    digest, hmac,
    rand::SystemRandom,
    signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING},
};
use s3s::auth::SimpleAuth;
use serde_json::{json, Value};

use super::{bind, runtime, tags, Cluster, ADMIN, READER};

const STS_KEY: &[u8] = b"test-sts-signing-key-0123456789abcdef";
const ISSUER: &str = "https://idp.test.example";

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);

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
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
    fn records(&self) -> Vec<Value> {
        self.text()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
}

fn serve(rt: &tokio::runtime::Runtime, gateway: Gateway, log: &Captured) -> SocketAddr {
    let mut keys = SimpleAuth::new();
    keys.register(ADMIN.0.into(), ADMIN.1.into());
    keys.register(READER.0.into(), READER.1.into());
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
                tls: false,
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
    addr
}

#[derive(Clone)]
struct Who {
    access_key: String,
    secret_key: String,
    token: Option<String>,
}

fn who((ak, sk): (&str, &str)) -> Who {
    Who {
        access_key: ak.into(),
        secret_key: sk.into(),
        token: None,
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn mac(key: &[u8], data: &str) -> Vec<u8> {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), data.as_bytes())
        .as_ref()
        .to_vec()
}

/// Sends a SigV4-signed request and returns its status and body. `query` is already canonical:
/// sorted, percent-encoded, every name followed by `=`. The path needs no encoding.
async fn call(
    addr: SocketAddr,
    who: &Who,
    method: &str,
    path: &str,
    query: &str,
    extra: &[(&str, &str)],
    body: &str,
) -> (u16, String) {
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
    let payload = hex(digest::digest(&digest::SHA256, body.as_bytes()).as_ref());
    let mut headers: Vec<(String, String)> = vec![
        ("host".into(), addr.to_string()),
        ("x-amz-content-sha256".into(), payload.clone()),
        ("x-amz-date".into(), stamp.clone()),
    ];
    if let Some(t) = &who.token {
        headers.push(("x-amz-security-token".into(), t.clone()));
    }
    headers.extend(extra.iter().map(|(k, v)| (k.to_string(), v.to_string())));
    headers.sort();
    let signed = headers
        .iter()
        .map(|h| h.0.as_str())
        .collect::<Vec<_>>()
        .join(";");
    let canonical_headers: String = headers.iter().map(|(k, v)| format!("{k}:{v}\n")).collect();
    let canonical = format!("{method}\n{path}\n{query}\n{canonical_headers}\n{signed}\n{payload}");
    let scope = format!("{day}/us-east-1/s3/aws4_request");
    let to_sign = format!(
        "AWS4-HMAC-SHA256\n{stamp}\n{scope}\n{}",
        hex(digest::digest(&digest::SHA256, canonical.as_bytes()).as_ref())
    );
    let mut key = mac(format!("AWS4{}", who.secret_key).as_bytes(), &day);
    for part in ["us-east-1", "s3", "aws4_request"] {
        key = mac(&key, part);
    }
    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={}",
        who.access_key,
        hex(&mac(&key, &to_sign))
    );
    let url = if query.is_empty() {
        format!("http://{addr}{path}")
    } else {
        format!("http://{addr}{path}?{query}")
    };
    let mut req = reqwest::Client::new()
        .request(Method::from_bytes(method.as_bytes()).unwrap(), url)
        .header("authorization", authorization)
        .body(body.to_string());
    for (k, v) in headers.iter().filter(|h| h.0 != "host") {
        req = req.header(k, v);
    }
    let r = req.send().await.unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

/// A browser form upload to `data`, signed through its POST policy.
async fn post_form(addr: SocketAddr, (ak, sk): (&str, &str), key: &str) -> u16 {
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
    let credential = format!("{ak}/{day}/us-east-1/s3/aws4_request");
    let policy = STANDARD.encode(
        json!({
            "expiration": "2099-01-01T00:00:00Z",
            "conditions": [
                { "bucket": "data" }, { "key": key },
                { "x-amz-algorithm": "AWS4-HMAC-SHA256" },
                { "x-amz-credential": credential }, { "x-amz-date": stamp },
            ]
        })
        .to_string(),
    );
    let mut signing = mac(format!("AWS4{sk}").as_bytes(), &day);
    for part in ["us-east-1", "s3", "aws4_request"] {
        signing = mac(&signing, part);
    }
    let form = reqwest::multipart::Form::new()
        .text("key", key.to_string())
        .text("x-amz-algorithm", "AWS4-HMAC-SHA256")
        .text("x-amz-credential", credential)
        .text("x-amz-date", stamp)
        .text("x-amz-signature", hex(&mac(&signing, &policy)))
        .text("policy", policy)
        .part("file", reqwest::multipart::Part::text("x"));
    reqwest::Client::new()
        .post(format!("http://{addr}/data"))
        .multipart(form)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

async fn get(addr: SocketAddr, who: &Who, path: &str) -> u16 {
    call(addr, who, "GET", path, "", &[], "").await.0
}

async fn put(addr: SocketAddr, who: &Who, path: &str) -> u16 {
    call(addr, who, "PUT", path, "", &[], "data").await.0
}

fn admin_reader_grants() -> HashMap<String, Grant> {
    HashMap::from([
        (ADMIN.0.to_string(), Grant::default()),
        (
            READER.0.to_string(),
            Grant {
                buckets: Some(["data".to_string()].into()),
                read_only: true,
            },
        ),
    ])
}

fn iam(file: &Value, sts: bool, base: &std::path::Path) -> Iam {
    Iam::parse(
        file.to_string().as_bytes(),
        base,
        &BTreeSet::from([ADMIN.0, READER.0]),
        &BTreeSet::from(["data", "locked"]),
        sts.then_some(STS_KEY),
    )
    .unwrap()
}

fn cluster() -> Cluster {
    let c = Cluster::start();
    c.create_fs("data");
    c.create_fs("locked");
    c
}

fn gateway(c: &Cluster) -> Gateway {
    Gateway::new(
        vec![
            c.bucket("data", "data", false),
            c.bucket("locked", "locked", false),
        ],
        Some(admin_reader_grants()),
    )
}

#[test]
fn without_a_policy_the_grants_alone_decide() {
    let c = cluster();
    let log = Captured::default();
    let with_empty_file = gateway(&c).with_iam(iam(&json!({}), false, ".".as_ref()));
    let rt = runtime();
    for g in [gateway(&c), with_empty_file] {
        let _keep = g.clone();
        let addr = serve(&rt, g, &log);
        rt.block_on(async {
            let (admin, reader) = (who(ADMIN), who(READER));
            assert_eq!(put(addr, &admin, "/data/k").await, 200);
            assert_eq!(put(addr, &admin, "/locked/k").await, 200);
            assert_eq!(get(addr, &reader, "/data/k").await, 200);
            assert_eq!(put(addr, &reader, "/data/x").await, 403);
            assert_eq!(get(addr, &reader, "/locked/k").await, 403);
            assert_eq!(get(addr, &admin, "/nothing/k").await, 404);
            let anonymous = reqwest::get(format!("http://{addr}/data/k")).await.unwrap();
            assert_eq!(anonymous.status(), 403);
            assert!(anonymous
                .text()
                .await
                .unwrap()
                .contains("Signature is required"));
            // No STS without `oidc`.
            let sts = reqwest::Client::new()
                .post(format!("http://{addr}/"))
                .header("content-type", "application/x-www-form-urlencoded")
                .body("Action=AssumeRoleWithWebIdentity&Version=2011-06-15")
                .send()
                .await
                .unwrap();
            assert!(!sts.status().is_success());
        });
    }
}

#[test]
fn policies_only_narrow_and_every_route_to_an_object_is_checked() {
    let c = cluster();
    let log = Captured::default();
    let file = json!({
        "keys": {
            "admin": { "Statement": [
                { "Effect": "Allow", "Action": "*", "Resource": "*" },
                { "Effect": "Deny", "Action": "s3:GetObject",
                  "Resource": "arn:aws:s3:::data/secret/*" },
                { "Effect": "Deny", "Action": ["s3:PutObject", "s3:DeleteObject"],
                  "Resource": "arn:aws:s3:::data/keep/*" },
                { "Effect": "Deny", "Action": "s3:PutObjectTagging", "Resource": "*" },
                { "Effect": "Deny", "Action": "s3:ListBucket", "Resource": "arn:aws:s3:::data",
                  "Condition": { "StringLike": { "s3:prefix": "secret*" } } }
            ] },
            // A policy that allows writing does not lift the grant's `read_only`.
            "reader": { "Statement": [
                { "Effect": "Allow", "Action": "*", "Resource": "*" }
            ] }
        },
        "buckets": {
            "locked": { "Statement": [
                { "Effect": "Allow", "Principal": { "AWS": ["admin"] },
                  "Action": ["s3:GetObject", "s3:ListBucket"],
                  "Resource": ["arn:aws:s3:::locked", "arn:aws:s3:::locked/*"] }
            ] }
        }
    });
    let g = gateway(&c).with_iam(iam(&file, false, ".".as_ref()));
    let _keep = g.clone();
    // The objects the denials protect are written through a gateway without policies.
    let open = gateway(&c);
    let _keep_open = open.clone();
    let rt = runtime();
    let open_addr = serve(&rt, open, &Captured::default());
    let addr = serve(&rt, g, &log);
    rt.block_on(async {
        let (admin, reader) = (who(ADMIN), who(READER));
        for path in ["/data/secret/s", "/data/keep/k", "/locked/l"] {
            assert_eq!(put(open_addr, &admin, path).await, 200, "{path}");
        }
        assert_eq!(put(addr, &admin, "/data/ok").await, 200);
        assert_eq!(get(addr, &admin, "/data/ok").await, 200);

        // Explicit deny, on reads by GET, HEAD and both kinds of copy.
        assert_eq!(get(addr, &admin, "/data/secret/s").await, 403);
        assert_eq!(
            call(addr, &admin, "HEAD", "/data/secret/s", "", &[], "")
                .await
                .0,
            403
        );
        let copy = [("x-amz-copy-source", "/data/secret/s")];
        assert_eq!(
            call(addr, &admin, "PUT", "/data/stolen", "", &copy, "")
                .await
                .0,
            403
        );
        let (status, created) = call(addr, &admin, "POST", "/data/mp", "uploads=", &[], "").await;
        assert_eq!(status, 200, "{created}");
        let id = tags(&created, "UploadId").pop().unwrap();
        let part = format!("partNumber=1&uploadId={id}");
        assert_eq!(
            call(addr, &admin, "PUT", "/data/mp", &part, &copy, "")
                .await
                .0,
            403
        );
        assert_eq!(get(addr, &admin, "/data/stolen").await, 404);

        // Writes and deletes, including a multipart start and a multi-object delete.
        assert_eq!(put(addr, &admin, "/data/keep/new").await, 403);
        assert_eq!(
            call(addr, &admin, "DELETE", "/data/keep/k", "", &[], "")
                .await
                .0,
            403
        );
        assert_eq!(
            call(addr, &admin, "POST", "/data/keep/mp", "uploads=", &[], "")
                .await
                .0,
            403
        );
        let body = "<Delete><Object><Key>keep/k</Key></Object>\
                    <Object><Key>ok</Key></Object></Delete>";
        let (status, out) = call(addr, &admin, "POST", "/data", "delete=", &[], body).await;
        assert_eq!(status, 200, "{out}");
        assert_eq!(tags(&out, "Deleted").len(), 1, "{out}");
        let errors = tags(&out, "Error");
        assert_eq!(errors.len(), 1, "{out}");
        assert!(errors[0].contains("keep/k") && errors[0].contains("AccessDenied"));
        assert_eq!(get(addr, &admin, "/data/keep/k").await, 200);
        assert_eq!(get(addr, &admin, "/data/ok").await, 404);

        // Tags, whether by their own call or a header on the upload.
        let tagging = [("x-amz-tagging", "a=1")];
        assert_eq!(
            call(addr, &admin, "PUT", "/data/tagged", "", &tagging, "x")
                .await
                .0,
            403
        );
        assert_eq!(put(addr, &admin, "/data/untagged").await, 200);

        // Listing by prefix.
        let list = |prefix: &str| format!("list-type=2&prefix={prefix}");
        for (query, want) in [
            (list("secret"), 403),
            (list("secret%2F"), 403),
            (list("keep"), 200),
        ] {
            let got = call(addr, &admin, "GET", "/data", &query, &[], "").await.0;
            assert_eq!(got, want, "{query}");
        }

        // A browser form upload names its key in the form, so no policy can allow it.
        assert_eq!(post_form(open_addr, ADMIN, "keep/form").await, 204);
        assert_eq!(post_form(addr, ADMIN, "keep/form2").await, 403);

        // The grant still holds under an allow-everything policy.
        assert_eq!(get(addr, &reader, "/data/untagged").await, 200);
        assert_eq!(put(addr, &reader, "/data/r").await, 403);
        assert_eq!(get(addr, &reader, "/locked/l").await, 403);

        // The bucket policy allows only the admin to read; its grant allows more.
        assert_eq!(get(addr, &admin, "/locked/l").await, 200);
        assert_eq!(put(addr, &admin, "/locked/new").await, 403);
    });

    let records = log.records();
    let find = |op: &str, key: &str| {
        records
            .iter()
            .find(|r| r["operation"] == op && r["key"] == key)
            .unwrap_or_else(|| panic!("no record of {op} {key}: {}", log.text()))
    };
    let denied = find("GetObject", "secret/s");
    assert_eq!(denied["principal"], "admin");
    assert_eq!(denied["bucket"], "data");
    assert_eq!(denied["status"], 403);
    assert_eq!(denied["result"], "denied");
    assert_eq!(denied["reason"], "denied by the caller's policy");
    assert_eq!(denied["source_ip"], "127.0.0.1");
    assert_eq!(find("GetObject", "ok")["result"], "allowed");
    assert_eq!(find("CopyObject", "stolen")["copy_source"], "data/secret/s");
    assert_eq!(
        find("PutObject", "new")["reason"],
        "not allowed by the bucket policy"
    );
    let form = records
        .iter()
        .find(|r| r["operation"] == "PostObject")
        .unwrap();
    assert_eq!(
        form["reason"],
        "the operation is not one a policy can allow"
    );
    let deleted = records
        .iter()
        .find(|r| r["operation"] == "DeleteObjects")
        .unwrap();
    assert_eq!(
        deleted["objects"],
        json!([
            { "key": "ok", "result": "deleted" },
            { "key": "keep/k", "result": "AccessDenied" }
        ])
    );
    assert!(records
        .iter()
        .all(|r| r["time"].is_string() && r["request_id"].is_string()));
    // The failure message names the position, never the value searched for.
    for (i, secret) in [ADMIN.1, READER.1, "Signature=", "AWS4-HMAC"]
        .into_iter()
        .enumerate()
    {
        assert!(
            !log.text().contains(secret),
            "the audit log holds secret {i}"
        );
    }
}

/// An issuer with its own ES256 key, made for the test.
struct Idp {
    key: EncodingKey,
    jwks: Value,
}

impl Idp {
    fn new() -> Self {
        let rng = SystemRandom::new();
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
        let pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
            .unwrap();
        // 0x04, then x and y.
        let point = pair.public_key().as_ref();
        Self {
            key: EncodingKey::from_ec_der(pkcs8.as_ref()),
            jwks: json!({ "keys": [{
                "kty": "EC", "crv": "P-256", "alg": "ES256", "use": "sig", "kid": "k1",
                "x": URL_SAFE_NO_PAD.encode(&point[1..33]),
                "y": URL_SAFE_NO_PAD.encode(&point[33..65]),
            }] }),
        }
    }

    fn token(&self, claims: &Value) -> String {
        let mut header = Header::new(Algorithm::ES256);
        header.kid = Some("k1".into());
        jsonwebtoken::encode(&header, claims, &self.key).unwrap()
    }
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

fn claims() -> Value {
    json!({
        "iss": ISSUER, "aud": "atlas-s3", "sub": "repo:acme/app:main",
        "exp": now() + 600, "nbf": now() - 5,
    })
}

async fn assume(addr: SocketAddr, form: &[(&str, &str)]) -> (u16, String) {
    let body = form
        .iter()
        .map(|(k, v)| format!("{k}={}", v.replace('&', "%26").replace('/', "%2F")))
        .collect::<Vec<_>>()
        .join("&");
    let r = reqwest::Client::new()
        .post(format!("http://{addr}/"))
        .header(
            "content-type",
            "application/x-www-form-urlencoded; charset=utf-8",
        )
        .body(body)
        .send()
        .await
        .unwrap();
    (r.status().as_u16(), r.text().await.unwrap())
}

fn form(token: &str) -> Vec<(&str, &str)> {
    vec![
        ("Action", "AssumeRoleWithWebIdentity"),
        ("Version", "2011-06-15"),
        ("RoleArn", "arn:aws:iam::atlas:role/ci"),
        ("RoleSessionName", "build-1"),
        ("WebIdentityToken", token),
    ]
}

#[test]
fn a_web_identity_gets_narrow_temporary_credentials_or_nothing() {
    let c = cluster();
    let td = tempfile::tempdir().unwrap();
    let idp = Idp::new();
    std::fs::write(td.path().join("jwks.json"), idp.jwks.to_string()).unwrap();
    let file = json!({ "oidc": {
        "providers": [{
            "issuer": ISSUER, "audiences": ["atlas-s3"],
            "jwks_file": "jwks.json", "algorithms": ["ES256"]
        }],
        "roles": { "ci": {
            "issuer": ISSUER,
            "claims": { "sub": "repo:acme/app:*" },
            "buckets": ["data"],
            "policy": { "Statement": [{
                "Effect": "Allow", "Action": ["s3:GetObject", "s3:PutObject"],
                "Resource": "arn:aws:s3:::data/ci/*"
            }] }
        } }
    } });
    let log = Captured::default();
    let g = gateway(&c).with_iam(iam(&file, true, td.path()));
    // A second replica with the same signing key.
    let replica = gateway(&c).with_iam(iam(&file, true, td.path()));
    let (_keep, _keep_replica) = (g.clone(), replica.clone());
    let rt = runtime();
    let addr = serve(&rt, g, &log);
    let replica = serve(&rt, replica, &Captured::default());
    let mut issued = Vec::new();
    let mut tokens = Vec::new();
    rt.block_on(async {
        let good = idp.token(&claims());
        let (status, xml) = assume(addr, &form(&good)).await;
        assert_eq!(status, 200, "{xml}");
        let one = |tag: &str| tags(&xml, tag).pop().unwrap();
        assert_eq!(one("SubjectFromWebIdentityToken"), "repo:acme/app:main");
        let temp = Who {
            access_key: one("AccessKeyId"),
            secret_key: one("SecretAccessKey"),
            token: Some(one("SessionToken")),
        };
        issued = vec![temp.secret_key.clone(), one("SessionToken")];
        tokens.push(good);

        assert_eq!(put(addr, &temp, "/data/ci/out").await, 200);
        assert_eq!(get(addr, &temp, "/data/ci/out").await, 200);
        assert_eq!(get(replica, &temp, "/data/ci/out").await, 200);
        // Outside the role's policy and buckets.
        assert_eq!(put(addr, &temp, "/data/other").await, 403);
        assert_eq!(put(addr, &temp, "/locked/ci/out").await, 403);
        assert_eq!(
            call(addr, &temp, "DELETE", "/data/ci/out", "", &[], "")
                .await
                .0,
            403
        );
        // Wrong, missing and borrowed session tokens; a key id edited to expire later.
        for token in [None, Some("00".repeat(32)), Some("zz".into())] {
            let bad = Who {
                token,
                ..temp.clone()
            };
            assert_eq!(get(addr, &bad, "/data/ci/out").await, 400);
        }
        let mut parts: Vec<String> = temp.access_key.split('.').map(str::to_owned).collect();
        parts[1] = (now() + 1_000_000).to_string();
        let edited = Who {
            access_key: parts.join("."),
            ..temp.clone()
        };
        assert_eq!(get(addr, &edited, "/data/ci/out").await, 403);
        parts[1] = "1".into();
        let expired = Who {
            access_key: parts.join("."),
            ..temp.clone()
        };
        let (status, body) = call(addr, &expired, "GET", "/data/ci/out", "", &[], "").await;
        assert_eq!(status, 400, "{body}");
        assert!(body.contains("ExpiredToken"), "{body}");

        // Every way a token can be wrong.
        let with = |name: &str, value: Value| {
            let mut c = claims();
            c[name] = value;
            idp.token(&c)
        };
        let without = |name: &str| {
            let mut c = claims();
            c.as_object_mut().unwrap().remove(name);
            idp.token(&c)
        };
        let hs256 = jsonwebtoken::encode(
            &Header::new(Algorithm::HS256),
            &claims(),
            &EncodingKey::from_secret(idp.jwks.to_string().as_bytes()).unwrap(),
        )
        .unwrap();
        let good = idp.token(&claims());
        let unsigned = format!(
            "{}.{}.",
            URL_SAFE_NO_PAD.encode(r#"{"alg":"none"}"#),
            good.split('.').nth(1).unwrap()
        );
        let stripped = good.rsplit_once('.').unwrap().0.to_string() + ".";
        for (why, token, code) in [
            (
                "issuer",
                with("iss", json!("https://evil.example")),
                "InvalidIdentityToken",
            ),
            (
                "audience",
                with("aud", json!("another-app")),
                "InvalidIdentityToken",
            ),
            ("no audience", without("aud"), "InvalidIdentityToken"),
            ("no issuer", without("iss"), "InvalidIdentityToken"),
            ("no expiry", without("exp"), "InvalidIdentityToken"),
            ("no subject", without("sub"), "InvalidIdentityToken"),
            (
                "expired",
                with("exp", json!(now() - 120)),
                "ExpiredTokenException",
            ),
            (
                "not yet valid",
                with("nbf", json!(now() + 600)),
                "InvalidIdentityToken",
            ),
            (
                "claims",
                with("sub", json!("repo:evil/app:main")),
                "AccessDenied",
            ),
            (
                "another key",
                Idp::new().token(&claims()),
                "InvalidIdentityToken",
            ),
            ("HS256", hs256, "InvalidIdentityToken"),
            ("alg none", unsigned, "InvalidIdentityToken"),
            ("no signature", stripped, "InvalidIdentityToken"),
            ("garbage", "not-a-token".into(), "InvalidIdentityToken"),
        ] {
            let (status, xml) = assume(addr, &form(&token)).await;
            assert!(status == 400 || status == 403, "{why}: {status} {xml}");
            assert_eq!(tags(&xml, "Code"), [code], "{why}: {xml}");
            assert!(!xml.contains("AccessKeyId"), "{why}");
            tokens.push(token);
        }

        // Requests that are refused before or besides the token.
        let good = idp.token(&claims());
        for (name, value) in [
            ("Policy", "{}"),
            ("RoleArn", "arn:aws:iam::atlas:role/nope"),
            ("DurationSeconds", "43200"),
            ("DurationSeconds", "1"),
            ("Action", "AssumeRole"),
            ("RoleSessionName", "x"),
        ] {
            let mut f = form(&good);
            f.retain(|(k, _)| *k != name);
            f.push((name, value));
            let (status, xml) = assume(addr, &f).await;
            assert!(status == 400 || status == 403, "{name}={value}: {xml}");
            assert!(!xml.contains("AccessKeyId"), "{name}={value}");
        }
        tokens.push(good);
    });

    let records = log.records();
    let granted = records
        .iter()
        .find(|r| r["operation"] == "AssumeRoleWithWebIdentity" && r["status"] == 200)
        .unwrap();
    assert_eq!(granted["principal"], "role:ci");
    assert_eq!(granted["subject"], "repo:acme/app:main");
    assert_eq!(granted["issuer"], ISSUER);
    let session = granted["session"].as_str().unwrap();
    assert!(records
        .iter()
        .any(|r| r["operation"] == "PutObject" && r["session"] == session));
    assert!(records.iter().any(|r| r["reason"] == "wrong audience"));
    let text = log.text();
    for secret in issued.iter().chain(&tokens) {
        assert!(
            !text.contains(secret.as_str()),
            "the audit log holds a secret"
        );
    }
}

#[test]
fn keys_fetched_from_the_issuer_are_verified_against() {
    // Test processes have no `main` to pick the TLS provider.
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let c = cluster();
    let idp = Idp::new();
    let body = idp.jwks.to_string();
    let listener = bind();
    let url = format!("http://{}/keys", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        use std::io::Read;
        for mut s in listener.incoming().flatten() {
            let _ = s.read(&mut [0u8; 4096]);
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    let file = json!({ "oidc": {
        "providers": [{
            "issuer": ISSUER, "audiences": ["atlas-s3"],
            "jwks_uri": url, "algorithms": ["ES256"]
        }],
        "roles": { "ci": {
            "issuer": ISSUER, "claims": { "sub": ["repo:acme/*"] },
            "policy": { "Statement": [] }
        } }
    } });
    let g = gateway(&c).with_iam(iam(&file, true, ".".as_ref()));
    let _keep = g.clone();
    let rt = runtime();
    let addr = serve(&rt, g, &Captured::default());
    rt.block_on(async {
        let (status, xml) = assume(addr, &form(&idp.token(&claims()))).await;
        assert_eq!(status, 200, "{xml}");
        let (status, _) = assume(addr, &form(&Idp::new().token(&claims()))).await;
        assert_eq!(status, 400);
    });
}

/// A policy names no versions, so allowing every action on an object must not reach its versions,
/// and allowing writes must not include retention that cannot be undone.
#[test]
fn a_grant_on_an_object_does_not_reach_its_versions_or_set_retention() {
    let c = cluster();
    let log = Captured::default();
    let file = json!({ "keys": { "admin": { "Statement": [
        { "Effect": "Allow", "Action": ["s3:GetObject", "s3:PutObject", "s3:DeleteObject"],
          "Resource": "arn:aws:s3:::data/*" }
    ] } } });
    let g = gateway(&c).with_iam(iam(&file, false, ".".as_ref()));
    let data = g.buckets().find(|b| b.name == "data").unwrap().clone();
    data.set_versioning(true).unwrap();
    let _keep = g.clone();
    let rt = runtime();
    let addr = serve(&rt, g, &log);
    rt.block_on(async {
        let admin = who(ADMIN);
        assert_eq!(put(addr, &admin, "/data/k").await, 200);
        assert_eq!(get(addr, &admin, "/data/k").await, 200);
    });
    let id = data.versions("k").unwrap()[0].id.clone();
    rt.block_on(async {
        let admin = who(ADMIN);
        let query = format!("versionId={id}");
        for method in ["GET", "DELETE"] {
            let (status, body) = call(addr, &admin, method, "/data/k", &query, &[], "").await;
            assert_eq!(status, 403, "{method}: {body}");
        }
        let source = format!("/data/k?versionId={id}");
        let copy = [("x-amz-copy-source", source.as_str())];
        let (status, body) = call(addr, &admin, "PUT", "/data/copy", "", &copy, "").await;
        assert_eq!(status, 403, "{body}");
        for header in [
            ("x-amz-object-lock-mode", "COMPLIANCE"),
            ("x-amz-object-lock-legal-hold", "ON"),
        ] {
            let (status, body) = call(addr, &admin, "PUT", "/data/l", "", &[header], "x").await;
            assert_eq!(status, 403, "{header:?}: {body}");
        }
        // The plain delete the grant does allow still works, and keeps the version.
        let (status, body) = call(addr, &admin, "DELETE", "/data/k", "", &[], "").await;
        assert_eq!(status, 204, "{body}");
    });
    assert!(data.version("k", &id).is_ok());
}
