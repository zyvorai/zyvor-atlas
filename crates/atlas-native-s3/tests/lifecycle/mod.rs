// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Lifecycle configuration and passes, against the cluster of `../s3.rs`.

use std::sync::atomic::AtomicBool;

use atlas_native::{ConditionalUnlink, SetAttr};
use atlas_native_s3::lifecycle::Report;

use super::*;

const DAY: i64 = 86_400;

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

fn pass(b: &Bucket, at: i64, dry_run: bool) -> Report {
    b.apply_lifecycle(Some(at), dry_run, &AtomicBool::new(false))
        .unwrap()
}

fn config(rules: &str) -> String {
    format!(
        "<LifecycleConfiguration xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">{rules}\
         </LifecycleConfiguration>"
    )
}

fn expire_after_a_day(filter: &str) -> String {
    format!(
        "<Rule><ID>r</ID><Status>Enabled</Status>{filter}\
         <Expiration><Days>1</Days></Expiration></Rule>"
    )
}

/// One gateway over a fresh filesystem, and the same bucket for running passes.
fn setup(c: &Cluster, rt: &tokio::runtime::Runtime, fs: &str) -> (String, Bucket) {
    c.create_fs(fs);
    let g = Gateway::new(vec![c.bucket(fs, fs, false)], None);
    let url = format!("http://{}/{fs}", serve(rt, g, false));
    (url, c.bucket(fs, fs, false))
}

async fn put_rules(http: &reqwest::Client, url: &str, rules: &str) -> (u16, String) {
    let (s, _, text) = send(http.put(format!("{url}?lifecycle")).body(config(rules))).await;
    (s, text)
}

async fn exists(http: &reqwest::Client, url: &str, key: &str) -> bool {
    match status(http.head(format!("{url}/{key}"))).await {
        200 => true,
        404 => false,
        s => panic!("HEAD {key}: {s}"),
    }
}

#[test]
fn configuration_is_stored_returned_and_never_partly_accepted() {
    let c = Cluster::start();
    let rt = runtime();
    let (url, b) = setup(&c, &rt, "conf");
    let http = reqwest::Client::new();
    rt.block_on(async {
        let get = || http.get(format!("{url}?lifecycle"));
        let (s, _, xml) = send(get()).await;
        assert_eq!(s, 404, "{xml}");
        assert!(xml.contains("NoSuchLifecycleConfiguration"), "{xml}");

        // Anything not understood refuses the whole document.
        let good = expire_after_a_day("<Filter><Prefix>a/</Prefix></Filter>");
        for bad in [
            // A misspelt condition would otherwise widen the rule to the whole bucket.
            expire_after_a_day("<Filter><Prefx>a/</Prefx></Filter>"),
            expire_after_a_day(""),
            "<Rule><Status>Enabled</Status><Filter/>\
             <Transition><Days>1</Days><StorageClass>GLACIER</StorageClass></Transition></Rule>"
                .to_string(),
        ] {
            let (s, text) = put_rules(&http, &url, &format!("{good}{bad}")).await;
            assert!(s == 400 || s == 501, "{s} {bad} {text}");
            assert_eq!(status(get()).await, 404, "{bad}");
        }

        let rules = format!(
            "{good}<Rule><ID>up</ID><Status>Disabled</Status><Prefix>b/</Prefix>\
             <AbortIncompleteMultipartUpload><DaysAfterInitiation>3</DaysAfterInitiation>\
             </AbortIncompleteMultipartUpload></Rule>"
        );
        let (s, text) = put_rules(&http, &url, &rules).await;
        assert_eq!(s, 200, "{text}");
        let (s, _, xml) = send(get()).await;
        assert_eq!(s, 200);
        assert_eq!(tags(&xml, "ID"), ["r", "up"], "{xml}");
        assert_eq!(tags(&xml, "Status"), ["Enabled", "Disabled"]);
        assert_eq!(tags(&xml, "Prefix"), ["a/", "b/"]);
        assert_eq!(tags(&xml, "DaysAfterInitiation"), ["3"]);

        assert_eq!(status(http.delete(format!("{url}?lifecycle"))).await, 204);
        assert_eq!(status(get()).await, 404);
        assert_eq!(status(http.delete(format!("{url}?lifecycle"))).await, 204);
    });

    // A read-only bucket takes no rules and runs no passes.
    let rules = serde_json::from_value(json!({ "rules": [
        { "id": "all", "enabled": true, "prefix": "", "expire_days": 1 }
    ]}))
    .unwrap();
    b.set_lifecycle(&rules).unwrap();
    let ro = c.bucket("conf", "conf", true);
    let url = format!(
        "http://{}/conf",
        serve(
            &rt,
            Gateway::new(vec![c.bucket("conf", "conf", true)], None),
            false
        )
    );
    rt.block_on(async {
        assert_eq!(status(http.get(format!("{url}?lifecycle"))).await, 200);
        let (s, _) = put_rules(&http, &url, &expire_after_a_day("<Filter/>")).await;
        assert_eq!(s, 403);
        assert_eq!(status(http.delete(format!("{url}?lifecycle"))).await, 403);
    });
    assert_eq!(pass(&ro, now() + 30 * DAY, false), Report::default());
}

