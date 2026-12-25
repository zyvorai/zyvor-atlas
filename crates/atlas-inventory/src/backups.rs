// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Backup records + manifests (PDF §16.2, §11 storage_backups).

use anyhow::Result;
use atlas_api_types::BackupRecord;
use sqlx::{AnyPool, Row};
use std::collections::{HashMap, HashSet};

#[allow(clippy::too_many_arguments)]
pub async fn insert_backup(
    pool: &AnyPool,
    id: &str,
    tenant_id: &str,
    volume_id: &str,
    snapshot_id: Option<&str>,
    bucket_id: &str,
    object_key: &str,
    format: &str,
    manifest: &serde_json::Value,
) -> Result<()> {
    sqlx::query(
        "INSERT INTO storage_backups (id, tenant_id, volume_id, snapshot_id, bucket_id, object_key, format, state, manifest)
         VALUES ($1, $2, $3, $4, $5, $6, $7, 'pending', $8)",
    )
    .bind(id)
    .bind(tenant_id)
    .bind(volume_id)
    .bind(snapshot_id)
    .bind(bucket_id)
    .bind(object_key)
    .bind(format)
    .bind(manifest.to_string())
    .execute(pool)
    .await?;
    Ok(())
}

/// Record a backup found in a bucket, under its own id and creation time. A record that already
/// has the id is left exactly as it is; returns whether a row was added.
pub async fn insert_imported(
    pool: &AnyPool,
    backup: &BackupRecord,
    manifest: &serde_json::Value,
) -> Result<bool> {
    let done = sqlx::query(
        "INSERT INTO storage_backups
            (id, tenant_id, volume_id, bucket_id, object_key, format, checksum, state, manifest, created_at, parent_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
         ON CONFLICT (id) DO NOTHING",
    )
    .bind(&backup.id)
    .bind(&backup.tenant_id)
    .bind(&backup.volume_id)
    .bind(&backup.bucket_id)
    .bind(&backup.object_key)
    .bind(&backup.format)
    .bind(backup.checksum.as_deref())
    .bind(&backup.state)
    .bind(manifest.to_string())
    .bind(backup.created_at.as_deref())
    .bind(backup.parent_id.as_deref())
    .execute(pool)
    .await?;
    Ok(done.rows_affected() > 0)
}

/// The manifest recorded with a backup: where its volume was and how large it is.
pub async fn get_manifest(pool: &AnyPool, id: &str) -> Result<Option<serde_json::Value>> {
    let text: Option<String> =
        sqlx::query_scalar("SELECT manifest FROM storage_backups WHERE id=$1")
            .bind(id)
            .fetch_optional(pool)
            .await?;
    Ok(text.and_then(|t| serde_json::from_str(&t).ok()))
}

pub async fn set_manifest(pool: &AnyPool, id: &str, manifest: &serde_json::Value) -> Result<()> {
    sqlx::query("UPDATE storage_backups SET manifest=$1 WHERE id=$2")
        .bind(manifest.to_string())
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn set_state(
    pool: &AnyPool,
    id: &str,
    state: &str,
    checksum: Option<&str>,
    format: Option<&str>,
) -> Result<()> {
    sqlx::query(
        "UPDATE storage_backups SET state=$1, checksum=COALESCE($2, checksum), format=COALESCE($3, format) WHERE id=$4",
    )
    .bind(state)
    .bind(checksum)
    .bind(format)
    .bind(id)
    .execute(pool)
    .await?;
    Ok(())
}

pub async fn delete_backup_row(pool: &AnyPool, id: &str) -> Result<()> {
    sqlx::query("DELETE FROM storage_backups WHERE id=$1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

/// Count backups referencing a bucket (blocks bucket deletion while non-empty).
pub async fn count_for_bucket(pool: &AnyPool, bucket_id: &str) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT COUNT(*) FROM storage_backups WHERE bucket_id=$1")
            .bind(bucket_id)
            .fetch_one(pool)
            .await?,
    )
}

pub async fn get_backup(pool: &AnyPool, id: &str) -> Result<Option<BackupRecord>> {
    let row = sqlx::query(select("WHERE id = $1"))
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row.map(row_to_backup))
}

pub async fn list_backups(pool: &AnyPool, volume_id: Option<&str>) -> Result<Vec<BackupRecord>> {
    let rows = match volume_id {
        Some(v) => {
            sqlx::query(select("WHERE volume_id = $1 ORDER BY created_at DESC"))
                .bind(v)
                .fetch_all(pool)
                .await?
        }
        None => {
            sqlx::query(select("ORDER BY created_at DESC"))
                .fetch_all(pool)
                .await?
        }
    };
    Ok(rows.into_iter().map(row_to_backup).collect())
}

/// Backups whose source volume no longer exists — orphans. `storage_backups.volume_id` has no FK
/// (unlike snapshots, which cascade), so deleting a volume leaves its backups dangling in the
/// catalog. Day-2 hygiene surfaces these so an operator can reclaim them.
pub async fn list_orphans(pool: &AnyPool) -> Result<Vec<BackupRecord>> {
    let rows = sqlx::query(select(
        "WHERE NOT EXISTS (SELECT 1 FROM storage_volumes v WHERE v.id = storage_backups.volume_id) \
         ORDER BY created_at DESC",
    ))
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(row_to_backup).collect())
}

