// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Rebuild backup records from a bucket, for when the database that catalogued them is lost.
//!
//! Each data backup is a manifest at `backups/<volume>/<backup>.manifest.json` next to its
//! `.rbd-diff` data object. Everything read here is untrusted: a manifest is accepted only when its
//! names agree with its key, its data object is there, and (for an incremental) its parent is
//! accepted and matches the recorded checksum. Only the validated fields are kept, and a record that
//! already exists is never changed.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use anyhow::{anyhow, bail, Result};
use async_trait::async_trait;
use atlas_api_types::{BackupRecord, StorageBucket};
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::AnyPool;

use crate::backup_chain::{FULL_FORMAT, INCREMENTAL_FORMAT};
use crate::dispatch::sha256_hex;

const PREFIX: &str = "backups/";
const MANIFEST_SUFFIX: &str = ".manifest.json";
/// A manifest Atlas writes is well under this.
const MAX_MANIFEST: usize = 64 * 1024;
const MAX_OBJECTS: usize = 100_000;
/// Enough of an `rbd diff` to reach its size record.
const DIFF_HEADER: usize = 4096;

/// A backup an import recorded (or, in a dry run, would record).
#[derive(Debug, Clone, Serialize)]
pub struct ImportedBackup {
    pub backup_id: String,
    pub volume_id: String,
    pub tenant_id: String,
    pub format: String,
    pub created_at: String,
    /// `None` when neither the data nor the manifest says; a restore then needs `size_bytes`.
    pub size_bytes: Option<i64>,
    /// `namespace/name` of the source PVC, as the manifest names it.
    pub pvc: Option<String>,
    pub parent_id: Option<String>,
}

/// A manifest that was not imported.
#[derive(Debug, Clone, Serialize)]
pub struct SkippedObject {
    pub key: String,
    pub reason: String,
}

#[derive(Debug, Default, Serialize)]
pub struct ImportReport {
    pub bucket_id: String,
    pub dry_run: bool,
    pub imported: Vec<ImportedBackup>,
    pub already_present: Vec<String>,
    pub skipped: Vec<SkippedObject>,
    /// The bucket holds more objects than one import reads.
    pub truncated: bool,
}

#[async_trait]
trait ImportSource: Send + Sync {
    /// Up to `max` objects under [`PREFIX`], and whether there were more.
    async fn list_backups(&self, max: usize) -> Result<(Vec<(String, u64)>, bool)>;
    /// At most the first `max` bytes of an object.
    async fn read_prefix(&self, key: &str, max: usize) -> Result<Vec<u8>>;
}

#[async_trait]
impl ImportSource for atlas_driver_rgw::S3Target {
    async fn list_backups(&self, max: usize) -> Result<(Vec<(String, u64)>, bool)> {
        let (objects, more) = self.list_objects_meta(Some(PREFIX), max).await?;
        Ok((objects.into_iter().map(|o| (o.key, o.size)).collect(), more))
    }

    async fn read_prefix(&self, key: &str, max: usize) -> Result<Vec<u8>> {
        self.get_object_prefix(key, max).await
    }
}

/// Record the data backups found in `bucket`, reached through `s3`.
pub async fn import_backups(
    pool: &AnyPool,
    s3: &atlas_driver_rgw::S3Target,
    bucket: &StorageBucket,
    dry_run: bool,
) -> Result<ImportReport> {
    import_from(pool, s3, bucket, dry_run).await
}

/// One manifest that passed the checks that need only the bucket.
struct Candidate {
    key: String,
    backup_id: String,
    volume_id: String,
    tenant: Option<String>,
    created_at: String,
    checksum: String,
    size_bytes: Option<i64>,
    pvc: Option<String>,
    volume_name: Option<String>,
    storage_class: Option<String>,
    /// `pool/image` the diff was taken from.
    source: String,
    data: Value,
    /// Manifest key and checksum of the backup an incremental builds on.
    parent: Option<(String, String)>,
}

/// An accepted backup that an incremental may build on.
struct Usable {
    backup_id: String,
    checksum: String,
    volume_id: String,
    tenant: String,
    source: String,
}

