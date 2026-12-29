// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! The `atlas-native-s3` binary itself, started with real flags against an in-process cluster:
//! real TLS with SSE-C, plain HTTP, and files that must stop the start without being quoted.

// Each test binary uses its own part of the harness.
#[allow(dead_code)]
mod harness;

use std::{
    net::{SocketAddr, TcpStream},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    time::{Duration, Instant},
};

use harness::*;

const SSE_S3_KEY: &str = "7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c7c";

/// A cluster with the filesystem `data` and the files a gateway needs.
struct Setup {
    cluster: Cluster,
    dir: tempfile::TempDir,
}

impl Setup {
    fn new() -> Self {
        let cluster = Cluster::start();
        cluster.create_fs("data");
        let s = Self {
            cluster,
            dir: tempfile::tempdir().unwrap(),
        };
        s.file("token", TOKEN);
        s.file("buckets.json", r#"[{"bucket":"data","fs":"data"}]"#);
        s.file(
            "credentials.json",
            &format!(
                r#"[{{"access_key":"{}","secret_key":"{}"}}]"#,
                ADMIN.0, ADMIN.1
            ),
        );
        s.file(
            "sse.json",
            &format!(r#"{{"active":"k1","keys":{{"k1":"{SSE_S3_KEY}"}}}}"#),
        );
        s
    }

    fn path(&self, name: &str) -> String {
        self.dir.path().join(name).to_str().unwrap().to_string()
    }

    fn file(&self, name: &str, content: &str) -> String {
        std::fs::write(self.dir.path().join(name), content).unwrap();
        self.path(name)
    }

    /// The flags every start needs, `credentials` excepted.
    fn base(&self, listen: SocketAddr, credentials: &str) -> Vec<String> {
        let mut v: Vec<String> = [
            "--endpoint",
            &self.cluster.endpoints().join(","),
            "--token-file",
            &self.path("token"),
            "--buckets-file",
            &self.path("buckets.json"),
            "--credentials-file",
            credentials,
            "--listen",
            &listen.to_string(),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        // The test nodes accept at most 1 MiB per request.
        v.extend(["--retry-secs", "20", "--max-io-bytes", "1048576"].map(String::from));
        v
    }
}

fn free_port() -> SocketAddr {
    bind().local_addr().unwrap()
}

/// A running gateway; its output goes to a file.
struct Gateway {
    child: Child,
    log: PathBuf,
}

impl Gateway {
    fn spawn(dir: &Path, name: &str, args: &[String], rust_log: Option<&str>) -> Self {
        let log = dir.join(name);
        let out = std::fs::File::create(&log).unwrap();
        let mut c = Command::new(env!("CARGO_BIN_EXE_atlas-native-s3"));
        c.args(args)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(out.try_clone().unwrap())
            .stderr(out);
        if let Some(f) = rust_log {
            c.env("RUST_LOG", f);
        }
        Self {
            child: c.spawn().unwrap(),
            log,
        }
    }

    fn log(&self) -> String {
        String::from_utf8_lossy(&std::fs::read(&self.log).unwrap()).into_owned()
    }

    fn wait(&mut self, limit: Duration) -> Option<ExitStatus> {
        let until = Instant::now() + limit;
        while Instant::now() < until {
            if let Some(s) = self.child.try_wait().unwrap() {
                return Some(s);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    fn listening(&mut self, at: SocketAddr) {
        let until = Instant::now() + Duration::from_secs(60);
        while TcpStream::connect(at).is_err() {
            assert!(
                self.child.try_wait().unwrap().is_none() && Instant::now() < until,
                "the gateway did not start:\n{}",
                self.log()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// SIGTERM, then a clean exit.
    fn stop(&mut self) {
        // SAFETY: signals the child this value owns, which has not been waited for.
        unsafe { libc::kill(self.child.id() as libc::pid_t, libc::SIGTERM) };
        let status = self.wait(Duration::from_secs(60));
        assert!(
            status.is_some_and(|s| s.success()),
            "{status:?}:\n{}",
            self.log()
        );
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A CA and a leaf for 127.0.0.1: `(CA PEM, chain PEM, key PEM)`.
fn certificates() -> (String, String, String) {
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca = rcgen::CertificateParams::new(Vec::new()).unwrap();
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca_cert = ca.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::new(ca, ca_key);
    let key = rcgen::KeyPair::generate().unwrap();
    let leaf = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()])
        .unwrap()
        .signed_by(&key, &issuer)
        .unwrap();
    (ca_cert.pem(), leaf.pem(), key.serialize_pem())
}

/// The secrets of a log that must not be in it.
#[track_caller]
fn holds_none(log: &str, secrets: &[&str]) {
    for secret in secrets {
        // Also as `Debug` prints bytes.
        let bytes = format!("{:?}", &secret.as_bytes()[..secret.len().min(12)]);
        let bytes = bytes.trim_matches(['[', ']']);
        for form in [*secret, bytes] {
            if let Some(at) = log.find(form) {
                let from = log[..at].rfind('\n').map_or(0, |n| n + 1);
                let line: String = log[from..].chars().take(160).collect();
                panic!("a secret was written: {line}...");
            }
        }
    }
}

fn client(ca: Option<&str>) -> reqwest::Client {
    #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
    let _ = rustls::crypto::ring::default_provider().install_default();
    let mut b = reqwest::Client::builder().timeout(Duration::from_secs(60));
    if let Some(ca) = ca {
        b = b.tls_certs_only([reqwest::Certificate::from_pem(ca.as_bytes()).unwrap()]);
    }
    b.build().unwrap()
}

#[test]
fn tls_with_customer_keys_and_versions_leaves_no_secret_in_any_log() {
    let s = Setup::new();
    let (ca, cert, key) = certificates();
    let at = free_port();
    let audit = s.path("audit.jsonl");
    let mut args = s.base(at, &s.path("credentials.json"));
    args.extend(
        [
            "--tls-cert",
            &s.file("tls.crt", &cert),
            "--tls-key",
            &s.file("tls.key", &key),
            "--sse-c",
            "--sse-s3-key-file",
            &s.path("sse.json"),
            "--audit-log",
            &audit,
        ]
        .map(String::from),
    );
    // As loud as can be asked for, the header-printing libraries included.
    let mut gateway = Gateway::spawn(
        s.dir.path(),
        "gateway.log",
        &args,
        Some("trace,s3s=trace,s3s::ops=trace,hyper=trace,h2=trace,hyper_util=trace"),
    );
    gateway.listening(at);
    let s3 = S3 {
        base: format!("https://{at}"),
        http: client(Some(&ca)),
    };
    let rt = runtime();
    rt.block_on(async {
        // The certificate is checked, and the port takes no plain HTTP.
        assert!(client(None).get(&s3.base).send().await.is_err());
        let plain = format!("http://{at}/data");
        assert!(client(None).get(&plain).send().await.is_err());

        let enabled = "<VersioningConfiguration><Status>Enabled</Status></VersioningConfiguration>";
        s3.send("PUT", "/data", "versioning=", &[], enabled)
            .await
            .ok();
        let data = pattern(200_000, 7);
        let put = s3
            .put("/data/k", &customer("", 0x31), data.clone())
            .await
            .ok();
        let v1 = put.header("x-amz-version-id");
        assert_eq!(
            put.header("x-amz-server-side-encryption-customer-algorithm"),
            "AES256"
        );
        let parts = [pattern(5 << 20, 1), pattern(100, 2)];
        s3.multipart("/data/k", &customer("", 0x32), &customer("", 0x32), &parts)
            .await;
        let got = s3.get("/data/k", "", &customer("", 0x32)).await.ok();
        assert!(got.body == parts.concat());
        s3.get("/data/k", "", &customer("", 0x31)).await.expect(403);
        s3.get("/data/k", "", &[]).await.expect(400);

        // The noncurrent version, under its own key, re-encrypted under a third.
        let mut copy = header("x-amz-copy-source", &format!("/data/k?versionId={v1}"));
        copy.extend(customer("copy-source-", 0x31));
        copy.extend(customer("", 0x33));
        s3.put("/data/copy", &copy, "").await.ok();
        let got = s3.get("/data/copy", "", &customer("", 0x33)).await.ok();
        assert!(got.body == data);
        let version = format!("versionId={v1}");
        let got = s3.get("/data/k", &version, &customer("", 0x31)).await.ok();
        assert!(got.body == data);
    });
    drop(rt);
    gateway.stop();

    let audit = std::fs::read_to_string(audit).unwrap();
    for op in ["PutObject", "CompleteMultipartUpload", "CopyObject"] {
        assert!(audit.contains(op), "{audit}");
    }
    let log = gateway.log();
    assert!(
        log.contains("TRACE") || log.contains("DEBUG"),
        "the filter did nothing"
    );
    let keys: Vec<String> = [0x31, 0x32, 0x33].map(customer_key).to_vec();
    let mut secrets = vec![ADMIN.1, TOKEN, SSE_S3_KEY];
    secrets.extend(keys.iter().map(String::as_str));
    holds_none(&log, &secrets);
    holds_none(&audit, &secrets);
}

/// The requests that carry a customer key, sent over plain HTTP to `s3`.
async fn refused_over_plain_http(s3: &S3) {
    let forwarded = [
        header("x-forwarded-proto", "https"),
        header("forwarded", "proto=https"),
    ]
    .concat();
    let key = customer("", 0x31);
    let source = [
        header("x-amz-copy-source", "/data/there"),
        customer("copy-source-", 0x31),
    ]
    .concat();
    s3.put("/data/there", &[], "plain").await.ok();
    let created = s3.send("POST", "/data/mp", "uploads=", &[], "").await.ok();
    let id = tags(&created.text(), "UploadId").remove(0);
    let part = format!("partNumber=1&uploadId={id}");
    for (method, path, query, headers) in [
        ("PUT", "/data/new", "", key.clone()),
        ("PUT", "/data/new", "", [key.clone(), forwarded].concat()),
        // One header of the three is enough to refuse.
        ("PUT", "/data/new", "", key[1..2].to_vec()),
        ("GET", "/data/there", "", key.clone()),
        ("HEAD", "/data/there", "", key.clone()),
        ("POST", "/data/new", "uploads=", key.clone()),
        ("PUT", "/data/mp", part.as_str(), key.clone()),
        ("PUT", "/data/mp", part.as_str(), source.clone()),
        ("PUT", "/data/new", "", source.clone()),
    ] {
        let r = s3.send(method, path, query, &headers, "").await;
        assert_eq!(r.status, 400, "{method} {path}?{query}: {}", r.text());
    }
    s3.get("/data/new", "", &[]).await.expect(404);
    let uploads = s3.get("/data", "uploads=", &[]).await.ok();
    assert_eq!(tags(&uploads.text(), "UploadId").len(), 1);
}

#[test]
fn plain_http_takes_no_customer_key() {
    let s = Setup::new();
    let at = free_port();
    let mut args = s.base(at, &s.path("credentials.json"));
    args.extend(["--sse-s3-key-file".into(), s.path("sse.json")]);
    // Without `--sse-c` nothing holds the libraries' logging back.
    let mut gateway = Gateway::spawn(s.dir.path(), "plain.log", &args, Some("trace"));
    gateway.listening(at);
    let s3 = S3 {
        base: format!("http://{at}"),
        http: client(None),
    };
    let rt = runtime();
    rt.block_on(refused_over_plain_http(&s3));
    drop(rt);
    gateway.stop();
    let log = gateway.log();
    assert!(log.contains("DEBUG"), "the filter did nothing");
    holds_none(&log, &[&customer_key(0x31), ADMIN.1, TOKEN]);

    // SSE-C cannot be asked for without TLS at all.
    let mut args = s.base(free_port(), &s.path("credentials.json"));
    args.push("--sse-c".into());
    let mut refused = Gateway::spawn(s.dir.path(), "no-tls.log", &args, None);
    let status = refused.wait(Duration::from_secs(30)).expect("it started");
    assert!(!status.success());
    assert!(refused.log().contains("--tls-cert"), "{}", refused.log());
}

/// Starts with `extra` flags, which must fail, naming `about` and quoting none of `secrets`.
#[track_caller]
fn fails(s: &Setup, credentials: &str, extra: &[&str], about: &str, secrets: &[&str]) {
    let mut args = s.base(free_port(), credentials);
    args.extend(extra.iter().map(|a| a.to_string()));
    let mut g = Gateway::spawn(s.dir.path(), "bad.log", &args, None);
    let status = g.wait(Duration::from_secs(60));
    let log = g.log();
    let status = status.unwrap_or_else(|| panic!("{about}: it started:\n{log}"));
    holds_none(&log, secrets);
    assert_eq!(status.code(), Some(1), "{about}: {log}");
    assert!(log.contains(about), "{about}: {log}");
}

#[test]
fn bad_files_stop_the_start_without_being_quoted() {
    let s = Setup::new();
    let good = s.path("credentials.json");
    let secret = "Zq9-do-not-print-this-secret";

    for bad in [
        format!(r#"[{{"access_key":"admin","secret_key":"{secret}""#),
        format!(r#"[{{"access_key":"admin","secret_key":"{secret}","extra":1}}]"#),
        format!(r#"{{"admin":"{secret}"}}"#),
        format!(r#""{secret}""#),
    ] {
        let f = s.file("bad-credentials", &bad);
        fails(&s, &f, &[], "credentials file", &[secret]);
    }

    for bad in [
        format!(r#"{{"destinations":"{secret}"}}"#),
        format!(r#"{{"destinations":[{{"secret":"{secret}""#),
        format!(
            r#"{{"destinations":[{{"id":"a","url":"ftp://h/?t={secret}","bucket":"data",
                "events":["s3:ObjectCreated:*"],"secret":"{secret}"}}]}}"#
        ),
    ] {
        let f = s.file("bad-notifications", &bad);
        fails(
            &s,
            &good,
            &["--notifications-file", &f],
            "notification",
            &[secret],
        );
    }

    let hex = "ab".repeat(31);
    for bad in [
        format!(r#"{{"active":"k","keys":{{"k":"{hex}"}}}}"#),
        format!(r#"{{"active":"k","keys":{{"k":"{hex}"#),
        format!(r#"{{"active":"k","keys":"{hex}"}}"#),
        format!(r#""{hex}""#),
    ] {
        let f = s.file("bad-sse", &bad);
        fails(
            &s,
            &good,
            &["--sse-s3-key-file", &f],
            "SSE-S3 key file",
            &[&hex],
        );
    }

    let iam = s.file("iam.json", "{}");
    let sts = s.file("sts.key", secret);
    fails(
        &s,
        &good,
        &["--iam-file", &iam, "--sts-key-file", &sts],
        "IAM file",
        &[secret],
    );
    // The credentials file given where the policy file belongs.
    fails(&s, &good, &["--iam-file", &good], "IAM file", &[ADMIN.1]);
}

/// The ways a private key file arrives damaged: the newlines lost, or turned into `\n`.
fn damaged(key: &str) -> Vec<String> {
    let one_line = key.trim().replace('\n', " ");
    vec![
        format!("{one_line} x"),
        key.replace('\n', "\\n"),
        key.replace("PRIVATE KEY-----\n", "PRIVATE KEY----"),
        // Cut short.
        key[..key.len() - 40].to_string(),
    ]
}

/// A part of a PEM key's base64 that identifies it.
fn key_body(key: &str) -> String {
    key.lines().nth(1).unwrap()[..40].to_string()
}

#[test]
fn a_damaged_private_key_stops_the_start_without_being_printed() {
    let s = Setup::new();
    let good = s.path("credentials.json");
    let (ca, cert, key) = certificates();
    let body = key_body(&key);
    let cert_file = s.file("tls.crt", &cert);
    let ca_file = s.file("ca.crt", &ca);
    for bad in damaged(&key) {
        let f = s.file("bad.key", &bad);
        fails(
            &s,
            &good,
            &["--tls-cert", &cert_file, "--tls-key", &f],
            "TLS key",
            &[&body],
        );
        // The key file given for the certificate.
        fails(
            &s,
            &good,
            &["--tls-cert", &f, "--tls-key", &f],
            "TLS",
            &[&body],
        );
        let identity = s.file("bad-identity.pem", &(cert.clone() + &bad));
        fails(
            &s,
            &good,
            &[
                "--direct-reads",
                "--data-ca-file",
                &ca_file,
                "--data-identity-file",
                &identity,
            ],
            "identity",
            &[&body],
        );
        fails(
            &s,
            &good,
            &["--identity-file", &identity],
            "identity",
            &[&body],
        );
    }
}