/// Record `parent` as the backup the incremental `child` builds on. `false` if the parent is no
/// longer a verified backup (deleted or being deleted), so the child must be a full one.
pub async fn claim_parent(pool: &AnyPool, child: &str, parent: &str) -> Result<bool> {
    let mut tx = pool.begin().await?;
    // The no-op update locks the parent row against a concurrent `claim_delete`.
    let held =
        sqlx::query("UPDATE storage_backups SET state=state WHERE id=$1 AND state='verified'")
            .bind(parent)
            .execute(&mut *tx)
            .await?
            .rows_affected();
    if held == 0 {
        return Ok(false);
    }
    let claimed = sqlx::query("UPDATE storage_backups SET parent_id=$1 WHERE id=$2")
        .bind(parent)
        .bind(child)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    tx.commit().await?;
    Ok(claimed == 1)
}

/// Forget `child`'s parent (its data was not written, or it is about to be chosen again).
pub async fn release_parent(pool: &AnyPool, child: &str) -> Result<()> {
    sqlx::query("UPDATE storage_backups SET parent_id=NULL WHERE id=$1")
        .bind(child)
        .execute(pool)
        .await?;
    Ok(())
}

/// Mark a backup as `deleting` unless an incremental builds on it. `false` means it must be kept.
pub async fn claim_delete(pool: &AnyPool, id: &str) -> Result<bool> {
    let mut tx = pool.begin().await?;
    // Lock first, then count in a later statement so a just-committed child is seen.
    sqlx::query("UPDATE storage_backups SET state=state WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let children: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM storage_backups WHERE parent_id=$1")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if children > 0 {
        return Ok(false);
    }
    sqlx::query("UPDATE storage_backups SET state='deleting' WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}

/// Ids of the incrementals that build directly on `id`.
pub async fn children_of(pool: &AnyPool, id: &str) -> Result<Vec<String>> {
    Ok(
        sqlx::query_scalar("SELECT id FROM storage_backups WHERE parent_id=$1 ORDER BY id")
            .bind(id)
            .fetch_all(pool)
            .await?,
    )
}

/// Which of the retention `candidates` may actually be deleted. A candidate that any kept backup
/// depends on, directly or through other incrementals, stays. `all` is every backup of the volume.
/// The result is ordered children first, the order the delete jobs must run in.
pub fn prunable<'a>(
    all: &'a [BackupRecord],
    candidates: &HashSet<String>,
) -> Vec<&'a BackupRecord> {
    let parents: HashMap<&str, &str> = all
        .iter()
        .filter_map(|b| Some((b.id.as_str(), b.parent_id.as_deref()?)))
        .collect();
    let ancestors = |id: &str| {
        let mut seen: Vec<&str> = Vec::new();
        let mut at = parents.get(id).copied();
        while let Some(p) = at {
            if seen.contains(&p) {
                break;
            }
            seen.push(p);
            at = parents.get(p).copied();
        }
        seen
    };
    let needed: HashSet<&str> = all
        .iter()
        .filter(|b| !candidates.contains(&b.id))
        .flat_map(|b| ancestors(&b.id))
        .collect();
    let mut out: Vec<&BackupRecord> = all
        .iter()
        .filter(|b| candidates.contains(&b.id) && !needed.contains(b.id.as_str()))
        .collect();
    out.sort_by_cached_key(|b| std::cmp::Reverse(ancestors(&b.id).len()));
    out
}