fn id_chars(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

fn name_chars(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 253
        && s.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '.'))
        && s.starts_with(|c: char| c.is_ascii_alphanumeric())
}

fn is_sha256(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// `(volume id, backup id)` of a manifest key laid out as Atlas writes it.
fn parse_key(key: &str) -> Option<(&str, &str)> {
    let (volume, file) = key.strip_prefix(PREFIX)?.split_once('/')?;
    let backup = file.strip_suffix(MANIFEST_SUFFIX)?;
    let suffix = backup.strip_prefix("bkp_")?;
    (id_chars(volume) && id_chars(suffix)).then_some((volume, backup))
}

/// The image size an `rbd diff v1` stream records ahead of its data.
fn diff_image_size(head: &[u8]) -> Option<u64> {
    let mut rest = head.strip_prefix(b"rbd diff v1\n")?;
    loop {
        let (tag, tail) = rest.split_first()?;
        match tag {
            // From and to snapshot names.
            b'f' | b't' => {
                let len = u32::from_le_bytes(tail.get(..4)?.try_into().ok()?) as usize;
                rest = tail.get(len.checked_add(4)?..)?;
            }
            b's' => return Some(u64::from_le_bytes(tail.get(..8)?.try_into().ok()?)),
            _ => return None,
        }
    }
}

/// The manifest's creation time in the database's format, never later than now: retention orders by
/// it, so a future date would let a planted record outlast real backups.
fn created_at(text: &str) -> Option<String> {
    let at = chrono::DateTime::parse_from_rfc3339(text)
        .ok()?
        .with_timezone(&chrono::Utc)
        .min(chrono::Utc::now());
    Some(at.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

async fn read_candidate(
    source: &dyn ImportSource,
    sizes: &BTreeMap<String, u64>,
    key: &str,
) -> Result<Candidate> {
    let (volume_id, backup_id) =
        parse_key(key).ok_or_else(|| anyhow!("not a backup manifest key"))?;
    let too_big = || anyhow!("manifest is larger than {MAX_MANIFEST} bytes");
    if sizes.get(key).is_some_and(|n| *n > MAX_MANIFEST as u64) {
        return Err(too_big());
    }
    let bytes = source.read_prefix(key, MAX_MANIFEST + 1).await?;
    if bytes.len() > MAX_MANIFEST {
        return Err(too_big());
    }
    let m: Value = serde_json::from_slice(&bytes).map_err(|_| anyhow!("manifest is not JSON"))?;
    if m["backup_id"].as_str() != Some(backup_id)
        || m["source_volume"].as_str() != Some(volume_id)
        || m["object_key"].as_str() != Some(key)
    {
        bail!("manifest does not describe the object it is stored as");
    }
    if m["data"].is_null() {
        bail!("manifest-only backup: it holds no volume data");
    }
    let data_key = format!("{key}.rbd-diff");
    if m["data"]["data_object"].as_str() != Some(data_key.as_str()) {
        bail!("manifest names a data object other than its own");
    }
    let data_checksum = m["data"]["data_checksum"]
        .as_str()
        .filter(|c| is_sha256(c))
        .ok_or_else(|| anyhow!("manifest has no data checksum"))?;
    let stored = *sizes
        .get(&data_key)
        .ok_or_else(|| anyhow!("data object is missing"))?;
    let data_bytes = m["data"]["data_bytes"].as_u64();
    if data_bytes.is_some_and(|n| n != stored) {
        bail!("data object has the wrong size");
    }
    let snapshot = format!("atlasbkp-{}", &backup_id[4..]);
    let rbd = m["data"]["rbd"].as_str().unwrap_or_default();
    let image = match rbd.split_once('@') {
        Some((image, snap)) if snap == snapshot && !image.is_empty() => image,
        _ => bail!("manifest does not name this backup's RBD snapshot"),
    };
    let parent = &m["data"]["parent"];
    let parent = if parent.is_null() {
        None
    } else {
        match (
            parent["manifest_key"].as_str(),
            parent["manifest_checksum"].as_str(),
        ) {
            (Some(k), Some(c)) if parse_key(k).is_some() && is_sha256(c) => {
                Some((k.to_string(), c.to_string()))
            }
            _ => bail!("manifest has an unreadable parent"),
        }
    };
    let created = m["created_at"]
        .as_str()
        .and_then(created_at)
        .ok_or_else(|| anyhow!("manifest has no creation time"))?;

    // The data says how large the image was; the manifest is the fallback.
    let head = source.read_prefix(&data_key, DIFF_HEADER).await?;
    let size_bytes = diff_image_size(&head)
        .and_then(|n| i64::try_from(n).ok())
        .or_else(|| m["volume"]["size_bytes"].as_i64())
        .filter(|n| *n > 0);
    let pvc = m["pvc"]
        .as_str()
        .filter(|p| {
            p.split_once('/')
                .is_some_and(|(ns, name)| name_chars(ns) && name_chars(name))
        })
        .map(str::to_string);
    let named = |v: &Value| v.as_str().filter(|s| name_chars(s)).map(str::to_string);

    let mut data = json!({
        "data_object": data_key, "data_bytes": stored, "data_checksum": data_checksum,
        "rbd": rbd,
    });
    if let Some((k, c)) = &parent {
        data["parent"] = json!({ "manifest_key": k, "manifest_checksum": c });
    }
    Ok(Candidate {
        key: key.to_string(),
        backup_id: backup_id.to_string(),
        volume_id: volume_id.to_string(),
        tenant: m["tenant_id"]
            .as_str()
            .filter(|t| id_chars(t))
            .map(str::to_string),
        created_at: created,
        checksum: sha256_hex(&bytes),
        size_bytes,
        pvc,
        volume_name: named(&m["volume"]["name"]),
        storage_class: named(&m["volume"]["storage_class"]),
        source: image.to_string(),
        data,
        parent,
    })
}

/// The tenant an imported record belongs to. A tenant's own target only yields that tenant's
/// backups, and nothing is attached to a volume another tenant owns.
async fn tenant_for(pool: &AnyPool, bucket: &StorageBucket, c: &Candidate) -> Result<String> {
    let global = bucket.tenant_id == "global";
    if !global && c.tenant.as_ref().is_some_and(|t| *t != bucket.tenant_id) {
        bail!("backup belongs to a tenant other than the target's");
    }
    let tenant = match &c.tenant {
        Some(t) if global => t.clone(),
        _ => bucket.tenant_id.clone(),
    };
    if atlas_inventory::get_volume(pool, &c.volume_id)
        .await?
        .is_some()
    {
        let owner = atlas_inventory::volume_tenant(pool, &c.volume_id).await?;
        if owner != tenant {
            // Backups made before manifests named a tenant follow the volume.
            if global && c.tenant.is_none() {
                return Ok(owner);
            }
            bail!("volume {} belongs to another tenant", c.volume_id);
        }
    }
    Ok(tenant)
}

async fn import_from(
    pool: &AnyPool,
    source: &dyn ImportSource,
    bucket: &StorageBucket,
    dry_run: bool,
) -> Result<ImportReport> {
    let (objects, truncated) = source.list_backups(MAX_OBJECTS).await?;
    let sizes: BTreeMap<String, u64> = objects.into_iter().collect();
    let mut report = ImportReport {
        bucket_id: bucket.id.clone(),
        dry_run,
        truncated,
        ..Default::default()
    };
    let skip = |report: &mut ImportReport, key: &str, reason: String| {
        report.skipped.push(SkippedObject {
            key: key.to_string(),
            reason,
        })
    };

    let mut candidates = Vec::new();
    for key in sizes.keys().filter(|k| k.ends_with(MANIFEST_SUFFIX)) {
        match read_candidate(source, &sizes, key).await {
            Ok(c) => candidates.push(c),
            Err(e) => skip(&mut report, key, format!("{e:#}")),
        }
    }

    // Parents before the incrementals that build on them.
    let mut children: HashMap<&str, Vec<usize>> = HashMap::new();
    let mut queue = VecDeque::new();
    for (i, c) in candidates.iter().enumerate() {
        match &c.parent {
            Some((key, _)) => children.entry(key.as_str()).or_default().push(i),
            None => queue.push_back(i),
        }
    }
    let mut visited = vec![false; candidates.len()];
    let mut usable: HashMap<&str, Usable> = HashMap::new();
    let mut ids = HashSet::new();
    while let Some(i) = queue.pop_front() {
        let c = &candidates[i];
        visited[i] = true;
        if !ids.insert(c.backup_id.as_str()) {
            skip(&mut report, &c.key, "backup id appears twice".into());
            continue;
        }
        let accepted = if let Some(existing) =
            atlas_inventory::backups::get_backup(pool, &c.backup_id).await?
        {
            if existing.bucket_id != bucket.id || existing.object_key != c.key {
                skip(
                    &mut report,
                    &c.key,
                    "backup id belongs to another record".into(),
                );
                continue;
            }
            report.already_present.push(c.backup_id.clone());
            // Nothing new may build on a record the bucket no longer agrees with.
            if existing.checksum.as_deref() != Some(c.checksum.as_str())
                || existing.state == "deleting"
            {
                continue;
            }
            Usable {
                backup_id: existing.id,
                checksum: c.checksum.clone(),
                volume_id: existing.volume_id,
                tenant: existing.tenant_id,
                source: c.source.clone(),
            }
        } else {
            let tenant = match tenant_for(pool, bucket, c).await {
                Ok(t) => t,
                Err(e) => {
                    skip(&mut report, &c.key, format!("{e:#}"));
                    continue;
                }
            };
            let parent = match &c.parent {
                None => None,
                Some((key, checksum)) => match usable.get(key.as_str()) {
                    Some(p)
                        if p.checksum == *checksum
                            && p.volume_id == c.volume_id
                            && p.tenant == tenant
                            && p.source == c.source =>
                    {
                        Some(p.backup_id.clone())
                    }
                    _ => {
                        skip(
                            &mut report,
                            &c.key,
                            "it does not match the backup it builds on".into(),
                        );
                        continue;
                    }
                },
            };
            let format = if parent.is_some() {
                INCREMENTAL_FORMAT
            } else {
                FULL_FORMAT
            };
            let record = BackupRecord {
                id: c.backup_id.clone(),
                tenant_id: tenant.clone(),
                volume_id: c.volume_id.clone(),
                snapshot_id: None,
                bucket_id: bucket.id.clone(),
                object_key: c.key.clone(),
                format: format.into(),
                checksum: Some(c.checksum.clone()),
                // Not "verified": the data has not been read, and no new incremental builds on it.
                state: "completed".into(),
                created_at: Some(c.created_at.clone()),
                parent_id: parent.clone(),
            };
            let manifest = json!({
                "imported": true,
                "backup_id": c.backup_id, "source_volume": c.volume_id, "tenant_id": tenant,
                "object_key": c.key, "pvc": c.pvc, "format": format,
                "created_at": c.created_at,
                "volume": {
                    "name": c.volume_name, "size_bytes": c.size_bytes,
                    "storage_class": c.storage_class,
                },
                "data": c.data,
            });
            if !dry_run
                && !atlas_inventory::backups::insert_imported(pool, &record, &manifest).await?
            {
                // Another import got there first.
                report.already_present.push(c.backup_id.clone());
            } else {
                report.imported.push(ImportedBackup {
                    backup_id: c.backup_id.clone(),
                    volume_id: c.volume_id.clone(),
                    tenant_id: tenant.clone(),
                    format: format.into(),
                    created_at: c.created_at.clone(),
                    size_bytes: c.size_bytes,
                    pvc: c.pvc.clone(),
                    parent_id: parent,
                });
            }
            Usable {
                backup_id: c.backup_id.clone(),
                checksum: c.checksum.clone(),
                volume_id: c.volume_id.clone(),
                tenant,
                source: c.source.clone(),
            }
        };
        usable.insert(c.key.as_str(), accepted);
        if let Some(next) = children.get(c.key.as_str()) {
            queue.extend(next.iter().copied());
        }
    }
    for (c, _) in candidates.iter().zip(visited).filter(|(_, seen)| !seen) {
        skip(
            &mut report,
            &c.key,
            "the backup it builds on is missing or cannot be imported".into(),
        );
    }
    Ok(report)
}

#[cfg(test)]
#[path = "catalog_import_tests.rs"]
mod tests;
