// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Chains over an in-memory image and bucket. The fake image writes and applies real
//! `rbd diff v1` streams and, like `rbd import-diff`, needs the from-snapshot on the target.

use super::*;
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use tokio::io::AsyncWriteExt;

const BLOCK: usize = 512;

#[derive(Default)]
struct Image {
    data: Vec<u8>,
    /// Oldest first.
    snaps: Vec<(String, Vec<u8>)>,
}

#[derive(Default)]
struct FakeImage(Mutex<Image>);

impl FakeImage {
    fn sized(len: usize) -> Self {
        let image = Self::default();
        image.0.lock().unwrap().data = vec![0; len];
        image
    }

    fn write(&self, at: usize, byte: u8, len: usize) {
        self.0.lock().unwrap().data[at..at + len].fill(byte);
    }

    fn resize(&self, len: usize) {
        self.0.lock().unwrap().data.resize(len, 0);
    }

    fn data(&self) -> Vec<u8> {
        self.0.lock().unwrap().data.clone()
    }

    fn snaps(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .snaps
            .iter()
            .map(|(n, _)| n.clone())
            .collect()
    }

    fn at(&self, snap: &str) -> Result<Vec<u8>> {
        self.0
            .lock()
            .unwrap()
            .snaps
            .iter()
            .find(|(n, _)| n == snap)
            .map(|(_, d)| d.clone())
            .ok_or_else(|| anyhow!("no snapshot {snap}"))
    }
}

fn name_record(out: &mut Vec<u8>, tag: u8, name: &str) {
    out.push(tag);
    out.extend_from_slice(&(name.len() as u32).to_le_bytes());
    out.extend_from_slice(name.as_bytes());
}

fn take<'a>(d: &mut &'a [u8], n: usize) -> &'a [u8] {
    let (head, tail) = d.split_at(n);
    *d = tail;
    head
}

fn take_u64(d: &mut &[u8]) -> u64 {
    u64::from_le_bytes(take(d, 8).try_into().unwrap())
}

#[async_trait]
impl RbdImage for FakeImage {
    fn spec(&self) -> String {
        "pool/img".into()
    }

    async fn snap_list(&self) -> Result<Vec<String>> {
        Ok(self.snaps())
    }

    async fn snap_create(&self, snap: &str) -> Result<()> {
        if self.snaps().iter().any(|s| s == snap) {
            anyhow::bail!("snapshot {snap} exists");
        }
        let mut image = self.0.lock().unwrap();
        let data = image.data.clone();
        image.snaps.push((snap.into(), data));
        Ok(())
    }

    async fn snap_rm(&self, snap: &str) -> Result<()> {
        self.0.lock().unwrap().snaps.retain(|(n, _)| n != snap);
        Ok(())
    }

    async fn export_diff(
        &self,
        from: Option<&str>,
        snap: &str,
        store: &dyn BackupStore,
        key: &str,
    ) -> Result<(u64, String)> {
        let new = self.at(snap)?;
        let mut old = match from {
            Some(f) => self.at(f)?,
            None => Vec::new(),
        };
        old.resize(new.len(), 0);
        let mut out = b"rbd diff v1\n".to_vec();
        if let Some(f) = from {
            name_record(&mut out, b'f', f);
        }
        name_record(&mut out, b't', snap);
        out.push(b's');
        out.extend_from_slice(&(new.len() as u64).to_le_bytes());
        for (i, block) in new.chunks(BLOCK).enumerate() {
            if block == &old[i * BLOCK..i * BLOCK + block.len()] {
                continue;
            }
            let zero = block.iter().all(|b| *b == 0);
            out.push(if zero { b'z' } else { b'w' });
            out.extend_from_slice(&((i * BLOCK) as u64).to_le_bytes());
            out.extend_from_slice(&(block.len() as u64).to_le_bytes());
            if !zero {
                out.extend_from_slice(block);
            }
        }
        out.push(b'e');
        store
            .put_stream(key, Box::new(std::io::Cursor::new(out)))
            .await
    }

    async fn import_diff(&self, store: &dyn BackupStore, key: &str) -> Result<(u64, String)> {
        let bytes = store.get_bytes(key).await?;
        let mut d = bytes.as_slice();
        assert_eq!(take(&mut d, 12), b"rbd diff v1\n");
        let mut end = None;
        loop {
            match take(&mut d, 1)[0] {
                b'e' => break,
                tag @ (b'f' | b't') => {
                    let n = u32::from_le_bytes(take(&mut d, 4).try_into().unwrap()) as usize;
                    let name = String::from_utf8(take(&mut d, n).to_vec())?;
                    let exists = self.snaps().contains(&name);
                    if tag == b'f' && !exists {
                        anyhow::bail!("start snapshot {name} does not exist");
                    }
                    if tag == b't' {
                        if exists {
                            anyhow::bail!("end snapshot {name} already exists");
                        }
                        end = Some(name);
                    }
                }
                b's' => {
                    let len = take_u64(&mut d) as usize;
                    self.resize(len);
                }
                tag => {
                    let at = take_u64(&mut d) as usize;
                    let len = take_u64(&mut d) as usize;
                    if tag == b'z' {
                        self.write(at, 0, len);
                    } else {
                        let data = take(&mut d, len);
                        self.0.lock().unwrap().data[at..at + len].copy_from_slice(data);
                    }
                }
            }
        }
        if let Some(name) = end {
            self.snap_create(&name).await?;
        }
        Ok((bytes.len() as u64, sha256_hex(&bytes)))
    }
}