/// List completed backups (`verified`/`completed`) for a volume created strictly before `cutoff`
/// (RFC3339 UTC, DB format `YYYY-MM-DDTHH:MM:SS.mmmZ`), oldest first — used by age-based retention.
pub async fn list_older_than(
    pool: &AnyPool,
    volume_id: &str,
    cutoff: &str,
) -> Result<Vec<BackupRecord>> {
    let rows = sqlx::query(select(
        "WHERE volume_id = $1 AND state IN ('verified', 'completed', 'deleting') AND created_at < $2 \
         ORDER BY created_at ASC",
    ))
    .bind(volume_id)
    .bind(cutoff)
    .fetch_all(pool)
    .await?;
    Ok(rows.into_iter().map(row_to_backup).collect())
}

/// The most recent backup per volume, in one query — used by `protection::list_protection_status`
/// so a bank-scale fleet doesn't pay one query per volume.
pub async fn latest_by_volume(
    pool: &AnyPool,
) -> Result<std::collections::HashMap<String, BackupRecord>> {
    let rows = sqlx::query(
        "SELECT b.id, b.tenant_id, b.volume_id, b.snapshot_id, b.bucket_id, b.object_key, \
                b.format, b.checksum, b.state, b.created_at, b.parent_id \
         FROM storage_backups b \
         INNER JOIN (SELECT volume_id, MAX(created_at) AS max_created FROM storage_backups GROUP BY volume_id) latest \
           ON latest.volume_id = b.volume_id AND latest.max_created = b.created_at",
    )
    .fetch_all(pool)
    .await?;
    let mut out = std::collections::HashMap::new();
    for r in rows {
        let backup = row_to_backup(r);
        out.entry(backup.volume_id.clone()).or_insert(backup);
    }
    Ok(out)
}

// `tail` is only ever a string literal from this module's own call sites (never user input — user
// data always goes through `$N` bind parameters), so asserting the assembled SQL safe is sound.
fn select(tail: &str) -> sqlx::AssertSqlSafe<String> {
    sqlx::AssertSqlSafe(format!(
        "SELECT id, tenant_id, volume_id, snapshot_id, bucket_id, object_key, format, checksum, state, created_at, parent_id
         FROM storage_backups {tail}"
    ))
}

fn row_to_backup(r: sqlx::any::AnyRow) -> BackupRecord {
    BackupRecord {
        id: r.get("id"),
        tenant_id: r.get("tenant_id"),
        volume_id: r.get("volume_id"),
        snapshot_id: r.get("snapshot_id"),
        bucket_id: r.get("bucket_id"),
        object_key: r.get("object_key"),
        format: r.get("format"),
        checksum: r.get("checksum"),
        state: r.get("state"),
        created_at: r.get("created_at"),
        parent_id: r.get("parent_id"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backup(id: &str, parent: Option<&str>) -> BackupRecord {
        BackupRecord {
            id: id.into(),
            tenant_id: "t".into(),
            volume_id: "v".into(),
            snapshot_id: None,
            bucket_id: "b".into(),
            object_key: id.into(),
            format: "rbd-export-diff".into(),
            checksum: None,
            state: "verified".into(),
            created_at: None,
            parent_id: parent.map(Into::into),
        }
    }

    fn ids(all: &[BackupRecord], candidates: &[&str]) -> Vec<String> {
        let c = candidates.iter().map(|s| s.to_string()).collect();
        prunable(all, &c).iter().map(|b| b.id.clone()).collect()
    }

    #[test]
    fn a_kept_incremental_pins_its_whole_chain() {
        // Newest first: full f2, then the chain f1 <- i1 <- i2.
        let all = [
            backup("f2", None),
            backup("i2", Some("i1")),
            backup("i1", Some("f1")),
            backup("f1", None),
        ];
        assert!(ids(&all, &["i1", "f1"]).is_empty());
        // Keeping the middle of a chain frees only what builds on it.
        assert_eq!(ids(&all, &["i2", "f1"]), ["i2"]);
        // A chain that goes as a whole goes children first.
        assert_eq!(ids(&all, &["f1", "i1", "i2"]), ["i2", "i1", "f1"]);
        // A branch: one kept child is enough.
        let all = [
            backup("b", Some("f")),
            backup("a", Some("f")),
            backup("f", None),
        ];
        assert_eq!(ids(&all, &["a", "f"]), ["a"]);
    }
}
