// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Result};
use atlas_api_types::BackupRecord;
use sqlx::AnyPool;

use crate::engine::JobEngine;
use crate::spec::JobSpec;

/// Spawn the protection-schedule worker: every `tick_secs`, run any due `snapshot_schedules` by
/// enqueueing a snapshot job for their volume, advance `next_run_at`, and prune the volume's
/// scheduled snapshots to the schedule's `keep`. `tick_secs == 0` disables it.
pub fn spawn_scheduler(pool: AnyPool, jobs: JobEngine, tick_secs: u64, is_leader: Arc<AtomicBool>) {
    if tick_secs == 0 {
        tracing::info!("snapshot scheduler disabled (tick = 0)");
        return;
    }
    tokio::spawn(async move {
        tracing::info!(tick_secs, "snapshot scheduler started");
        let mut tick = tokio::time::interval(Duration::from_secs(tick_secs));
        loop {
            tick.tick().await;
            // HA: only the leader replica enqueues scheduled snapshots/backups.
            if !is_leader.load(Ordering::Relaxed) {
                continue;
            }
            run_schedules_once(&pool, &jobs).await;
        }
    });
}

/// One scheduler tick: volume schedules, then volume group snapshot schedules.
pub async fn run_schedules_once(pool: &AnyPool, jobs: &JobEngine) {
    if let Err(e) = run_due_schedules(pool, jobs).await {
        tracing::warn!("snapshot scheduler tick failed: {e:#}");
    }
    if let Err(e) = crate::group_scheduler::run_group_schedules(pool, jobs).await {
        tracing::warn!("volume group snapshot scheduler tick failed: {e:#}");
    }
}

use atlas_inventory::schedules::SCHEDULED_SNAPSHOT_MARKER as SCHED_MARKER;

/// A run that could not be started: log it, raise an alert and leave an audit record. Without this
/// the schedule shows a fresh `last_run_at` and nothing says that no job exists.
async fn report_failure(pool: &AnyPool, sched: &atlas_api_types::SnapshotSchedule, error: &str) {
    tracing::warn!("schedule {}: {} failed: {error}", sched.id, sched.kind);
    let evidence = serde_json::json!({ "volume_id": sched.volume_id, "error": error });
    if let Err(e) = atlas_inventory::alerts::upsert_open(
        pool,
        &atlas_inventory::schedules::failed_alert_id(&sched.id),
        "critical",
        "scheduler",
        "schedule",
        &sched.id,
        &format!("Scheduled {} could not start", sched.kind),
        &format!("Volume {}: {error}", sched.volume_id),
        &evidence,
    )
    .await
    {
        tracing::warn!("schedule {}: raising the alert failed: {e:#}", sched.id);
    }
    let _ = atlas_inventory::audit::record(
        pool,
        Some(&sched.tenant_id),
        "scheduler",
        "schedule.run",
        "schedule",
        &sched.id,
        "failure",
        Some(evidence),
        None,
    )
    .await;
}

/// The run was started: close the alert from an earlier failure to start.
async fn report_started(pool: &AnyPool, schedule_id: &str) {
    let id = atlas_inventory::schedules::failed_alert_id(schedule_id);
    if let Err(e) = atlas_inventory::alerts::resolve(pool, &id).await {
        tracing::warn!("schedule {schedule_id}: resolving the alert failed: {e:#}");
    }
}

async fn run_due_schedules(pool: &AnyPool, jobs: &JobEngine) -> Result<()> {
    let due = atlas_inventory::schedules::due(pool).await?;
    for sched in due {
        // Advance the clock first so a slow/failed run doesn't hot-loop this schedule.
        if let Err(e) = atlas_inventory::schedules::mark_ran(pool, &sched.id).await {
            tracing::warn!("schedule {}: mark_ran failed: {e:#}", sched.id);
            continue;
        }
        let vol = match atlas_inventory::get_volume(pool, &sched.volume_id).await {
            Ok(Some(v)) => v,
            _ => {
                report_failure(pool, &sched, "the volume no longer exists").await;
                continue;
            }
        };
        let (Some(namespace), Some(pvc_name)) =
            (vol.kubernetes_namespace.clone(), vol.pvc_name.clone())
        else {
            report_failure(pool, &sched, "the volume has no PVC").await;
            continue;
        };
        if sched.kind == "backup" {
            match run_backup_schedule(pool, jobs, &sched, &namespace, &pvc_name).await {
                Ok(()) => report_started(pool, &sched.id).await,
                Err(e) => report_failure(pool, &sched, &format!("{e:#}")).await,
            }
            continue;
        }
        let snapshot_id = atlas_common::ids::snapshot_id();
        let name = format!("{}{SCHED_MARKER}{}", vol.name, &snapshot_id[5..]);
        let spec = JobSpec::SnapshotCreate {
            snapshot_id,
            volume_id: sched.volume_id.clone(),
            name,
            namespace,
            pvc_name,
            snapshot_class: "zyvor-rbd-snapclass".into(),
        };
        let job_id = atlas_common::ids::job_id();
        if let Err(e) = jobs
            .enqueue(&job_id, &sched.tenant_id, "scheduler", spec, None)
            .await
        {
            report_failure(pool, &sched, &format!("enqueue snapshot: {e:#}")).await;
            continue;
        }
        report_started(pool, &sched.id).await;
        prune_scheduled_snapshots(pool, jobs, &sched.volume_id, sched.keep).await;
    }
    Ok(())
}

