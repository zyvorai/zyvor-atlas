// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

//! Versioning and Object Lock against the in-process cluster.

use super::*;

/// Status, headers and body of a request.
async fn full(req: reqwest::RequestBuilder) -> (u16, reqwest::header::HeaderMap, String) {
    let r = req.send().await.unwrap();
    let (s, h) = (r.status().as_u16(), r.headers().clone());
    (s, h, r.text().await.unwrap())
}

fn header(h: &reqwest::header::HeaderMap, name: &str) -> String {
    h.get(name)
        .map_or_else(String::new, |v| v.to_str().unwrap().to_string())
}

async fn set_versioning(http: &reqwest::Client, bucket: &str, status: &str) -> u16 {
    let body =
        format!("<VersioningConfiguration><Status>{status}</Status></VersioningConfiguration>");
    super::status(http.put(format!("{bucket}?versioning")).body(body)).await
}

/// PUTs `body` and returns the version id of the response (empty without one).
async fn put(http: &reqwest::Client, url: &str, body: &str) -> String {
    let (s, h, text) = full(http.put(url).body(body.to_string())).await;
    assert_eq!(s, 200, "{text}");
    header(&h, "x-amz-version-id")
}

async fn get(http: &reqwest::Client, url: &str) -> (u16, String) {
    let (s, _, body) = full(http.get(url)).await;
    (s, body)
}

/// `(key, version id, is latest, is delete marker)` of every entry of ListObjectVersions,
/// read `page` entries at a time, versions before markers within a page.
async fn list_versions(
    http: &reqwest::Client,
    bucket: &str,
    query: &str,
    page: usize,
) -> (Vec<(String, String, bool, bool)>, Vec<String>) {
    let (mut out, mut prefixes) = (Vec::new(), Vec::new());
    let mut marker = String::new();
    for _ in 0..100 {
        let url = format!("{bucket}?versions&max-keys={page}&{query}{marker}");
        let (s, _, xml) = full(http.get(&url)).await;
        assert_eq!(s, 200, "{xml}");
        let mut count = 0;
        for (tag, is_marker) in [("Version", false), ("DeleteMarker", true)] {
            for e in tags(&xml, tag) {
                count += 1;
                out.push((
                    tags(&e, "Key").remove(0),
                    tags(&e, "VersionId").remove(0),
                    tags(&e, "IsLatest")[0] == "true",
                    is_marker,
                ));
            }
        }
        for cp in tags(&xml, "CommonPrefixes") {
            count += 1;
            prefixes.extend(tags(&cp, "Prefix"));
        }
        assert!(count <= page, "{xml}");
        if !xml.contains("<IsTruncated>true</IsTruncated>") {
            return (out, prefixes);
        }
        marker = format!("&key-marker={}", tags(&xml, "NextKeyMarker").remove(0));
        if let Some(v) = tags(&xml, "NextVersionIdMarker").pop() {
            marker.push_str(&format!("&version-id-marker={v}"));
        }
    }
    panic!("the listing did not end");
}

fn serve_one(c: &Cluster, rt: &tokio::runtime::Runtime, fs: &str) -> String {
    c.create_fs(fs);
    gateways(c, rt, fs, 1).remove(0)
}

