// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Prometheus metrics: the counters, and the binary's own `/metrics` listener against an
//! in-process cluster.

// Each test binary uses its own part of the harness.
#[allow(dead_code)]
mod harness;

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

use atlas_native_s3::{
    audit::{AuditLog, Entry},
    lifecycle::Report,
    metrics::{Metrics, Pass},
};
use harness::*;

#[track_caller]
fn has(page: &str, line: &str) {
    assert!(page.lines().any(|l| l == line), "{line} not in:\n{page}");
}

/// The value of the sample `series` (name and labels, as written).
#[track_caller]
fn value(page: &str, series: &str) -> u64 {
    page.lines()
        .find_map(|l| l.strip_prefix(series)?.strip_prefix(' '))
        .unwrap_or_else(|| panic!("{series} not in:\n{page}"))
        .parse()
        .unwrap()
}

struct Full;

impl Write for Full {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::Error::other("full"))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn counts_requests_passes_and_lost_audit_records() {
    let m = Metrics::default();
    let ms = Duration::from_millis;
    m.request(Some("GetObject"), Some(200), ms(3));
    m.request(Some("GetObject"), Some(206), ms(3));
    m.request(Some("GetObject"), Some(404), ms(3));
    m.request(Some("PutObject"), None, ms(3));
    m.request(None, Some(403), ms(3));
    // Nothing is said about passes unless they run, or about buckets that are not served.
    m.lifecycle_pass("data", Pass::Failed);
    let page = m.render(std::iter::empty(), None, None);
    assert!(!page.contains("lifecycle") && !page.contains("audit") && !page.contains("notif"));

    m.lifecycle_enabled(["data"].into_iter(), true);
    let done = Report {
        expired: 2,
        expired_bytes: 10,
        noncurrent_expired: 1,
        noncurrent_bytes: 5,
        ..Report::default()
    };
    m.lifecycle_pass("data", Pass::Done(done));
    m.lifecycle_pass("data", Pass::Done(done));
    m.lifecycle_pass("data", Pass::Failed);
    m.lifecycle_pass("data", Pass::Panicked);
    m.lifecycle_pass("other", Pass::Failed);
    let audit = AuditLog::new(Full);
    audit.write(&Entry::default());
    let page = m.render(std::iter::empty(), None, Some(&audit));
    for line in [
        r#"atlas_s3_requests_total{operation="GetObject",status="2xx"} 2"#,
        r#"atlas_s3_requests_total{operation="GetObject",status="4xx"} 1"#,
        r#"atlas_s3_requests_total{operation="PutObject",status="aborted"} 1"#,
        r#"atlas_s3_requests_total{operation="unknown",status="4xx"} 1"#,
        r#"atlas_s3_request_duration_seconds_count{operation="GetObject"} 3"#,
        "atlas_s3_lifecycle_dry_run 1",
        r#"atlas_s3_lifecycle_passes_total{bucket="data",result="ok"} 2"#,
        r#"atlas_s3_lifecycle_passes_total{bucket="data",result="failed"} 1"#,
        r#"atlas_s3_lifecycle_passes_total{bucket="data",result="panicked"} 1"#,
        r#"atlas_s3_lifecycle_actions_total{bucket="data",action="expired"} 4"#,
        r#"atlas_s3_lifecycle_actions_total{bucket="data",action="noncurrent_expired"} 2"#,
        r#"atlas_s3_lifecycle_expired_bytes_total{bucket="data"} 30"#,
        "atlas_s3_audit_write_failures_total 1",
    ] {
        has(&page, line);
    }
    assert!(!page.contains("other"), "{page}");
}

/// A webhook that accepts everything; returns its address.
fn webhook() -> SocketAddr {
    let listener = bind();
    let at = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for mut socket in listener.incoming().flatten() {
            std::thread::spawn(move || {
                let mut buf = [0; 8192];
                let mut got = Vec::new();
                // The record ends its JSON array and object; nothing follows it.
                while !got.ends_with(b"]}") {
                    match socket.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => got.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = socket.write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            });
        }
    });
    at
}

