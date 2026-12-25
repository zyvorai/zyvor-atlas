// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Imports from an in-memory bucket into a fresh database.

use super::*;
use atlas_api_types::{
    BackendMode, BackendType, Capabilities, Health, StorageBackend, StorageVolume, VolumeKind,
};
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
struct FakeBucket(BTreeMap<String, Vec<u8>>);

#[async_trait]
impl ImportSource for FakeBucket {
    async fn list_backups(&self, _max: usize) -> Result<(Vec<(String, u64)>, bool)> {
        let all = self.0.iter().filter(|(k, _)| k.starts_with(PREFIX));
        Ok((
            all.map(|(k, v)| (k.clone(), v.len() as u64)).collect(),
            false,
        ))
    }

    async fn read_prefix(&self, key: &str, max: usize) -> Result<Vec<u8>> {
        let v = self.0.get(key).ok_or_else(|| anyhow!("no object {key}"))?;
        Ok(v[..v.len().min(max)].to_vec())
    }
}

fn diff(size: u64) -> Vec<u8> {
    let mut out = b"rbd diff v1\n".to_vec();
    out.push(b't');
    out.extend_from_slice(&1u32.to_le_bytes());
    out.push(b'x');
    out.push(b's');
    out.extend_from_slice(&size.to_le_bytes());
    out.push(b'e');
    out
}

fn key(volume: &str, id: &str) -> String {
    format!("backups/{volume}/{id}.manifest.json")
}

impl FakeBucket {
    /// Store a data backup as the backup job lays it out, after `edit`.
    fn backup(
        &mut self,
        volume: &str,
        id: &str,
        parent: Option<&str>,
        edit: impl FnOnce(&mut Value),
    ) {
        let key = key(volume, id);
        let data_key = format!("{key}.rbd-diff");
        let data = diff(1 << 30);
        let mut m = json!({
            "backup_id": id, "source_volume": volume, "object_key": key,
            "tenant_id": "tenant-a", "pvc": "apps/db", "created_at": "2026-01-02T03:04:05+00:00",
            "data": {
                "data_object": data_key, "data_bytes": data.len(),
                "data_checksum": sha256_hex(&data),
                "rbd": format!("rbd/img@atlasbkp-{}", &id[4..]),
            },
        });
        if let Some(p) = parent {
            let parent_key = self::key(volume, p);
            let checksum = sha256_hex(&self.0[&parent_key]);
            m["data"]["parent"] =
                json!({ "manifest_key": parent_key, "manifest_checksum": checksum });
        }
        edit(&mut m);
        self.0.insert(data_key, data);
        self.0.insert(key, serde_json::to_vec(&m).unwrap());
    }
}

static NEXT: AtomicU64 = AtomicU64::new(0);

async fn rig(tenant: &str) -> (AnyPool, StorageBucket) {
    let db = format!(
        "{}/atlas-import-test-{}-{}.db",
        std::env::temp_dir().display(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst),
    );
    let _ = std::fs::remove_file(&db);
    let url = format!("sqlite://{db}?mode=rwc");
    let pool = atlas_inventory::connect(&url).await.unwrap();
    atlas_inventory::migrate(&pool, &url).await.unwrap();
    atlas_inventory::buckets::register_external(
        &pool,
        "bkt_ext",
        tenant,
        "offsite",
        "offsite",
        "https://s3.example.com",
        "us-east-1",
        "ns",
        "creds",
    )
    .await
    .unwrap();
    let bucket = atlas_inventory::buckets::get_bucket(&pool, "bkt_ext")
        .await
        .unwrap()
        .unwrap();
    (pool, bucket)
}

async fn record(pool: &AnyPool, id: &str) -> Option<BackupRecord> {
    atlas_inventory::backups::get_backup(pool, id)
        .await
        .unwrap()
}

fn reasons(report: &ImportReport) -> String {
    report
        .skipped
        .iter()
        .map(|s| format!("{}: {}\n", s.key, s.reason))
        .collect()
}

#[tokio::test]
async fn a_chain_is_imported_parents_first_and_only_once() {
    let (pool, bucket) = rig("global").await;
    let mut store = FakeBucket::default();
    // The child sorts before its parent.
    store.backup("vol_1", "bkp_b", None, |_| {});
    store.backup("vol_1", "bkp_a", Some("bkp_b"), |_| {});

    let dry = import_from(&pool, &store, &bucket, true).await.unwrap();
    assert_eq!(dry.imported.len(), 2, "{}", reasons(&dry));
    assert!(record(&pool, "bkp_b").await.is_none());

    let done = import_from(&pool, &store, &bucket, false).await.unwrap();
    assert_eq!(done.imported.len(), 2, "{}", reasons(&done));
    let child = record(&pool, "bkp_a").await.unwrap();
    assert_eq!(child.parent_id.as_deref(), Some("bkp_b"));
    assert_eq!(child.format, INCREMENTAL_FORMAT);
    assert_eq!(child.tenant_id, "tenant-a");
    assert_eq!(child.snapshot_id, None);
    assert_eq!(
        child.created_at.as_deref(),
        Some("2026-01-02T03:04:05.000Z")
    );
    let manifest = atlas_inventory::backups::get_manifest(&pool, "bkp_a")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(manifest["volume"]["size_bytes"], 1u64 << 30);

    let again = import_from(&pool, &store, &bucket, false).await.unwrap();
    assert!(again.imported.is_empty());
    assert_eq!(again.already_present.len(), 2);
    assert!(again.skipped.is_empty(), "{}", reasons(&again));
}