#[test]
fn versions_are_kept_listed_read_deleted_and_restored() {
    let c = Cluster::start();
    let rt = runtime();
    let bucket = serve_one(&c, &rt, "ver");
    let ops = c.ops("ver");
    rt.block_on(async {
        let http = reqwest::Client::new();
        conditions_available(&http, &bucket).await;
        assert_eq!(status(http.delete(format!("{bucket}/warm"))).await, 204);
        let url = format!("{bucket}/dir/file.txt");

        // Unversioned: no ids, and an overwrite keeps nothing.
        assert_eq!(put(&http, &url, "zero").await, "");
        let (_, _, xml) = full(http.get(format!("{bucket}?versioning"))).await;
        assert!(!xml.contains("<Status>"), "{xml}");
        assert_eq!(set_versioning(&http, &bucket, "Enabled").await, 200);
        let (_, _, xml) = full(http.get(format!("{bucket}?versioning"))).await;
        assert!(xml.contains("<Status>Enabled</Status>"), "{xml}");

        // The object from before is version `null` and survives overwrites.
        let v1 = put(&http, &url, "one").await;
        let v2 = put(&http, &url, "two").await;
        assert!(v1.len() == 32 && v1 < v2, "{v1} {v2}");
        assert_eq!(get(&http, &url).await, (200, "two".into()));
        let (s, h, body) = full(http.get(&url)).await;
        assert_eq!((s, body.as_str()), (200, "two"));
        assert_eq!(header(&h, "x-amz-version-id"), v2);
        for (id, want) in [(v1.as_str(), "one"), (v2.as_str(), "two"), ("null", "zero")] {
            assert_eq!(
                get(&http, &format!("{url}?versionId={id}")).await,
                (200, want.into())
            );
            assert_eq!(
                status(http.head(format!("{url}?versionId={id}"))).await,
                200
            );
        }
        assert_eq!(
            status(http.get(format!("{url}?versionId={v1}x"))).await,
            404
        );
        // The current version is the file mounts see.
        assert_eq!(
            tokio::task::block_in_place(|| read_path(&ops, "dir/file.txt")),
            b"two"
        );

        // A delete hides the object behind a marker; the versions stay.
        let (s, h, _) = full(http.delete(&url)).await;
        assert_eq!(s, 204);
        assert_eq!(header(&h, "x-amz-delete-marker"), "true");
        let marker = header(&h, "x-amz-version-id");
        let (s, h, body) = full(http.get(&url)).await;
        assert_eq!(s, 404, "{body}");
        assert_eq!(header(&h, "x-amz-delete-marker"), "true");
        assert_eq!(
            status(http.get(format!("{url}?versionId={marker}"))).await,
            405
        );
        assert_eq!(get(&http, &format!("{url}?versionId={v2}")).await.1, "two");
        let gone = tokio::task::block_in_place(|| ops.lookup(ROOT_INO, "dir"));
        assert!(gone.is_err(), "the directory is pruned");
        let (_, _, xml) = full(http.get(format!("{bucket}?list-type=2"))).await;
        assert!(
            xml.contains("<ListBucketResult") && !xml.contains("<Key>"),
            "{xml}"
        );

        let entry = |v: &str, latest: bool, marker: bool| {
            ("dir/file.txt".to_string(), v.to_string(), latest, marker)
        };
        let (all, _) = list_versions(&http, &bucket, "", 100).await;
        assert_eq!(
            all,
            [
                entry(&v2, false, false),
                entry(&v1, false, false),
                entry("null", false, false),
                entry(&marker, true, true),
            ]
        );
        // Paging visits each entry once, newest first.
        let (paged, _) = list_versions(&http, &bucket, "", 1).await;
        assert_eq!(
            paged,
            [
                entry(&marker, true, true),
                entry(&v2, false, false),
                entry(&v1, false, false),
                entry("null", false, false),
            ]
        );

        // Removing the marker restores the newest version.
        let (s, h, _) = full(http.delete(format!("{url}?versionId={marker}"))).await;
        assert_eq!(
            (s, header(&h, "x-amz-delete-marker").as_str()),
            (204, "true")
        );
        assert_eq!(get(&http, &url).await, (200, "two".into()));
        assert_eq!(
            tokio::task::block_in_place(|| read_path(&ops, "dir/file.txt")),
            b"two"
        );

        // Removing the current version makes the previous one current.
        assert_eq!(
            status(http.delete(format!("{url}?versionId={v2}"))).await,
            204
        );
        assert_eq!(get(&http, &url).await, (200, "one".into()));
        assert_eq!(status(http.get(format!("{url}?versionId={v2}"))).await, 404);
        // Removing a version again is not an error.
        assert_eq!(
            status(http.delete(format!("{url}?versionId={v2}"))).await,
            204
        );

        // A restored version that is overwritten is still there once.
        let v3 = put(&http, &url, "three").await;
        let (all, _) = list_versions(&http, &bucket, "", 100).await;
        assert_eq!(
            all,
            [
                entry(&v3, true, false),
                entry(&v1, false, false),
                entry("null", false, false),
            ]
        );

        // A copy of an old version restores it as a new one; tags are per version.
        let (s, h, body) = full(http.put(&url).header(
            "x-amz-copy-source",
            format!("/ver/dir/file.txt?versionId={v1}"),
        ))
        .await;
        assert_eq!(s, 200, "{body}");
        assert_eq!(header(&h, "x-amz-copy-source-version-id"), v1);
        let v4 = header(&h, "x-amz-version-id");
        assert_eq!(get(&http, &url).await.1, "one");
        let tagging =
            "<Tagging><TagSet><Tag><Key>k</Key><Value>old</Value></Tag></TagSet></Tagging>";
        assert_eq!(
            status(
                http.put(format!("{url}?tagging&versionId={v3}"))
                    .body(tagging)
            )
            .await,
            200
        );
        let (_, _, xml) = full(http.get(format!("{url}?tagging&versionId={v3}"))).await;
        assert!(xml.contains("<Value>old</Value>"), "{xml}");
        let (_, _, xml) = full(http.get(format!("{url}?tagging"))).await;
        assert!(!xml.contains("<Value>"), "{xml}");

        // Changing headers in place is a new version too.
        let (s, h, body) = full(
            http.put(&url)
                .header("x-amz-copy-source", "/ver/dir/file.txt")
                .header("x-amz-metadata-directive", "REPLACE")
                .header("content-type", "text/csv"),
        )
        .await;
        assert_eq!(s, 200, "{body}");
        assert_ne!(header(&h, "x-amz-version-id"), v4);
        let (_, h, _) = full(http.head(format!("{url}?versionId={v4}"))).await;
        assert_ne!(header(&h, "content-type"), "text/csv");

        // Removing every version leaves no trace.
        let (all, _) = list_versions(&http, &bucket, "", 100).await;
        for (_, id, _, _) in all {
            assert_eq!(
                status(http.delete(format!("{url}?versionId={id}"))).await,
                204
            );
        }
        assert_eq!(list_versions(&http, &bucket, "", 100).await.0, []);
        assert_eq!(status(http.get(&url)).await, 404);
    });
    no_temporary_files(&ops);
}