struct Gateway {
    child: Child,
    log: PathBuf,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn the_binary_serves_metrics_on_their_own_listener() {
    let cluster = Cluster::start();
    cluster.create_fs("data");
    let dir = tempfile::tempdir().unwrap();
    let file = |name: &str, content: &str| {
        let path = dir.path().join(name);
        std::fs::write(&path, content).unwrap();
        path.to_str().unwrap().to_string()
    };
    // Nothing listens on the second destination's port once the listener is dropped.
    let gone = bind().local_addr().unwrap();
    let destination = |id: &str, at: SocketAddr| {
        format!(
            r#"{{"id":"{id}","url":"http://{at}/hook-token","bucket":"data","allow_http":true,
                "events":["s3:ObjectCreated:*"],"secret":"0123456789abcdef"}}"#
        )
    };
    let notifications = format!(
        r#"{{"max_attempts":1,"destinations":[{},{}]}}"#,
        destination("good", webhook()),
        destination("gone", gone)
    );
    let free = || -> SocketAddr {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
    };
    let (at, metrics_at) = (free(), free());
    let log = dir.path().join("gateway.log");
    let out = std::fs::File::create(&log).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_atlas-native-s3"))
        .args(["--endpoint", &cluster.endpoints().join(",")])
        .args(["--token-file", &file("token", TOKEN)])
        .args([
            "--buckets-file",
            &file("buckets.json", r#"[{"bucket":"data","fs":"data"}]"#),
        ])
        .args([
            "--credentials-file",
            &file(
                "credentials.json",
                &format!(
                    r#"[{{"access_key":"{}","secret_key":"{}"}}]"#,
                    ADMIN.0, ADMIN.1
                ),
            ),
        ])
        .args(["--notifications-file", &file("n.json", &notifications)])
        .args(["--audit-log", &file("audit.jsonl", "")])
        .args(["--listen", &at.to_string()])
        .args(["--metrics-listen", &metrics_at.to_string()])
        .args(["--lifecycle-interval-secs", "1"])
        .args(["--retry-secs", "20", "--max-io-bytes", "1048576"])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(out.try_clone().unwrap())
        .stderr(out)
        .spawn()
        .unwrap();
    let mut gateway = Gateway { child, log };
    let until = Instant::now() + Duration::from_secs(60);
    while TcpStream::connect(at).is_err() {
        assert!(
            gateway.child.try_wait().unwrap().is_none() && Instant::now() < until,
            "the gateway did not start:\n{}",
            String::from_utf8_lossy(&std::fs::read(&gateway.log).unwrap())
        );
        std::thread::sleep(Duration::from_millis(50));
    }

    runtime().block_on(async {
        #[allow(deprecated)] // rustls 0.23.48: ring provider has no post-quantum kx
        let _ = rustls::crypto::ring::default_provider().install_default();
        let http = reqwest::Client::new();
        let s3 = S3 {
            base: format!("http://{at}"),
            http: http.clone(),
        };
        let data = pattern(100_000, 3);
        s3.put("/data/private-object-name", &[], data.clone())
            .await
            .ok();
        let got = s3.get("/data/private-object-name", "", &[]).await.ok();
        assert!(got.body == data);
        s3.get("/data/no-such-object", "", &[]).await.expect(404);
        // The S3 port serves no metrics: unsigned, this is a request for a bucket.
        let r = http.get(format!("http://{at}/metrics")).send().await;
        assert_eq!(r.unwrap().status(), 403);

        let url = format!("http://{metrics_at}/metrics");
        let delivered =
            r#"atlas_s3_notifications_delivered_total{destination="good",bucket="data"}"#;
        let dropped = r#"atlas_s3_notifications_dropped_total{destination="gone",bucket="data"}"#;
        let passes = r#"atlas_s3_lifecycle_passes_total{bucket="data",result="ok"}"#;
        let until = Instant::now() + Duration::from_secs(60);
        let page = loop {
            let r = http.get(&url).send().await.unwrap();
            assert_eq!(r.status(), 200);
            assert_eq!(r.headers()["content-type"], "text/plain; version=0.0.4");
            let page = r.text().await.unwrap();
            if value(&page, delivered) == 1
                && value(&page, dropped) == 1
                && value(&page, passes) >= 1
            {
                break page;
            }
            assert!(Instant::now() < until, "{page}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        for line in [
            r#"atlas_s3_requests_total{operation="PutObject",status="2xx"} 1"#,
            r#"atlas_s3_requests_total{operation="GetObject",status="2xx"} 1"#,
            r#"atlas_s3_requests_total{operation="GetObject",status="4xx"} 1"#,
            r#"atlas_s3_requests_total{operation="ListObjects",status="4xx"} 1"#,
            r#"atlas_s3_direct_read_fallbacks_total{bucket="data"} 0"#,
            r#"atlas_s3_direct_write_fallbacks_total{bucket="data"} 0"#,
            r#"atlas_s3_notifications_queued{destination="good",bucket="data"} 0"#,
            "atlas_s3_audit_write_failures_total 0",
        ] {
            has(&page, line);
        }
        assert_eq!(value(&page, "atlas_s3_request_bytes_total"), 100_000);
        assert!(value(&page, "atlas_s3_response_bytes_total") > 100_000);
        for (i, secret) in [
            "private-object-name",
            "no-such-object",
            ADMIN.0,
            ADMIN.1,
            TOKEN,
            "hook-token",
            "0123456789abcdef",
        ]
        .into_iter()
        .enumerate()
        {
            assert!(!page.contains(secret), "secret #{i} is on the metrics page");
        }

        let other = http.get(format!("http://{metrics_at}/data")).send().await;
        assert_eq!(other.unwrap().status(), 404);
        assert_eq!(http.post(&url).send().await.unwrap().status(), 405);
    });
}
