// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! RBD data backups as chains (`docs/CHANGED_BLOCKS.md`): a full `rbd export-diff`, then
//! incrementals taken with `--from-snap`. Each manifest names its parent manifest and that
//! manifest's checksum, so a restore needs only the bucket to find and verify the whole chain.
//!
//! The RBD image and the object store are traits so the chain logic runs against fakes.

use std::collections::HashSet;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde_json::{json, Value};
use sqlx::AnyPool;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};

use crate::dispatch::sha256_hex;

pub(crate) const FULL_FORMAT: &str = "rbd-export-diff";
pub(crate) const INCREMENTAL_FORMAT: &str = "rbd-export-diff-incremental";
/// Upper bound on a chain read from the bucket, whatever the configured limit was when written.
const MAX_CHAIN: usize = 1024;
const PART_SIZE: usize = 16 * 1024 * 1024;

/// Incrementals allowed on one full backup before the next is full again
/// (`ATLAS_BACKUP_MAX_INCREMENTALS`, default 6). Retention cannot shorten a chain that is still
/// being extended, so this also bounds how long old data is held.
pub(crate) fn max_incrementals() -> usize {
    std::env::var("ATLAS_BACKUP_MAX_INCREMENTALS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(6)
}

/// One RBD image. Stream methods return `(bytes, sha256_hex)` of the diff.
#[async_trait]
pub(crate) trait RbdImage: Send + Sync {
    /// `pool/image`.
    fn spec(&self) -> String;
    /// Snapshot names, oldest first.
    async fn snap_list(&self) -> Result<Vec<String>>;
    async fn snap_create(&self, snap: &str) -> Result<()>;
    async fn snap_rm(&self, snap: &str) -> Result<()>;
    /// `rbd export-diff [--from-snap from] image@snap` into the object `key`.
    async fn export_diff(
        &self,
        from: Option<&str>,
        snap: &str,
        store: &dyn BackupStore,
        key: &str,
    ) -> Result<(u64, String)>;
    /// `rbd import-diff` of the object `key`.
    async fn import_diff(&self, store: &dyn BackupStore, key: &str) -> Result<(u64, String)>;
}

#[async_trait]
pub(crate) trait BackupStore: Send + Sync {
    async fn get_bytes(&self, key: &str) -> Result<Vec<u8>>;
    async fn list(&self, prefix: &str) -> Result<Vec<(String, u64)>>;
    async fn put_stream(
        &self,
        key: &str,
        src: Box<dyn AsyncRead + Unpin + Send>,
    ) -> Result<(u64, String)>;
    async fn get_stream(
        &self,
        key: &str,
        sink: Box<dyn AsyncWrite + Unpin + Send>,
    ) -> Result<(u64, String)>;
}

#[async_trait]
impl BackupStore for atlas_driver_rgw::S3Target {
    async fn get_bytes(&self, key: &str) -> Result<Vec<u8>> {
        self.get_object(key).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<(String, u64)>> {
        self.list_objects(Some(prefix)).await
    }

    async fn put_stream(
        &self,
        key: &str,
        src: Box<dyn AsyncRead + Unpin + Send>,
    ) -> Result<(u64, String)> {
        // Streams straight into a multipart upload, with no in-memory cap.
        self.put_multipart_streaming(key, PART_SIZE, src).await
    }

    async fn get_stream(
        &self,
        key: &str,
        sink: Box<dyn AsyncWrite + Unpin + Send>,
    ) -> Result<(u64, String)> {
        self.get_object_streaming(key, sink).await
    }
}

/// A real image, through the `rbd` CLI.
pub(crate) struct CephImage {
    pub pool: String,
    pub image: String,
}

async fn finish(mut child: tokio::process::Child, what: &str) -> Result<()> {
    let status = child
        .wait()
        .await
        .with_context(|| format!("wait for {what}"))?;
    if !status.success() {
        let mut err = String::new();
        if let Some(mut se) = child.stderr.take() {
            let _ = se.read_to_string(&mut err).await;
        }
        anyhow::bail!("{what}: {}", err.trim());
    }
    Ok(())
}

#[async_trait]
impl RbdImage for CephImage {
    fn spec(&self) -> String {
        format!("{}/{}", self.pool, self.image)
    }

    async fn snap_list(&self) -> Result<Vec<String>> {
        Ok(atlas_driver_ceph::rbd_snap_list(&self.pool, &self.image).await?)
    }

    async fn snap_create(&self, snap: &str) -> Result<()> {
        Ok(atlas_driver_ceph::rbd_snap_create(&self.pool, &self.image, snap).await?)
    }

    async fn snap_rm(&self, snap: &str) -> Result<()> {
        Ok(atlas_driver_ceph::rbd_snap_rm(&self.pool, &self.image, snap).await?)
    }

    async fn export_diff(
        &self,
        from: Option<&str>,
        snap: &str,
        store: &dyn BackupStore,
        key: &str,
    ) -> Result<(u64, String)> {
        let mut child =
            atlas_driver_ceph::rbd_export_diff_from_child(&self.pool, &self.image, from, snap)
                .map_err(|e| anyhow!("{e}"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("rbd export-diff: no stdout"))?;
        let uploaded = match store.put_stream(key, Box::new(stdout)).await {
            Ok(v) => v,
            Err(e) => {
                let _ = child.kill().await;
                return Err(e.context(format!("stream backup data {key}")));
            }
        };
        finish(child, &format!("rbd export-diff {}@{snap}", self.spec())).await?;
        Ok(uploaded)
    }

    async fn import_diff(&self, store: &dyn BackupStore, key: &str) -> Result<(u64, String)> {
        let mut child = atlas_driver_ceph::rbd_import_diff_child(&self.pool, &self.image)
            .map_err(|e| anyhow!("{e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("rbd import-diff: no stdin"))?;
        // `stdin` is moved into get_stream and dropped there, closing the pipe.
        let downloaded = match store.get_stream(key, Box::new(stdin)).await {
            Ok(v) => v,
            Err(e) => {
                let _ = child.kill().await;
                return Err(e.context(format!("stream backup data {key}")));
            }
        };
        finish(child, &format!("rbd import-diff into {}", self.spec())).await?;
        Ok(downloaded)
    }
}

/// One backup of a chain, as its manifest describes it.
#[derive(Debug)]
pub(crate) struct Link {
    pub data_object: String,
    pub data_checksum: String,
    pub data_bytes: Option<u64>,
    /// The RBD snapshot the diff ends at; `import-diff` creates it on the target.
    pub snapshot: String,
    /// `pool/image` the diff was taken from.
    pub source: String,
}

impl Link {
    pub(crate) fn from_manifest(manifest: &Value) -> Result<Self> {
        let text = |p: &str| {
            manifest
                .pointer(p)
                .and_then(Value::as_str)
                .unwrap_or_default()
        };
        let data_object = text("/data/data_object");
        if data_object.is_empty() {
            anyhow::bail!("manifest has no data object");
        }
        // `rbd` is `pool/image@snap`, in every manifest with data.
        let (source, snapshot) = text("/data/rbd")
            .split_once('@')
            .unwrap_or((text("/data/rbd"), ""));
        Ok(Self {
            data_object: data_object.into(),
            data_checksum: text("/data/data_checksum").into(),
            data_bytes: manifest.pointer("/data/data_bytes").and_then(Value::as_u64),
            snapshot: snapshot.into(),
            source: source.into(),
        })
    }
}

/// Follow the manifests from `manifest_key` back to the full backup, checking each manifest
/// against the checksum recorded for it and that every data object is still there. Oldest first.
pub(crate) async fn load_chain(
    store: &dyn BackupStore,
    manifest_key: &str,
    checksum: &str,
) -> Result<Vec<Link>> {
    let mut links = Vec::new();
    let mut seen = HashSet::new();
    let (mut key, mut expected) = (manifest_key.to_string(), checksum.to_string());
    loop {
        if !seen.insert(key.clone()) || links.len() >= MAX_CHAIN {
            anyhow::bail!("backup chain loops or is longer than {MAX_CHAIN} at {key}");
        }
        let bytes = store
            .get_bytes(&key)
            .await
            .with_context(|| format!("read backup manifest {key}"))?;
        if sha256_hex(&bytes) != expected {
            anyhow::bail!("backup manifest {key} does not match its checksum");
        }
        let manifest: Value = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse backup manifest {key}"))?;
        let link =
            Link::from_manifest(&manifest).with_context(|| format!("backup manifest {key}"))?;
        if link.snapshot.is_empty() {
            anyhow::bail!("backup manifest {key} names no RBD snapshot");
        }
        links.push(link);
        let parent = &manifest["data"]["parent"];
        if parent.is_null() {
            break;
        }
        match (
            parent["manifest_key"].as_str(),
            parent["manifest_checksum"].as_str(),
        ) {
            (Some(k), Some(c)) => (key, expected) = (k.to_string(), c.to_string()),
            _ => anyhow::bail!("backup manifest {key} has an unreadable parent"),
        }
    }
    for link in &links {
        let found = store
            .list(&link.data_object)
            .await?
            .into_iter()
            .find(|(k, _)| *k == link.data_object);
        match found {
            Some((_, size)) if link.data_bytes.is_none_or(|b| b == size) => {}
            _ => anyhow::bail!(
                "backup data {} is missing or has the wrong size",
                link.data_object
            ),
        }
    }
    links.reverse();
    Ok(links)
}

/// Apply a chain (oldest first) to `target`, returning `(bytes imported, checksums matched)`.
///
/// A retry resumes after the newest link already applied, which `import-diff` marks with its
/// snapshot. In a chain a checksum mismatch fails the restore; a lone full backup only reports it.
pub(crate) async fn apply_chain(
    target: &dyn RbdImage,
    store: &dyn BackupStore,
    links: &[Link],
) -> Result<(u64, bool)> {
    let present = target.snap_list().await?;
    let done = links
        .iter()
        .rposition(|l| present.contains(&l.snapshot))
        .map_or(0, |i| i + 1);
    let (mut bytes, mut verified) = (0, true);
    for link in &links[done..] {
        let (n, checksum) = target.import_diff(store, &link.data_object).await?;
        bytes += n;
        if checksum != link.data_checksum {
            if links.len() > 1 {
                // Without this a retry would take the bad link as applied.
                target.snap_rm(&link.snapshot).await?;
                anyhow::bail!("backup data {} checksum mismatch", link.data_object);
            }
            verified = false;
        }
    }
    // The snapshots only carried the chain; left behind they would block deleting the volume.
    for link in links.iter().filter(|l| !l.snapshot.is_empty()) {
        if let Err(e) = target.snap_rm(&link.snapshot).await {
            tracing::warn!("remove restore snapshot {}: {e:#}", link.snapshot);
        }
    }
    Ok((bytes, verified))
}

struct Parent {
    id: String,
    manifest_key: String,
    checksum: String,
    snapshot: String,
}

/// The newest verified data backup of the same volume in the same bucket, if an incremental can
/// still be built on it. `Err` says why not.
async fn find_parent(
    pool: &AnyPool,
    source: &dyn RbdImage,
    store: &dyn BackupStore,
    backup_id: &str,
    snap: &str,
    max_incrementals: usize,
) -> Result<Parent> {
    let me = atlas_inventory::backups::get_backup(pool, backup_id)
        .await?
        .ok_or_else(|| anyhow!("backup {backup_id} has no record"))?;
    let parent = atlas_inventory::backups::list_backups(pool, Some(&me.volume_id))
        .await?
        .into_iter()
        .find(|b| {
            b.id != me.id
                && b.bucket_id == me.bucket_id
                && b.state == "verified"
                && (b.format == FULL_FORMAT || b.format == INCREMENTAL_FORMAT)
        })
        .ok_or_else(|| anyhow!("no earlier data backup"))?;
    let checksum = parent
        .checksum
        .ok_or_else(|| anyhow!("backup {} has no checksum", parent.id))?;
    let chain = load_chain(store, &parent.object_key, &checksum).await?;
    if chain.len() > max_incrementals {
        anyhow::bail!("the chain already has {} incrementals", chain.len() - 1);
    }
    let head = chain.last().ok_or_else(|| anyhow!("empty chain"))?;
    if head.source != source.spec() {
        anyhow::bail!("backup {} was taken from {}", parent.id, head.source);
    }
    let snaps = source.snap_list().await?;
    let at = |name: &str| snaps.iter().position(|s| s == name);
    match (at(&head.snapshot), at(snap)) {
        (Some(from), Some(to)) if from < to => {}
        _ => anyhow::bail!("parent snapshot {} is gone", head.snapshot),
    }
    Ok(Parent {
        id: parent.id,
        manifest_key: parent.object_key,
        checksum,
        snapshot: head.snapshot.clone(),
    })
}

/// Snapshot `source` and upload the backup's data object, returning the manifest's `data` section.
///
/// `incremental` is the chain limit for an incremental backup, `None` for a full one. Anything
/// wrong with the parent makes a full backup instead of failing.
pub(crate) async fn write_data(
    pool: &AnyPool,
    source: &dyn RbdImage,
    store: &dyn BackupStore,
    backup_id: &str,
    object_key: &str,
    incremental: Option<usize>,
) -> Result<Value> {
    let snap = format!("atlasbkp-{}", &backup_id[4..]);
    // Idempotent retry: a prior attempt may have made the snapshot, and `rbd snap create` errors on
    // a name that already exists.
    let existing = source.snap_list().await.unwrap_or_default();
    if !existing.contains(&snap) {
        source
            .snap_create(&snap)
            .await
            .with_context(|| format!("rbd snap {}@{snap}", source.spec()))?;
    }
    atlas_inventory::backups::release_parent(pool, backup_id).await?;
    let mut parent = None;
    if let Some(max) = incremental {
        match find_parent(pool, source, store, backup_id, &snap, max).await {
            // The claim keeps retention off the parent from here on.
            Ok(p) => {
                if atlas_inventory::backups::claim_parent(pool, backup_id, &p.id).await? {
                    parent = Some(p);
                }
            }
            Err(e) => tracing::info!("backup {backup_id}: taking a full backup: {e:#}"),
        }
    }
    let data_key = format!("{object_key}.rbd-diff");
    let from = parent.as_ref().map(|p| p.snapshot.as_str());
    let (data_bytes, data_checksum) = match source.export_diff(from, &snap, store, &data_key).await
    {
        Ok(v) => v,
        Err(e) => {
            atlas_inventory::backups::release_parent(pool, backup_id).await?;
            return Err(e);
        }
    };
    let mut data = json!({
        "data_object": data_key, "data_bytes": data_bytes, "data_checksum": data_checksum,
        "format": if parent.is_some() { INCREMENTAL_FORMAT } else { FULL_FORMAT },
        "rbd": format!("{}@{snap}", source.spec()),
    });
    if let Some(p) = parent {
        data["parent"] = json!({
            "backup_id": p.id, "manifest_key": p.manifest_key,
            "manifest_checksum": p.checksum, "snapshot": p.snapshot,
        });
    }
    Ok(data)
}

#[cfg(test)]
#[path = "backup_chain_tests.rs"]
mod tests;