#[derive(Default)]
struct FakeStore(Mutex<BTreeMap<String, Vec<u8>>>);

impl FakeStore {
    fn put(&self, key: &str, bytes: Vec<u8>) {
        self.0.lock().unwrap().insert(key.into(), bytes);
    }

    fn len(&self, key: &str) -> usize {
        self.0.lock().unwrap()[key].len()
    }
}

#[async_trait]
impl BackupStore for FakeStore {
    async fn get_bytes(&self, key: &str) -> Result<Vec<u8>> {
        self.0
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .ok_or_else(|| anyhow!("no object {key}"))
    }

    async fn list(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.clone(), v.len() as u64))
            .collect())
    }

    async fn put_stream(
        &self,
        key: &str,
        mut src: Box<dyn AsyncRead + Unpin + Send>,
    ) -> Result<(u64, String)> {
        let mut bytes = Vec::new();
        src.read_to_end(&mut bytes).await?;
        let out = (bytes.len() as u64, sha256_hex(&bytes));
        self.put(key, bytes);
        Ok(out)
    }

    async fn get_stream(
        &self,
        key: &str,
        mut sink: Box<dyn AsyncWrite + Unpin + Send>,
    ) -> Result<(u64, String)> {
        let bytes = self.get_bytes(key).await?;
        sink.write_all(&bytes).await?;
        Ok((bytes.len() as u64, sha256_hex(&bytes)))
    }
}

struct Rig {
    pool: AnyPool,
    source: FakeImage,
    store: FakeStore,
    /// backup id -> (manifest key, manifest checksum)
    manifests: Mutex<HashMap<String, (String, String)>>,
}