#[test]
fn version_listings_group_prefixes_and_suspension_replaces_only_the_null_version() {
    let c = Cluster::start();
    let rt = runtime();
    let bucket = serve_one(&c, &rt, "sus");
    rt.block_on(async {
        let http = reqwest::Client::new();
        conditions_available(&http, &bucket).await;
        assert_eq!(status(http.delete(format!("{bucket}/warm"))).await, 204);
        // A retention set while unversioned is on the `null` version.
        let worm = format!("{bucket}/w");
        put(&http, &worm, "worm").await;
        let locked = http
            .put(format!("{worm}?retention"))
            .body(locked_for_an_hour());
        assert_eq!(status(locked).await, 200);
        assert_eq!(set_versioning(&http, &bucket, "Enabled").await, 200);
        // Suspended writes and deletes replace the `null` version, so they are refused.
        assert_eq!(set_versioning(&http, &bucket, "Suspended").await, 200);
        assert_eq!(status(http.put(&worm).body("x")).await, 403);
        assert_eq!(status(http.delete(&worm)).await, 403);
        // Enabled ones keep it.
        assert_eq!(set_versioning(&http, &bucket, "Enabled").await, 200);
        put(&http, &worm, "new").await;
        assert_eq!(
            get(&http, &format!("{worm}?versionId=null")).await.1,
            "worm"
        );
        assert_eq!(
            status(http.delete(format!("{worm}?versionId=null"))).await,
            403
        );
        assert_eq!(set_versioning(&http, &bucket, "Suspended").await, 200);
        assert_eq!(status(http.put(&worm).body("x")).await, 403);
        assert_eq!(set_versioning(&http, &bucket, "Enabled").await, 200);
        for key in ["a/1", "a/2", "b", "c/1", "d"] {
            put(&http, &format!("{bucket}/{key}"), "v").await;
        }
        // Keys that only have history are listed, and grouped like the others.
        for key in ["a/1", "a/2", "d"] {
            assert_eq!(status(http.delete(format!("{bucket}/{key}"))).await, 204);
        }
        for page in [1, 2, 100] {
            let (all, prefixes) = list_versions(&http, &bucket, "delimiter=/", page).await;
            assert_eq!(prefixes, ["a/", "c/"], "page {page}");
            let keys: Vec<_> = all.iter().map(|e| (e.0.as_str(), e.3)).collect();
            assert_eq!(keys.len(), 5, "{keys:?}");
            let (all, _) = list_versions(&http, &bucket, "prefix=a/", page).await;
            assert_eq!(all.len(), 4, "page {page}: {all:?}");
        }

        let url = format!("{bucket}/s");
        let old = put(&http, &url, "kept").await;
        assert_eq!(set_versioning(&http, &bucket, "Suspended").await, 200);
        // Suspended writes have no id and replace one another, not the enabled versions.
        assert_eq!(put(&http, &url, "n1").await, "");
        assert_eq!(put(&http, &url, "n2").await, "");
        let (all, _) = list_versions(&http, &bucket, "prefix=s", 100).await;
        let ids: Vec<_> = all.iter().map(|e| e.1.clone()).collect();
        assert_eq!(ids, ["null".to_string(), old.clone()]);
        assert_eq!(get(&http, &format!("{url}?versionId=null")).await.1, "n2");

        // A suspended delete replaces the null version with a null marker.
        let (s, h, _) = full(http.delete(&url)).await;
        assert_eq!((s, header(&h, "x-amz-version-id").as_str()), (204, "null"));
        let (all, _) = list_versions(&http, &bucket, "prefix=s", 100).await;
        let got: Vec<_> = all.iter().map(|e| (e.1.clone(), e.3)).collect();
        assert_eq!(got, [(old.clone(), false), ("null".to_string(), true)]);
        assert_eq!(status(http.get(&url)).await, 404);
        assert_eq!(
            get(&http, &format!("{url}?versionId={old}")).await.1,
            "kept"
        );
    });
}