#[test]
fn a_pass_expires_exactly_what_the_rules_say() {
    let c = Cluster::start();
    let rt = runtime();
    let (url, b) = setup(&c, &rt, "exp");
    let http = reqwest::Client::new();
    let gone = ["tmp/a", "tmp/deep/er/b", "t/tagged"];
    let kept = ["keep/a", "t/other", "t/plain", "tmp/locked", "tmp/dir/"];
    rt.block_on(async {
        for (key, tagging) in [
            ("tmp/a", ""),
            ("tmp/deep/er/b", ""),
            ("t/tagged", "class=scratch&x=y"),
            ("t/other", "class=keep"),
            ("t/plain", ""),
            ("keep/a", ""),
            ("tmp/locked", ""),
        ] {
            let mut req = http.put(format!("{url}/{key}")).body("data");
            if !tagging.is_empty() {
                req = req.header("x-amz-tagging", tagging);
            }
            assert_eq!(status(req).await, 200, "{key}");
        }
        assert_eq!(status(http.put(format!("{url}/tmp/dir/"))).await, 200);
        let lock = http
            .put(format!("{url}/tmp/locked?retention"))
            .body(locked_for_an_hour());
        assert_eq!(status(lock).await, 200);
        let rules = format!(
            "{}{}",
            expire_after_a_day("<Filter><Prefix>tmp/</Prefix></Filter>"),
            "<Rule><ID>tag</ID><Status>Enabled</Status>\
             <Filter><Tag><Key>class</Key><Value>scratch</Value></Tag></Filter>\
             <Expiration><Days>1</Days></Expiration></Rule>"
        );
        let (s, text) = put_rules(&http, &url, &rules).await;
        assert_eq!(s, 200, "{text}");
    });

    // Nothing is a day old yet.
    assert_eq!(pass(&b, now(), false), Report::default());
    // Ten days on, a dry run counts and removes nothing.
    let dry = pass(&b, now() + 10 * DAY, true);
    assert_eq!((dry.expired, dry.expired_bytes, dry.locked), (3, 12, 1));
    rt.block_on(async {
        for key in gone {
            assert!(exists(&http, &url, key).await, "{key}");
        }
    });
    // The lock holds however far ahead the pass's clock is.
    let done = pass(&b, now() + 40_000 * DAY, false);
    assert_eq!(done, dry);
    rt.block_on(async {
        for key in gone {
            assert!(!exists(&http, &url, key).await, "{key}");
        }
        for key in kept {
            assert!(exists(&http, &url, key).await, "{key}");
        }
    });
    // Emptied directories go with their objects.
    let tmp = b.ops.lookup(ROOT_INO, "tmp").unwrap().ino;
    assert_eq!(b.ops.lookup(tmp, "deep").unwrap_err(), libc::ENOENT);
    let again = pass(&b, now() + 10 * DAY, false);
    assert_eq!((again.expired, again.locked), (0, 1));
}

