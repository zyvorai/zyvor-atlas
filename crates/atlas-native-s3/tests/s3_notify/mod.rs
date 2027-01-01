// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Event notifications end to end: S3 requests against the in-process cluster, received by a
//! local plain-HTTP webhook.

use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
    time::Duration,
};

use atlas_native_s3::{
    notify::{NotificationsSpec, Notifier},
    service::Gateway,
};
use ring::hmac;
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};

use super::*;

const SECRET: &str = "notify-test-secret";

#[derive(Clone)]
struct Delivery {
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

type Log = Arc<Mutex<Vec<Delivery>>>;

/// Records every request. `/flaky` answers 500 the first time, `/redirect` always redirects to
/// `/followed`, `/reject` answers 400; everything else 200.
async fn webhook() -> (String, Log) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let log = Log::default();
    let (seen, location) = (log.clone(), format!("{base}/followed"));
    tokio::spawn(async move {
        loop {
            let (mut s, _) = listener.accept().await.unwrap();
            let (seen, location) = (seen.clone(), location.clone());
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let (head, start) = loop {
                    let mut chunk = [0; 4096];
                    let n = s.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "request cut short");
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break (String::from_utf8(buf[..i].to_vec()).unwrap(), i + 4);
                    }
                };
                let mut lines = head.lines();
                let path = lines.next().unwrap().split(' ').nth(1).unwrap().to_string();
                let headers: HashMap<String, String> = lines
                    .filter_map(|l| l.split_once(": "))
                    .map(|(k, v)| (k.to_ascii_lowercase(), v.to_string()))
                    .collect();
                let len: usize = headers["content-length"].parse().unwrap();
                while buf.len() < start + len {
                    let mut chunk = [0; 4096];
                    let n = s.read(&mut chunk).await.unwrap();
                    assert!(n > 0, "body cut short");
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = String::from_utf8(buf[start..start + len].to_vec()).unwrap();
                let status = {
                    let mut seen = seen.lock().unwrap();
                    let first = !seen.iter().any(|d| d.path == path);
                    seen.push(Delivery {
                        path: path.clone(),
                        headers,
                        body,
                    });
                    match path.as_str() {
                        "/flaky" if first => "500 Internal Server Error".to_string(),
                        "/redirect" => format!("307 Temporary Redirect\r\nlocation: {location}"),
                        "/reject" => "400 Bad Request".to_string(),
                        _ => "200 OK".to_string(),
                    }
                };
                let answer =
                    format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
                let _ = s.write_all(answer.as_bytes()).await;
            });
        }
    });
    (base, log)
}

fn verify(d: &Delivery) {
    let signed = format!(
        "{}.{}.{}",
        d.headers["x-atlas-timestamp"], d.headers["x-atlas-delivery"], d.body
    );
    let tag = d.headers["x-atlas-signature"]
        .strip_prefix("sha256=")
        .unwrap();
    let expected = hmac::sign(
        &hmac::Key::new(hmac::HMAC_SHA256, SECRET.as_bytes()),
        signed.as_bytes(),
    );
    let expected: String = expected
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(tag, expected);
}

/// `(eventName, key)` of each delivery to `path`, in order.
fn events(log: &Log, path: &str) -> Vec<(String, String)> {
    log.lock()
        .unwrap()
        .iter()
        .filter(|d| d.path == path)
        .map(|d| {
            let r: Value = serde_json::from_str(&d.body).unwrap();
            let r = &r["Records"][0];
            (
                r["eventName"].as_str().unwrap().to_string(),
                r["s3"]["object"]["key"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[test]
fn changes_reach_the_webhooks_that_asked() {
    let c = Cluster::start();
    c.create_fs("events");
    let rt = runtime();
    // The cluster client is blocking, so the bucket is opened outside the async blocks.
    let bucket = c.bucket("events", "events", false);
    let (hook, log) = rt.block_on(webhook());
    let (notifier, addr) = {
        let _runtime = rt.enter();
        let all = ["s3:ObjectCreated:*", "s3:ObjectRemoved:*"];
        let destination = |id: &str, events: &[&str], prefix: &str| {
            json!({
                "id": id, "url": format!("{hook}/{id}"), "bucket": "events", "events": events,
                "prefix": prefix, "secret": SECRET, "allow_http": true,
            })
        };
        let spec: NotificationsSpec = serde_json::from_value(json!({
            "destinations": [
                destination("flaky", &all, "in/"),
                destination("redirect", &["s3:ObjectCreated:Put"], "in/a"),
                destination("reject", &["s3:ObjectCreated:Put"], "in/a"),
            ],
        }))
        .unwrap();
        let notifier = Notifier::start(spec, &BTreeSet::from(["events"])).unwrap();
        let gateway = Gateway::new(vec![bucket], None).with_notifications(notifier.clone());
        (notifier, serve(&rt, gateway, false))
    };
    rt.block_on(async {
        let base = format!("http://{addr}/events");
        let http = reqwest::Client::new();

        let ok = |r: (u16, String, String)| assert!(r.0 < 300, "{} {}", r.0, r.2);
        ok(send(http.put(format!("{base}/in/a")).body("hello")).await);
        ok(send(http.put(format!("{base}/out/a")).body("unwatched")).await);
        ok(send(
            http.put(format!("{base}/in/b"))
                .header("x-amz-copy-source", "/events/in/a"),
        )
        .await);
        let url = format!("{base}/in/c");
        let upload = start_upload(&http, &url, None, "part").await;
        let done = send(complete(&http, &url, &upload)).await;
        assert!(completed(&done), "{}", done.2);
        ok(send(http.delete(format!("{base}/in/a"))).await);
        // Deleting nothing is not an event.
        ok(send(http.delete(format!("{base}/in/never"))).await);
        ok(send(http.post(format!("{base}?delete")).body(
            "<Delete><Object><Key>in/b</Key></Object><Object><Key>in/never</Key></Object></Delete>",
        ))
        .await);

        // One retry after a second, then the rest in order.
        for _ in 0..200 {
            if events(&log, "/flaky").len() >= 6 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        notifier.shutdown(Duration::from_secs(5)).await;
        let got = events(&log, "/flaky");
        let expected = [
            ("ObjectCreated:Put", "in/a"),
            ("ObjectCreated:Put", "in/a"),
            ("ObjectCreated:Copy", "in/b"),
            ("ObjectCreated:CompleteMultipartUpload", "in/c"),
            ("ObjectRemoved:Delete", "in/a"),
            ("ObjectRemoved:Delete", "in/b"),
        ]
        .map(|(e, k)| (e.to_string(), k.to_string()));
        assert_eq!(got, expected);
        let deliveries = log.lock().unwrap().clone();
        deliveries.iter().for_each(verify);
        let flaky: Vec<_> = deliveries.iter().filter(|d| d.path == "/flaky").collect();
        assert_eq!(
            flaky[0].headers["x-atlas-delivery"],
            flaky[1].headers["x-atlas-delivery"]
        );
        assert_eq!(flaky[0].body, flaky[1].body);
        // A redirect is not followed, and neither it nor a 400 is retried.
        assert_eq!(events(&log, "/redirect").len(), 1);
        assert_eq!(events(&log, "/reject").len(), 1);
        assert!(events(&log, "/followed").is_empty());
        assert_eq!(notifier.dropped(), 2);
    });
}