/// Delete the volume's scheduler-created snapshots older than its `keep`-th newest ready one
/// (enqueues delete jobs).
async fn prune_scheduled_snapshots(pool: &AnyPool, jobs: &JobEngine, volume_id: &str, keep: i64) {
    if keep <= 0 {
        return;
    }
    let snaps = match atlas_inventory::snapshots::list_snapshots(pool, Some(volume_id)).await {
        Ok(s) => s,
        Err(_) => return,
    };
    let namespace = atlas_inventory::get_volume(pool, volume_id)
        .await
        .ok()
        .flatten()
        .and_then(|v| v.kubernetes_namespace)
        .unwrap_or_else(|| "default".into());
    // Newest-first.
    let scheduled: Vec<_> = snaps
        .into_iter()
        .filter(|s| s.name.contains(SCHED_MARKER))
        .collect();
    let Some(first_old) = prune_snapshots_from(scheduled.iter().map(|s| s.state.as_str()), keep)
    else {
        return;
    };
    for old in scheduled.into_iter().skip(first_old) {
        let spec = JobSpec::SnapshotDelete {
            snapshot_id: old.id.clone(),
            namespace: namespace.clone(),
            name: old.name,
        };
        let job_id = atlas_common::ids::job_id();
        let _ = jobs
            .enqueue(&job_id, &old.tenant_id, "scheduler", spec, None)
            .await;
    }
}

/// Run one backup schedule: snapshot + write a backup to the target bucket, then prune old backups.
async fn run_backup_schedule(
    pool: &AnyPool,
    jobs: &JobEngine,
    sched: &atlas_api_types::SnapshotSchedule,
    namespace: &str,
    pvc_name: &str,
) -> Result<()> {
    let bucket_id = sched
        .bucket_id
        .clone()
        .ok_or_else(|| anyhow!("backup schedule {} has no bucket", sched.id))?;
    let bucket = atlas_inventory::buckets::get_bucket(pool, &bucket_id)
        .await?
        .ok_or_else(|| anyhow!("bucket {bucket_id} not found"))?;
    if bucket.state != "bound" {
        anyhow::bail!("bucket {bucket_id} not bound (state {})", bucket.state);
    }
    let bucket_endpoint = bucket
        .endpoint
        .ok_or_else(|| anyhow!("bucket has no endpoint"))?;
    let bucket_name = bucket
        .bucket_name
        .ok_or_else(|| anyhow!("bucket has no name"))?;
    let bucket_secret_ref = bucket
        .secret_ref
        .ok_or_else(|| anyhow!("bucket has no secret"))?;
    let bucket_namespace = bucket.namespace.unwrap_or_else(|| "rook-ceph".into());
    let bucket_region = bucket.region.unwrap_or_else(|| "us-east-1".into());

    let backup_id = atlas_common::ids::stable_id(
        "bkp",
        &format!("{}-{}", sched.volume_id, atlas_common::ids::job_id()),
    );
    let snapshot_id = atlas_common::ids::snapshot_id();
    let snapshot_name = format!("{pvc_name}-bkp-{}", &backup_id[4..]);
    let object_key = format!("backups/{}/{}.manifest.json", sched.volume_id, backup_id);
    let manifest = serde_json::json!({
        "backup_id": backup_id, "source_volume": sched.volume_id, "source_snapshot": snapshot_id,
        "pvc": format!("{namespace}/{pvc_name}"), "object_key": object_key,
        "format": "manifest-v1", "scheduled": sched.id,
    });
    atlas_inventory::snapshots::insert_snapshot(
        pool,
        &snapshot_id,
        &sched.tenant_id,
        &sched.volume_id,
        &snapshot_name,
        None,
        "app",
        "creating",
    )
    .await?;
    atlas_inventory::backups::insert_backup(
        pool,
        &backup_id,
        &sched.tenant_id,
        &sched.volume_id,
        Some(&snapshot_id),
        &bucket_id,
        &object_key,
        "manifest-v1",
        &manifest,
    )
    .await?;
    let spec = JobSpec::BackupCreate {
        backup_id: backup_id.clone(),
        snapshot_id,
        volume_namespace: namespace.to_string(),
        pvc_name: pvc_name.to_string(),
        snapshot_name,
        snapshot_class: "zyvor-rbd-snapclass".into(),
        object_key,
        manifest_json: manifest.to_string(),
        bucket_namespace,
        bucket_secret_ref,
        bucket_endpoint,
        bucket_name,
        bucket_region,
        mode: sched.mode.clone(),
    };
    let job_id = atlas_common::ids::job_id();
    jobs.enqueue(&job_id, &sched.tenant_id, "scheduler", spec, None)
        .await?;
    prune_scheduled_backups(pool, jobs, &sched.volume_id, sched.keep).await;
    Ok(())
}