#[test]
fn an_old_modification_time_alone_does_not_expire_a_file() {
    let c = Cluster::start();
    let rt = runtime();
    let (url, b) = setup(&c, &rt, "old");
    let http = reqwest::Client::new();
    rt.block_on(async {
        let (s, text) = put_rules(&http, &url, &expire_after_a_day("<Filter/>")).await;
        assert_eq!(s, 200, "{text}");
    });
    // As `cp -p` or an unpacked archive leaves it: written now, dated 2001.
    let f = b
        .ops
        .mknode(ROOT_INO, "restored", NodeType::File, None, 0o644, 0, 0)
        .unwrap();
    b.ops.write(f.ino, 0, b"x").unwrap();
    b.ops.flush(f.ino).unwrap();
    b.ops
        .setattr(
            f.ino,
            SetAttr {
                mtime_ns: Some(1_000_000_000 * 1_000_000_000),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(pass(&b, now(), false), Report::default());
    assert!(rt.block_on(exists(&http, &url, "restored")));
    assert_eq!(pass(&b, now() + 10 * DAY, false).expired, 1);
    assert!(!rt.block_on(exists(&http, &url, "restored")));
}

#[test]
fn the_cluster_refuses_to_remove_what_changed_or_is_locked() {
    let c = Cluster::start();
    let rt = runtime();
    let (url, b) = setup(&c, &rt, "cas-rm");
    let http = reqwest::Client::new();
    let read = || {
        b.ops.forget_entry(ROOT_INO, "k");
        let a = b.ops.lookup(ROOT_INO, "k").unwrap();
        ConditionalUnlink {
            fs: String::new(),
            parent: ROOT_INO,
            name: "k".into(),
            ino: a.ino,
            size: a.size,
            mtime_ns: a.mtime_ns,
            ctime_ns: a.ctime_ns,
            retain_xattr: Some("user.atlas.s3.retain".into()),
            now_ns: 0,
        }
    };
    let k = format!("{url}/k");
    rt.block_on(async { assert_eq!(status(http.put(&k).body("v1")).await, 200) });
    // Overwritten, then retagged, after being judged.
    let judged = read();
    rt.block_on(async { assert_eq!(status(http.put(&k).body("v2")).await, 200) });
    assert!(matches!(
        b.ops.unlink_if(&judged),
        Err(libc::ECANCELED | libc::ENOENT)
    ));
    let judged = read();
    rt.block_on(async {
        let tagging = "<Tagging><TagSet><Tag><Key>a</Key><Value>b</Value></Tag></TagSet></Tagging>";
        let req = http.put(format!("{k}?tagging")).body(tagging);
        assert_eq!(status(req).await, 200);
    });
    assert_eq!(b.ops.unlink_if(&judged), Err(libc::ECANCELED));
    // Locked, even for a caller that has seen the lock.
    rt.block_on(async {
        let lock = http
            .put(format!("{k}?retention"))
            .body(locked_for_an_hour());
        assert_eq!(status(lock).await, 200);
    });
    assert_eq!(b.ops.unlink_if(&read()), Err(libc::EAGAIN));
    assert!(rt.block_on(exists(&http, &url, "k")));
}

#[test]
fn passes_on_two_gateways_remove_each_object_once() {
    let c = Cluster::start();
    let rt = runtime();
    let (url, a) = setup(&c, &rt, "two");
    let b = c.bucket("two", "two", false);
    let http = reqwest::Client::new();
    rt.block_on(async {
        for i in 0..40 {
            let req = http.put(format!("{url}/d{}/o{i}", i % 4)).body("x");
            assert_eq!(status(req).await, 200);
        }
        let (s, text) = put_rules(&http, &url, &expire_after_a_day("<Filter/>")).await;
        assert_eq!(s, 200, "{text}");
    });
    let at = now() + 10 * DAY;
    let (x, y) = std::thread::scope(|s| {
        let x = s.spawn(|| pass(&a, at, false));
        let y = s.spawn(|| pass(&b, at, false));
        (x.join().unwrap(), y.join().unwrap())
    });
    assert_eq!(x.expired + y.expired, 40, "{x:?} {y:?}");
    assert_eq!(x.failed + y.failed, 0, "{x:?} {y:?}");
    let (s, _, xml) = rt.block_on(send(http.get(&url)));
    assert_eq!(s, 200);
    assert!(tags(&xml, "Key").is_empty(), "{xml}");
}

#[test]
fn unfinished_uploads_are_aborted_by_age_and_prefix() {
    let c = Cluster::start();
    let rt = runtime();
    let (url, b) = setup(&c, &rt, "mpu");
    let http = reqwest::Client::new();
    let (old, other) = rt.block_on(async {
        let old = start_upload(&http, &format!("{url}/in/big"), None, "part").await;
        let other = start_upload(&http, &format!("{url}/out/big"), None, "part").await;
        let rules = "<Rule><Status>Enabled</Status><Filter><Prefix>in/</Prefix></Filter>\
             <AbortIncompleteMultipartUpload><DaysAfterInitiation>2</DaysAfterInitiation>\
             </AbortIncompleteMultipartUpload></Rule>";
        let (s, text) = put_rules(&http, &url, rules).await;
        assert_eq!(s, 200, "{text}");
        (old, other)
    });
    assert_eq!(pass(&b, now() + DAY, false), Report::default());
    assert_eq!(pass(&b, now() + 10 * DAY, true).aborted_uploads, 1);
    assert_eq!(b.list_uploads("").unwrap().len(), 2);
    assert_eq!(pass(&b, now() + 10 * DAY, false).aborted_uploads, 1);
    rt.block_on(async {
        let r = send(complete(&http, &format!("{url}/in/big"), &old)).await;
        assert!(!completed(&r) && r.2.contains("NoSuchUpload"), "{r:?}");
        let r = send(complete(&http, &format!("{url}/out/big"), &other)).await;
        assert!(completed(&r), "{r:?}");
    });
}

#[test]
fn a_pass_removes_nothing_it_cannot_do_safely() {
    let c = Cluster::start();
    let rt = runtime();
    let (url, b) = setup(&c, &rt, "safe");
    let http = reqwest::Client::new();
    rt.block_on(async {
        assert_eq!(status(http.put(format!("{url}/k")).body("v")).await, 200);
        let (s, text) = put_rules(&http, &url, &expire_after_a_day("<Filter/>")).await;
        assert_eq!(s, 200, "{text}");
    });
    let at = now() + 10 * DAY;

    // Stopped before it starts.
    let stopped = AtomicBool::new(true);
    assert_eq!(
        b.apply_lifecycle(Some(at), false, &stopped).unwrap(),
        Report::default()
    );

    // A cluster without the conditional unlink: no plain delete in its place.
    for refuse in [404u16, 409] {
        let endpoints = c
            .meta
            .iter()
            .map(|n| refusing_proxy(n.http_addr(), refuse))
            .collect();
        let mut cfg = ClientConfig::new(endpoints);
        cfg.token = Some(TOKEN.into());
        cfg.retry_for = Duration::from_secs(20);
        let older = Bucket {
            name: "safe".into(),
            ops: Ops::new(
                Client::new(cfg).unwrap(),
                "safe",
                OpsConfig {
                    max_io_bytes: 1 << 20,
                    cache_leases: true,
                    readahead_bytes: 0,
                    ..OpsConfig::default()
                },
            ),
            read_only: false,
            uid: 0,
            gid: 0,
            leftovers: Default::default(),
        };
        assert!(older
            .apply_lifecycle(Some(at), false, &AtomicBool::new(false))
            .is_err());
        assert!(rt.block_on(exists(&http, &url, "k")), "{refuse}");
    }

    // Under legal hold (as object-lock support records it), until it is lifted.
    let k = b.ops.lookup(ROOT_INO, "k").unwrap().ino;
    let hold = |v: &[u8]| {
        b.ops
            .setxattr(k, "user.atlas.s3.hold", v, false, false)
            .unwrap();
    };
    hold(b"ON");
    let r = pass(&b, at, false);
    assert_eq!((r.expired, r.locked), (0, 1));
    hold(b"OFF");
    assert_eq!(pass(&b, at, true).expired, 1);

    // A suspended bucket: expiring would replace the null version, so nothing is expired.
    b.set_versioning(false).unwrap();
    assert_eq!(pass(&b, at, false), Report::default());
    assert!(rt.block_on(exists(&http, &url, "k")));
    b.ops
        .removexattr(ROOT_INO, "user.atlas.s3.versioning")
        .unwrap();

    // A versioning state this build does not know: nothing is done.
    b.ops
        .setxattr(ROOT_INO, "user.atlas.s3.versioning", b"Other", false, false)
        .unwrap();
    assert!(b
        .apply_lifecycle(Some(at), false, &AtomicBool::new(false))
        .is_err());
    // The gateway itself answers 500 in that state, so look through the filesystem.
    b.ops.forget_entry(ROOT_INO, "k");
    assert!(b.ops.lookup(ROOT_INO, "k").is_ok());
    b.ops
        .removexattr(ROOT_INO, "user.atlas.s3.versioning")
        .unwrap();

    // A configuration from a newer build, with a condition this one does not know.
    let newer = br#"{"rules":[{"id":"x","enabled":true,"expire_days":1,"only_if":"y"}]}"#;
    b.ops
        .setxattr(ROOT_INO, "user.atlas.s3.lifecycle", newer, false, false)
        .unwrap();
    assert!(b
        .apply_lifecycle(Some(at), false, &AtomicBool::new(false))
        .is_err());
    assert!(rt.block_on(exists(&http, &url, "k")));
}

/// Writes `body` at `key`.
async fn write(http: &reqwest::Client, url: &str, key: &str, body: &str) {
    let req = http.put(format!("{url}/{key}")).body(body.to_string());
    assert_eq!(status(req).await, 200, "{key}");
}

/// `key`'s versions, newest first: the content of each, or `-` for a delete marker.
fn history(b: &Bucket, key: &str) -> Vec<String> {
    b.versions(key)
        .unwrap()
        .iter()
        .map(|v| {
            if v.marker {
                return "-".to_string();
            }
            let o = b.version(key, &v.id).unwrap();
            let len = usize::try_from(o.size).unwrap();
            String::from_utf8(b.read(o.ino, 0, len).unwrap()).unwrap()
        })
        .collect()
}

/// The id of `key`'s version with content `body`.
fn id_of(b: &Bucket, key: &str, body: &str) -> String {
    let at = history(b, key).iter().position(|c| c == body).unwrap();
    b.versions(key).unwrap().remove(at).id
}

fn noncurrent(filter: &str, days: u32, keep: Option<u32>) -> String {
    let keep = keep.map_or_else(String::new, |k| {
        format!("<NewerNoncurrentVersions>{k}</NewerNoncurrentVersions>")
    });
    format!(
        "<Rule><ID>old</ID><Status>Enabled</Status>{filter}<NoncurrentVersionExpiration>\
         <NoncurrentDays>{days}</NoncurrentDays>{keep}</NoncurrentVersionExpiration></Rule>"
    )
}

const MARKERS: &str = "<Rule><ID>markers</ID><Status>Enabled</Status><Filter/><Expiration>\
     <ExpiredObjectDeleteMarker>true</ExpiredObjectDeleteMarker></Expiration></Rule>";

fn versioned(c: &Cluster, rt: &tokio::runtime::Runtime, fs: &str) -> (String, Bucket) {
    let (url, b) = setup(c, rt, fs);
    b.set_versioning(true).unwrap();
    rt.block_on(conditions_available(&reqwest::Client::new(), &url));
    b.delete_object("warm", None).unwrap();
    let marker = b.versions("warm").unwrap();
    for v in marker {
        b.delete_object("warm", Some(&v.id)).unwrap();
    }
    (url, b)
}

fn rules(rt: &tokio::runtime::Runtime, url: &str, rules: &str) {
    let http = reqwest::Client::new();
    let (s, text) = rt.block_on(put_rules(&http, url, rules));
    assert_eq!(s, 200, "{text}");
}

#[test]
fn expiring_a_versioned_object_only_adds_a_delete_marker() {
    let c = Cluster::start();
    let rt = runtime();
    let (url, b) = versioned(&c, &rt, "v-exp");
    let http = reqwest::Client::new();
    rt.block_on(async {
        write(&http, &url, "d/plain", "one").await;
        write(&http, &url, "d/plain", "two").await;
        write(&http, &url, "locked", "kept").await;
    });
    b.set_retention("locked", None, u64::try_from(now() + 3600).unwrap())
        .unwrap();
    rules(&rt, &url, &expire_after_a_day("<Filter/>"));
    assert_eq!(pass(&b, now(), false), Report::default());

    let at = now() + 10 * DAY;
    let dry = pass(&b, at, true);
    assert_eq!((dry.delete_markers, dry.expired), (2, 0), "{dry:?}");
    assert_eq!(history(&b, "d/plain"), ["two", "one"]);

    let done = pass(&b, at, false);
    assert_eq!(done, dry);
    assert_eq!(history(&b, "d/plain"), ["-", "two", "one"]);
    assert_eq!(history(&b, "locked"), ["-", "kept"]);
    assert!(!rt.block_on(exists(&http, &url, "d/plain")));
    // The marker is current now: nothing more happens, however late.
    assert_eq!(pass(&b, now() + 40_000 * DAY, false), Report::default());
}

#[test]
fn noncurrent_versions_expire_by_age_and_count_unless_locked() {
    let c = Cluster::start();
    let rt = runtime();
    let (url, b) = versioned(&c, &rt, "v-non");
    let http = reqwest::Client::new();
    b.set_object_lock(&Default::default()).unwrap();
    rt.block_on(async {
        for key in ["k", "other/k"] {
            for body in ["v1", "v2", "v3", "v4", "v5"] {
                write(&http, &url, key, body).await;
            }
        }
    });
    let v1 = id_of(&b, "k", "v1");
    b.set_retention("k", Some(&v1), u64::try_from(now() + 3600).unwrap())
        .unwrap();
    let v2 = id_of(&b, "k", "v2");
    b.set_legal_hold("k", Some(&v2), true).unwrap();

    // Keeps the two newest noncurrent versions of `k`; `other/` is not covered.
    let k = "<Filter><Prefix>k</Prefix></Filter>";
    rules(&rt, &url, &noncurrent(k, 3, Some(2)));
    let all = ["v5", "v4", "v3", "v2", "v1"];
    // Two days are not three.
    assert_eq!(pass(&b, now() + 2 * DAY, false), Report::default());
    let at = now() + 10 * DAY;
    let dry = pass(&b, at, true);
    assert_eq!((dry.noncurrent_expired, dry.locked), (0, 2), "{dry:?}");

    // Unlocked, the second oldest goes; the retention still holds, at any clock.
    b.set_legal_hold("k", Some(&v2), false).unwrap();
    let dry = pass(&b, at, true);
    assert_eq!(
        (dry.noncurrent_expired, dry.noncurrent_bytes, dry.locked),
        (1, 2, 1)
    );
    assert_eq!(history(&b, "k"), all);
    let done = pass(&b, now() + 40_000 * DAY, false);
    assert_eq!(done, dry);
    assert_eq!(history(&b, "k"), ["v5", "v4", "v3", "v1"]);
    assert_eq!(history(&b, "other/k"), all);

    // Without a count, every noncurrent version goes, and never the current one.
    rules(&rt, &url, &noncurrent("<Filter/>", 1, None));
    let done = pass(&b, at, false);
    assert_eq!(
        (done.noncurrent_expired, done.locked, done.failed),
        (6, 1, 0),
        "{done:?}"
    );
    assert_eq!(history(&b, "k"), ["v5", "v1"]);
    assert_eq!(history(&b, "other/k"), ["v5"]);
    assert!(rt.block_on(exists(&http, &url, "k")));
}

#[test]
fn a_file_with_an_old_date_still_ranks_as_the_newest_noncurrent_version() {
    let c = Cluster::start();
    let rt = runtime();
    let (url, b) = versioned(&c, &rt, "v-old");
    let http = reqwest::Client::new();
    rt.block_on(async {
        for body in ["v1", "v2", "v3", "lost"] {
            write(&http, &url, "k", body).await;
        }
    });
    // As `cp -p` over the key through a mount leaves it: written now, dated 2001.
    b.ops.unlink(ROOT_INO, "k").unwrap();
    let f = b
        .ops
        .mknode(ROOT_INO, "k", NodeType::File, None, 0o644, 0, 0)
        .unwrap();
    b.ops.write(f.ino, 0, b"cp").unwrap();
    b.ops.flush(f.ino).unwrap();
    b.ops
        .setattr(
            f.ino,
            SetAttr {
                mtime_ns: Some(1_000_000_000 * 1_000_000_000),
                ..Default::default()
            },
        )
        .unwrap();
    rt.block_on(write(&http, &url, "k", "v4"));
    // The mount's replacement recorded no version of what it replaced.
    assert_eq!(history(&b, "k"), ["v4", "cp", "v3", "v2", "v1"]);

    rules(&rt, &url, &noncurrent("<Filter/>", 1, Some(2)));
    let done = pass(&b, now() + 10 * DAY, false);
    assert_eq!(done.noncurrent_expired, 2, "{done:?}");
    assert_eq!(history(&b, "k"), ["v4", "cp", "v3"]);
}

#[test]
fn delete_markers_go_only_when_nothing_is_left_behind_them() {
    let c = Cluster::start();
    let rt = runtime();
    let (url, b) = versioned(&c, &rt, "v-mark");
    let http = reqwest::Client::new();
    rt.block_on(async {
        for key in ["a/lone", "b/full"] {
            write(&http, &url, key, "x").await;
        }
    });
    for key in ["a/lone", "b/full"] {
        b.delete_object(key, None).unwrap();
    }
    let x = id_of(&b, "a/lone", "x");
    b.delete_object("a/lone", Some(&x)).unwrap();
    assert_eq!(history(&b, "a/lone"), ["-"]);

    rules(&rt, &url, MARKERS);
    let dry = pass(&b, now(), true);
    assert_eq!(dry.expired_delete_markers, 1, "{dry:?}");
    assert_eq!(history(&b, "a/lone"), ["-"]);
    assert_eq!(pass(&b, now(), false), dry);
    assert!(history(&b, "a/lone").is_empty());
    assert_eq!(history(&b, "b/full"), ["-", "x"]);

    // Once its version has expired, the marker is alone, and the next pass takes it.
    rules(
        &rt,
        &url,
        &format!("{}{MARKERS}", noncurrent("<Filter/>", 1, None)),
    );
    let at = now() + 10 * DAY;
    let first = pass(&b, at, false);
    assert_eq!(
        (first.noncurrent_expired, first.expired_delete_markers),
        (1, 0)
    );
    assert_eq!(history(&b, "b/full"), ["-"]);
    assert_eq!(pass(&b, at, false).expired_delete_markers, 1);
    assert!(history(&b, "b/full").is_empty());
    let (s, _, xml) = rt.block_on(send(http.get(format!("{url}?versions"))));
    assert_eq!(s, 200);
    assert!(tags(&xml, "Key").is_empty(), "{xml}");
}

#[test]
fn versions_that_cannot_be_judged_are_left() {
    let c = Cluster::start();
    let rt = runtime();
    let (url, b) = versioned(&c, &rt, "v-safe");
    let http = reqwest::Client::new();
    rt.block_on(async {
        for key in ["gone", "bad", "held", "good"] {
            write(&http, &url, key, "old").await;
            write(&http, &url, key, "new").await;
        }
    });
    // Removed through a mount: the newest version is data, with no object.
    b.ops.unlink(ROOT_INO, "gone").unwrap();
    // A version whose record is damaged, and a retention that cannot be read.
    let old = b.version("bad", &id_of(&b, "bad", "old")).unwrap();
    b.ops
        .setxattr(old.ino, "user.atlas.s3.version", b"?", false, false)
        .unwrap();
    let old = b.version("held", &id_of(&b, "held", "old")).unwrap();
    b.ops
        .setxattr(old.ino, "user.atlas.s3.retain", b"?", false, false)
        .unwrap();
    rules(
        &rt,
        &url,
        &format!("{}{MARKERS}", noncurrent("<Filter/>", 1, None)),
    );
    let at = now() + 10 * DAY;

    // A cluster without the conditional unlink: no plain delete in its place.
    let endpoints = c
        .meta
        .iter()
        .map(|n| refusing_proxy(n.http_addr(), 404))
        .collect();
    let mut cfg = ClientConfig::new(endpoints);
    cfg.token = Some(TOKEN.into());
    cfg.retry_for = Duration::from_secs(20);
    let older = Bucket {
        name: "v-safe".into(),
        ops: Ops::new(
            Client::new(cfg).unwrap(),
            "v-safe",
            OpsConfig {
                max_io_bytes: 1 << 20,
                cache_leases: true,
                readahead_bytes: 0,
                ..OpsConfig::default()
            },
        ),
        read_only: false,
        uid: 0,
        gid: 0,
        leftovers: Default::default(),
    };
    // The unreadable keys sort before `good`, so the pass gets to it.
    assert!(older
        .apply_lifecycle(Some(at), false, &AtomicBool::new(false))
        .is_err());
    assert_eq!(history(&b, "good"), ["new", "old"]);

    let done = pass(&b, at, false);
    assert_eq!((done.noncurrent_expired, done.failed), (1, 2), "{done:?}");
    assert_eq!(history(&b, "good"), ["new"]);
    assert_eq!(history(&b, "gone"), ["old"]);
    assert_eq!(b.versions("bad").unwrap().len(), 2);
    assert_eq!(history(&b, "held"), ["new", "old"]);
}

#[test]
fn passes_beside_writers_keep_the_current_and_retained_versions() {
    let c = Cluster::start();
    let rt = runtime();
    let (url, a) = versioned(&c, &rt, "v-race");
    let b = c.bucket("v-race", "v-race", false);
    let http = reqwest::Client::new();
    rt.block_on(async {
        for i in 0..4 {
            write(&http, &url, &format!("k{i}"), "first").await;
            write(&http, &url, &format!("k{i}"), "second").await;
        }
    });
    rules(&rt, &url, &noncurrent("<Filter/>", 1, Some(1)));
    let at = now() + 10 * DAY;
    let done = AtomicBool::new(false);
    std::thread::scope(|s| {
        let passes: Vec<_> = [&a, &b]
            .map(|g| {
                let done = &done;
                s.spawn(move || {
                    while !done.load(std::sync::atomic::Ordering::Relaxed) {
                        pass(g, at, false);
                    }
                })
            })
            .into();
        for round in 0..6 {
            for i in 0..4 {
                let key = format!("k{i}");
                rt.block_on(write(&http, &url, &key, &format!("r{round}")));
                // Restores the version before, which the count of one must have kept.
                if round % 2 == 1 {
                    let latest = a.versions(&key).unwrap().remove(0).id;
                    a.delete_object(&key, Some(&latest)).unwrap();
                }
            }
        }
        done.store(true, std::sync::atomic::Ordering::Relaxed);
        for p in passes {
            p.join().unwrap();
        }
    });
    pass(&a, at, false);
    for i in 0..4 {
        let key = format!("k{i}");
        // Rounds 1, 3 and 5 each removed what that round had just written, restoring the one
        // before, which the count of one always keeps. Older ones may or may not have gone
        // before a restore brought them within the count.
        let h = history(&a, &key);
        assert_eq!(h[0], "r4", "{key} {h:?}");
        assert!(h.len() <= 2, "{key} {h:?}");
        assert!(rt.block_on(exists(&http, &url, &key)), "{key}");
    }
}