#[test]
fn concurrent_versioned_writes_and_conditions_keep_every_version() {
    let c = Cluster::start();
    c.create_fs("race");
    let rt = runtime();
    let buckets = gateways(&c, &rt, "race", 2);
    rt.block_on(async {
        let http = reqwest::Client::new();
        conditions_available(&http, &buckets[0]).await;
        assert_eq!(
            status(http.delete(format!("{}/warm", buckets[0]))).await,
            204
        );
        assert_eq!(set_versioning(&http, &buckets[0], "Enabled").await, 200);

        let writes = (0..8).map(|i| {
            let (http, url) = (http.clone(), format!("{}/hot", buckets[i % 2]));
            tokio::spawn(async move { put(&http, &url, &format!("w{i}")).await })
        });
        let mut ids = Vec::new();
        for w in writes.collect::<Vec<_>>() {
            ids.push(w.await.unwrap());
        }
        let (all, _) = list_versions(&http, &buckets[0], "", 100).await;
        let mut listed: Vec<_> = all.iter().map(|e| e.1.clone()).collect();
        // The current version is listed first, then the others newest first.
        assert!(listed.windows(2).all(|w| w[0] > w[1]), "{listed:?}");
        ids.sort();
        listed.sort();
        assert_eq!(listed, ids);
        for id in &ids {
            let (s, body) = get(&http, &format!("{}/hot?versionId={id}", buckets[1])).await;
            assert!(s == 200 && body.starts_with('w'), "{s} {body}");
        }

        // If-None-Match still has one winner, including over a delete marker.
        let url = format!("{}/once", buckets[0]);
        for round in 0..2 {
            let creates = (0..6).map(|i| {
                let url = format!("{}/once", buckets[i % 2]);
                let req = http.put(url).header("if-none-match", "*").body("x");
                tokio::spawn(status(req))
            });
            let mut won = 0;
            for w in creates.collect::<Vec<_>>() {
                won += u32::from(w.await.unwrap() == 200);
            }
            assert_eq!(won, 1, "round {round}");
            assert_eq!(status(http.delete(&url)).await, 204);
        }
        let (all, _) = list_versions(&http, &buckets[0], "prefix=once", 100).await;
        assert_eq!(all.len(), 4, "{all:?}");
    });
    no_temporary_files(&c.ops("race"));
}