async fn rig() -> Rig {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let path = std::env::temp_dir().join(format!(
        "atlas-jobs-chain-{}-{}.db",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_file(&path);
    let url = format!("sqlite://{}?mode=rwc", path.display());
    let pool = atlas_inventory::connect(&url).await.unwrap();
    atlas_inventory::migrate(&pool, &url).await.unwrap();
    sqlx::query("INSERT INTO storage_buckets (id, name) VALUES ($1, $2)")
        .bind("bkt")
        .bind("bkt")
        .execute(&pool)
        .await
        .unwrap();
    Rig {
        pool,
        source: FakeImage::sized(16 * BLOCK),
        store: FakeStore::default(),
        manifests: Mutex::default(),
    }
}

impl Rig {
    /// What the `backup.create` job does around `write_data`. Returns the `data` section.
    async fn backup(&self, id: &str, incremental: Option<usize>) -> Value {
        let key = format!("backups/v/{id}.manifest.json");
        atlas_inventory::backups::insert_backup(
            &self.pool,
            id,
            "t",
            "v",
            None,
            "bkt",
            &key,
            "manifest-v1",
            &json!({}),
        )
        .await
        .unwrap();
        let data = write_data(&self.pool, &self.source, &self.store, id, &key, incremental)
            .await
            .unwrap();
        let bytes = serde_json::to_vec(&json!({ "data": data.clone() })).unwrap();
        let checksum = sha256_hex(&bytes);
        self.store.put(&key, bytes);
        atlas_inventory::backups::set_state(
            &self.pool,
            id,
            "verified",
            Some(&checksum),
            data["format"].as_str(),
        )
        .await
        .unwrap();
        self.manifests
            .lock()
            .unwrap()
            .insert(id.into(), (key, checksum));
        // `created_at` has millisecond resolution and orders the backups.
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        data
    }

    async fn chain(&self, id: &str) -> Result<Vec<Link>> {
        let (key, checksum) = self.manifests.lock().unwrap()[id].clone();
        load_chain(&self.store, &key, &checksum).await
    }

    async fn restore(&self, id: &str) -> Vec<u8> {
        let target = FakeImage::sized(16 * BLOCK);
        let links = self.chain(id).await.unwrap();
        let (_, verified) = apply_chain(&target, &self.store, &links).await.unwrap();
        assert!(verified);
        assert!(target.snaps().is_empty(), "restore snapshots are removed");
        target.data()
    }
}

fn parent_of(data: &Value) -> Option<&str> {
    data["parent"]["backup_id"].as_str()
}

#[tokio::test]
async fn a_chain_restores_byte_exact_at_every_point() {
    let r = rig().await;
    r.source.write(0, 1, 4 * BLOCK);
    r.source.write(8 * BLOCK, 2, BLOCK + 7);
    let full = r.backup("bkp_a", Some(6)).await;
    assert_eq!(full["format"], FULL_FORMAT, "nothing to build on yet");
    let at_a = r.source.data();

    r.source.write(BLOCK, 3, 10); // change
    r.source.write(2 * BLOCK, 0, BLOCK); // discard
    let inc = r.backup("bkp_b", Some(6)).await;
    assert_eq!(inc["format"], INCREMENTAL_FORMAT);
    assert_eq!(parent_of(&inc), Some("bkp_a"));
    let at_b = r.source.data();

    r.source.resize(20 * BLOCK);
    r.source.write(18 * BLOCK, 4, BLOCK);
    r.source.write(BLOCK, 5, 1);
    let inc = r.backup("bkp_c", Some(6)).await;
    assert_eq!(parent_of(&inc), Some("bkp_b"));
    let at_c = r.source.data();

    assert!(
        r.store.len("backups/v/bkp_b.manifest.json.rbd-diff")
            < r.store.len("backups/v/bkp_a.manifest.json.rbd-diff")
    );
    assert_eq!(r.chain("bkp_c").await.unwrap().len(), 3);
    assert_eq!(r.restore("bkp_a").await, at_a);
    assert_eq!(r.restore("bkp_b").await, at_b);
    assert_eq!(r.restore("bkp_c").await, at_c);
}

#[tokio::test]
async fn an_interrupted_restore_resumes() {
    let r = rig().await;
    r.source.write(0, 1, BLOCK);
    r.backup("bkp_a", None).await;
    r.source.write(BLOCK, 2, BLOCK);
    r.backup("bkp_b", Some(6)).await;
    let links = r.chain("bkp_b").await.unwrap();
    let target = FakeImage::sized(16 * BLOCK);
    target
        .import_diff(&r.store, &links[0].data_object)
        .await
        .unwrap();
    apply_chain(&target, &r.store, &links).await.unwrap();
    assert_eq!(target.data(), r.source.data());
}

#[tokio::test]
async fn a_missing_parent_makes_a_full_backup() {
    let r = rig().await;
    r.backup("bkp_a", None).await;

    // The parent's RBD snapshot is gone.
    r.source.snap_rm("atlasbkp-a").await.unwrap();
    r.source.write(0, 1, BLOCK);
    let data = r.backup("bkp_b", Some(6)).await;
    assert_eq!(data["format"], FULL_FORMAT);
    assert_eq!(parent_of(&data), None);

    // The parent's data object is gone.
    r.store
        .0
        .lock()
        .unwrap()
        .remove("backups/v/bkp_b.manifest.json.rbd-diff");
    let data = r.backup("bkp_c", Some(6)).await;
    assert_eq!(data["format"], FULL_FORMAT);
    assert_eq!(r.restore("bkp_c").await, r.source.data());
}

#[tokio::test]
async fn a_chain_is_capped_and_a_full_backup_ignores_it() {
    let r = rig().await;
    r.backup("bkp_a", Some(1)).await;
    assert_eq!(
        r.backup("bkp_b", Some(1)).await["format"],
        INCREMENTAL_FORMAT
    );
    assert_eq!(r.backup("bkp_c", Some(1)).await["format"], FULL_FORMAT);
    assert_eq!(r.backup("bkp_d", None).await["format"], FULL_FORMAT);
}

#[tokio::test]
async fn a_broken_chain_is_not_restored() {
    let r = rig().await;
    r.backup("bkp_a", None).await;
    r.source.write(0, 1, BLOCK);
    r.backup("bkp_b", Some(6)).await;

    // Same size, different bytes.
    let key = "backups/v/bkp_b.manifest.json.rbd-diff";
    let mut bytes = r.store.get_bytes(key).await.unwrap();
    let last_data_byte = bytes.len() - 2;
    bytes[last_data_byte] ^= 0xff;
    r.store.put(key, bytes);
    let links = r.chain("bkp_b").await.unwrap();
    let target = FakeImage::sized(16 * BLOCK);
    for _ in 0..2 {
        let err = apply_chain(&target, &r.store, &links).await.unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err}");
    }

    r.store
        .0
        .lock()
        .unwrap()
        .remove("backups/v/bkp_a.manifest.json");
    assert!(r.chain("bkp_b").await.is_err());
}

#[tokio::test]
async fn a_parent_cannot_be_deleted_from_under_a_child() {
    let r = rig().await;
    r.backup("bkp_a", None).await;
    r.backup("bkp_b", Some(6)).await;
    use atlas_inventory::backups::{claim_delete, claim_parent, delete_backup_row};
    assert!(!claim_delete(&r.pool, "bkp_a").await.unwrap());
    assert!(claim_delete(&r.pool, "bkp_b").await.unwrap());
    // One being deleted is no parent.
    assert!(!claim_parent(&r.pool, "bkp_a", "bkp_b").await.unwrap());
    delete_backup_row(&r.pool, "bkp_b").await.unwrap();
    assert!(claim_delete(&r.pool, "bkp_a").await.unwrap());
}