#[tokio::test]
async fn an_existing_record_is_not_overwritten() {
    let (pool, bucket) = rig("global").await;
    atlas_inventory::backups::insert_backup(
        &pool,
        "bkp_a",
        "tenant-b",
        "vol_9",
        None,
        "bkt_ext",
        "backups/vol_9/bkp_a.manifest.json",
        "manifest-v1",
        &json!({}),
    )
    .await
    .unwrap();
    let mut store = FakeBucket::default();
    store.backup("vol_1", "bkp_a", None, |_| {});
    let report = import_from(&pool, &store, &bucket, false).await.unwrap();
    assert!(report.imported.is_empty());
    assert_eq!(report.skipped.len(), 1);
    let kept = record(&pool, "bkp_a").await.unwrap();
    assert_eq!(
        (kept.tenant_id.as_str(), kept.volume_id.as_str()),
        ("tenant-b", "vol_9")
    );
}

#[tokio::test]
async fn what_the_bucket_says_is_checked() {
    let (pool, bucket) = rig("tenant-a").await;
    let mut store = FakeBucket::default();
    store.backup("vol_1", "bkp_key", None, |m| {
        m["source_volume"] = "vol_2".into()
    });
    store.backup("vol_1", "bkp_elsewhere", None, |m| {
        m["data"]["data_object"] = "backups/vol_2/x".into()
    });
    store.backup("vol_1", "bkp_other", None, |m| {
        m["tenant_id"] = "tenant-b".into()
    });
    store.backup("vol_1", "bkp_short", None, |m| {
        m["data"]["data_bytes"] = 1.into()
    });
    store.backup("vol_1", "bkp_meta", None, |m| {
        m.as_object_mut().unwrap().remove("data");
    });
    store.backup("vol_1", "bkp_huge", None, |m| {
        m["pad"] = "x".repeat(MAX_MANIFEST).into()
    });
    // Builds on a backup that is refused.
    store.backup("vol_1", "bkp_child", Some("bkp_short"), |_| {});
    store
        .0
        .insert(key("vol_1", "bkp_junk"), b"not json".to_vec());

    let report = import_from(&pool, &store, &bucket, false).await.unwrap();
    assert!(report.imported.is_empty());
    assert_eq!(report.skipped.len(), 8, "{}", reasons(&report));
    assert!(atlas_inventory::backups::list_backups(&pool, None)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn a_backup_is_not_attached_to_another_tenants_volume() {
    let (pool, bucket) = rig("global").await;
    atlas_inventory::upsert_backend(
        &pool,
        &StorageBackend {
            id: "bkd_ceph_lab".into(),
            name: "ceph".into(),
            backend_type: BackendType::Ceph,
            mode: BackendMode::External,
            status: "active".into(),
            capabilities: Capabilities::default(),
            connection_ref: None,
            cordoned: false,
        },
    )
    .await
    .unwrap();
    let volume = StorageVolume {
        id: "vol_1".into(),
        cluster_id: None,
        pool_id: None,
        name: "db".into(),
        kind: VolumeKind::Block,
        backend_native_id: None,
        size_bytes: 1 << 30,
        used_bytes: None,
        state: "bound".into(),
        health: Health::Ok,
        kubernetes_namespace: None,
        pvc_name: None,
        storage_class_name: None,
    };
    atlas_inventory::upsert_volume(&pool, "bkd_ceph_lab", "tenant-b", &volume, None)
        .await
        .unwrap();
    let mut store = FakeBucket::default();
    store.backup("vol_1", "bkp_a", None, |_| {});
    let report = import_from(&pool, &store, &bucket, false).await.unwrap();
    assert!(report.imported.is_empty(), "{}", reasons(&report));
    assert!(record(&pool, "bkp_a").await.is_none());
}

#[test]
fn creation_times_are_never_in_the_future() {
    let now = created_at("2999-01-01T00:00:00Z").unwrap();
    assert!(now.as_str() < "2999");
    assert!(created_at("yesterday").is_none());
    assert_eq!(diff_image_size(&diff(42)), Some(42));
    assert_eq!(diff_image_size(b"rbd diff v1\nt\xff\xff\xff\xff"), None);
}