/// Which of a volume's backups (newest first, given by state) may be pruned: everything older than
/// the `keep`-th newest successful one. Pending and failed backups never count towards `keep`, so a
/// backup that is still running, or never finishes, cannot push out the last good copy. Right after
/// a tick this leaves one more than `keep`; the next tick removes it once the new one has succeeded.
pub fn prune_from<'a>(states: impl Iterator<Item = &'a str>, keep: i64) -> Option<usize> {
    prune_after_good(states, keep, |state| {
        matches!(state, "verified" | "completed")
    })
}

/// The same rule for scheduled snapshots, where only a `ready` one counts: the newest ready
/// snapshot is never pruned, and one still being created cannot push it out.
fn prune_snapshots_from<'a>(states: impl Iterator<Item = &'a str>, keep: i64) -> Option<usize> {
    prune_after_good(states, keep, |state| state == "ready")
}

/// Index of the first entry after the `keep`-th one `good` accepts.
fn prune_after_good<'a>(
    states: impl Iterator<Item = &'a str>,
    keep: i64,
    good: impl Fn(&str) -> bool,
) -> Option<usize> {
    if keep <= 0 {
        return None;
    }
    states
        .enumerate()
        .filter(|(_, state)| good(*state))
        .nth((keep - 1) as usize)
        .map(|(index, _)| index + 1)
}

/// The backups count-based retention may delete: those [`prune_from`] selects, except any that a
/// kept incremental depends on. `all` is every backup of the volume, newest first. Children come
/// before their parents.
pub fn prunable_beyond_keep(all: &[BackupRecord], keep: i64) -> Vec<&BackupRecord> {
    let Some(first_old) = prune_from(all.iter().map(|b| b.state.as_str()), keep) else {
        return Vec::new();
    };
    let candidates = all[first_old..].iter().map(|b| b.id.clone()).collect();
    atlas_inventory::backups::prunable(all, &candidates)
}

/// Delete the volume's backups older than its newest `keep` successful ones (enqueues
/// backup-delete jobs).
async fn prune_scheduled_backups(pool: &AnyPool, jobs: &JobEngine, volume_id: &str, keep: i64) {
    if keep <= 0 {
        return;
    }
    let all = match atlas_inventory::backups::list_backups(pool, Some(volume_id)).await {
        Ok(a) => a,
        Err(_) => return,
    };
    for old in prunable_beyond_keep(&all, keep) {
        let bucket = match atlas_inventory::buckets::get_bucket(pool, &old.bucket_id).await {
            Ok(Some(b)) if b.state == "bound" => b,
            _ => continue,
        };
        let vol = atlas_inventory::get_volume(pool, &old.volume_id)
            .await
            .ok()
            .flatten();
        let ns = vol
            .as_ref()
            .and_then(|v| v.kubernetes_namespace.clone())
            .unwrap_or_default();
        let pvc = vol.and_then(|v| v.pvc_name).unwrap_or_default();
        let spec = JobSpec::BackupDelete {
            backup_id: old.id.clone(),
            manifest_key: old.object_key.clone(),
            data_key: format!("{}.rbd-diff", old.object_key),
            volume_namespace: ns,
            // Same derivation `create_backup` used for the CSI VolumeSnapshot name
            // (routes/object_store.rs) — recomputed here since it isn't persisted anywhere this
            // pruning path can read back.
            snapshot_name: format!("{pvc}-bkp-{}", &old.id[4..]),
            pvc_name: pvc,
            rbd_snap: format!("atlasbkp-{}", &old.id[4..]),
            bucket_namespace: bucket.namespace.unwrap_or_else(|| "rook-ceph".into()),
            bucket_secret_ref: bucket.secret_ref.unwrap_or_default(),
            bucket_endpoint: bucket.endpoint.unwrap_or_default(),
            bucket_name: bucket.bucket_name.unwrap_or_default(),
            bucket_region: bucket.region.unwrap_or_else(|| "us-east-1".into()),
        };
        let job_id = atlas_common::ids::job_id();
        let _ = jobs
            .enqueue(&job_id, &old.tenant_id, "scheduler", spec, None)
            .await;
    }
}