#[test]
fn object_lock_protects_versions_with_default_retention_and_legal_hold() {
    let c = Cluster::start();
    let rt = runtime();
    let bucket = serve_one(&c, &rt, "lock");
    rt.block_on(async {
        let http = reqwest::Client::new();
        conditions_available(&http, &bucket).await;
        assert_eq!(status(http.delete(format!("{bucket}/warm"))).await, 204);
        let config = "<ObjectLockConfiguration><ObjectLockEnabled>Enabled</ObjectLockEnabled>\
                      <Rule><DefaultRetention><Mode>COMPLIANCE</Mode><Days>1</Days>\
                      </DefaultRetention></Rule></ObjectLockConfiguration>";
        let lock_url = format!("{bucket}?object-lock");
        let url = format!("{bucket}/doc");

        // Lock needs versioning, and lock headers need a lock.
        assert_eq!(status(http.get(&lock_url)).await, 404);
        assert_eq!(status(http.put(&lock_url).body(config)).await, 409);
        assert_eq!(
            status(
                http.put(&url)
                    .header("x-amz-object-lock-legal-hold", "ON")
                    .body("x")
            )
            .await,
            400
        );
        assert_eq!(status(http.get(&url)).await, 404);
        let before = {
            assert_eq!(set_versioning(&http, &bucket, "Enabled").await, 200);
            put(&http, &url, "before").await
        };
        assert_eq!(
            status(
                http.put(format!("{url}?legal-hold"))
                    .body("<LegalHold><Status>ON</Status></LegalHold>")
            )
            .await,
            400
        );
        let governance = config.replace("COMPLIANCE", "GOVERNANCE");
        assert_eq!(status(http.put(&lock_url).body(governance)).await, 400);
        assert_eq!(status(http.put(&lock_url).body(config)).await, 200);
        let (_, _, xml) = full(http.get(&lock_url)).await;
        assert!(xml.contains("<Days>1</Days>"), "{xml}");
        assert_eq!(set_versioning(&http, &bucket, "Suspended").await, 409);

        // New versions are born locked; older ones are not.
        let v1 = put(&http, &url, "one").await;
        let (_, h, _) = full(http.head(&url)).await;
        assert_eq!(header(&h, "x-amz-object-lock-mode"), "COMPLIANCE");
        assert!(!header(&h, "x-amz-object-lock-retain-until-date").is_empty());
        let version = |id: &str| format!("{url}?versionId={id}");
        assert_eq!(status(http.delete(version(&v1))).await, 403);

        // Overwrite and delete add a version and a marker; the locked version stays.
        let v2 = put(&http, &url, "two").await;
        assert_eq!(status(http.delete(&url)).await, 204);
        for id in [&v1, &v2] {
            assert_eq!(status(http.delete(version(id))).await, 403);
        }
        assert_eq!(get(&http, &version(&v1)).await, (200, "one".into()));
        assert_eq!(status(http.delete(version(&before))).await, 204);
        let body =
            format!("<Delete><Object><Key>doc</Key><VersionId>{v1}</VersionId></Object></Delete>");
        let (_, _, xml) = full(http.post(format!("{bucket}?delete")).body(body)).await;
        assert!(xml.contains("<Code>AccessDenied</Code>"), "{xml}");

        // A multipart upload is locked when it completes.
        let part_url = format!("{bucket}/big");
        let upload = start_upload(&http, &part_url, None, "parts").await;
        let done = send(complete(&http, &part_url, &upload)).await;
        assert!(completed(&done), "{done:?}");
        assert_eq!(status(http.get(format!("{part_url}?retention"))).await, 200);

        // Legal hold, without any retention: the configuration keeps the lock, not the default.
        let no_default = "<ObjectLockConfiguration><ObjectLockEnabled>Enabled\
                          </ObjectLockEnabled></ObjectLockConfiguration>";
        assert_eq!(status(http.put(&lock_url).body(no_default)).await, 200);
        let (s, h, body) = full(
            http.put(format!("{bucket}/held"))
                .header("x-amz-object-lock-legal-hold", "ON")
                .body("h"),
        )
        .await;
        assert_eq!(s, 200, "{body}");
        let held = format!("{bucket}/held?versionId={}", header(&h, "x-amz-version-id"));
        let hold_url = format!("{bucket}/held?legal-hold");
        let (_, _, xml) = full(http.get(&hold_url)).await;
        assert!(xml.contains("<Status>ON</Status>"), "{xml}");
        assert_eq!(status(http.delete(&held)).await, 403);
        // A plain delete only adds a marker; the held version stays.
        assert_eq!(status(http.delete(format!("{bucket}/held"))).await, 204);
        assert_eq!(status(http.delete(&held)).await, 403);
        assert_eq!(get(&http, &held).await, (200, "h".into()));
        let off = "<LegalHold><Status>OFF</Status></LegalHold>";
        let version_hold = format!("{held}&legal-hold");
        assert_eq!(status(http.put(&version_hold).body(off)).await, 200);
        assert_eq!(status(http.delete(&held)).await, 204);
        assert_eq!(status(http.get(&held)).await, 404);
    });
    no_temporary_files(&c.ops("lock"));
}