#[cfg(test)]
mod prune_tests {
    use super::{prunable_beyond_keep, prune_from, prune_snapshots_from, BackupRecord};

    #[test]
    fn keep_count_spares_the_parents_of_a_kept_incremental() {
        let backup = |id: &str, parent: Option<&str>| BackupRecord {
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
        };
        // Newest first.
        let all = [
            backup("i1", Some("f2")),
            backup("f2", None),
            backup("f1", None),
        ];
        let pruned: Vec<_> = prunable_beyond_keep(&all, 1)
            .iter()
            .map(|b| b.id.as_str())
            .collect();
        assert_eq!(pruned, ["f1"]);
    }

    fn pruned_snapshots<'a>(states: &[&'a str], keep: i64) -> Vec<&'a str> {
        match prune_snapshots_from(states.iter().copied(), keep) {
            Some(first) => states[first..].to_vec(),
            None => Vec::new(),
        }
    }

    #[test]
    fn keep_one_holds_the_ready_snapshot_until_the_next_is_ready() {
        // The new snapshot is not stored yet, or is still being created.
        assert!(pruned_snapshots(&["ready"], 1).is_empty());
        assert!(pruned_snapshots(&["creating", "ready"], 1).is_empty());
        assert_eq!(pruned_snapshots(&["ready", "ready"], 1), ["ready"]);
        assert_eq!(
            pruned_snapshots(&["creating", "ready", "ready"], 1),
            ["ready"]
        );
    }

    #[test]
    fn snapshots_that_are_not_ready_do_not_count_towards_keep() {
        assert!(pruned_snapshots(&["creating", "creating", "ready"], 1).is_empty());
        assert!(pruned_snapshots(&["ready", "creating", "ready"], 2).is_empty());
        assert_eq!(
            pruned_snapshots(&["ready", "ready", "creating"], 2),
            ["creating"]
        );
        assert!(pruned_snapshots(&["ready", "ready"], 0).is_empty());
    }

    fn pruned<'a>(states: &[&'a str], keep: i64) -> Vec<&'a str> {
        match prune_from(states.iter().copied(), keep) {
            Some(first) => states[first..].to_vec(),
            None => Vec::new(),
        }
    }

    #[test]
    fn keep_one_never_deletes_the_backup_just_taken() {
        assert!(pruned(&["pending"], 1).is_empty());
        assert!(pruned(&["pending", "verified"], 1).is_empty());
        assert_eq!(pruned(&["verified", "completed"], 1), ["completed"]);
    }

    #[test]
    fn keeps_exactly_keep_successful_backups() {
        let states = ["verified", "completed", "verified", "verified"];
        assert_eq!(pruned(&states, 3), ["verified"]);
        assert!(pruned(&states, 4).is_empty());
        assert!(pruned(&states, 9).is_empty());
    }

    #[test]
    fn unfinished_backups_do_not_push_out_good_ones() {
        let states = [
            "pending", "pending", "verified", "pending", "verified", "pending",
        ];
        assert!(pruned(&states, 3).is_empty());
        assert_eq!(pruned(&states, 2), ["pending"]);
    }

    #[test]
    fn zero_or_negative_keep_prunes_nothing() {
        assert!(pruned(&["verified", "verified"], 0).is_empty());
        assert!(pruned(&["verified"], -1).is_empty());
    }
}
