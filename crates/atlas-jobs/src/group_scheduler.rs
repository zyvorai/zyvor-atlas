// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Volume group snapshot schedules: the protection-schedule worker's second pass.

use anyhow::{Context, Result};
use atlas_api_types::GroupSnapshotSchedule;
use atlas_driver_k8s::group_snapshot::GroupSnapshot;
use sqlx::AnyPool;

use crate::dispatch::check_pvcs;
use crate::engine::JobEngine;
use crate::spec::JobSpec;

/// Enqueue a create for every due schedule, note its newest ready snapshot, then apply its
/// retention. The last two happen every tick so that they act once a new snapshot is ready.
pub(crate) async fn run_group_schedules(pool: &AnyPool, jobs: &JobEngine) -> Result<()> {
    for schedule in atlas_inventory::group_schedules::list(pool).await? {
        if !schedule.enabled {
            continue;
        }
        let now = atlas_inventory::now_rfc3339(chrono::Utc::now());
        if schedule.next_run_at <= now {
            // Advance the clock first so a failing run doesn't hot-loop this schedule.
            if let Err(e) = atlas_inventory::group_schedules::mark_ran(pool, &schedule).await {
                tracing::warn!("schedule {}: mark_ran failed: {e:#}", schedule.id);
                continue;
            }
            match run_one(jobs, &schedule).await {
                Ok(()) => report_started(pool, &schedule.id).await,
                Err(e) => report_failure(pool, &schedule, &format!("{e:#}")).await,
            }
        }
        if let Err(e) = observe_and_prune(pool, jobs, &schedule).await {
            tracing::warn!("schedule {}: retention failed: {e:#}", schedule.id);
        }
    }
    Ok(())
}

/// A run that could not be started: the same alert and audit record as a volume schedule's.
async fn report_failure(pool: &AnyPool, schedule: &GroupSnapshotSchedule, error: &str) {
    tracing::warn!("schedule {}: group snapshot failed: {error}", schedule.id);
    let evidence = serde_json::json!({ "namespace": schedule.namespace, "error": error });
    if let Err(e) = atlas_inventory::alerts::upsert_open(
        pool,
        &atlas_inventory::schedules::failed_alert_id(&schedule.id),
        "critical",
        "scheduler",
        "schedule",
        &schedule.id,
        "Scheduled volume group snapshot could not start",
        &format!(
            "Schedule {} in {}: {error}",
            schedule.name, schedule.namespace
        ),
        &evidence,
    )
    .await
    {
        tracing::warn!("schedule {}: raising the alert failed: {e:#}", schedule.id);
    }
    let _ = atlas_inventory::audit::record(
        pool,
        Some(&schedule.tenant_id),
        "scheduler",
        "schedule.run",
        "schedule",
        &schedule.id,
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

async fn run_one(jobs: &JobEngine, schedule: &GroupSnapshotSchedule) -> Result<()> {
    let k8s = jobs.k8s().context("no reachable Kubernetes cluster")?;
    check_pvcs(k8s, &schedule.namespace, &schedule.match_labels).await?;
    let unique = atlas_common::ids::job_id();
    let name = format!(
        "{}-{}-{}",
        schedule.name,
        chrono::Utc::now().format("%Y%m%d%H%M%S"),
        &unique[unique.len() - 4..]
    );
    let spec = JobSpec::GroupSnapshotCreate {
        schedule_id: schedule.id.clone(),
        namespace: schedule.namespace.clone(),
        name,
        class: schedule.class.clone(),
        match_labels: schedule.match_labels.clone(),
    };
    jobs.enqueue(&unique, &schedule.tenant_id, "scheduler", spec, None)
        .await
        .context("enqueue group snapshot")?;
    Ok(())
}

async fn observe_and_prune(
    pool: &AnyPool,
    jobs: &JobEngine,
    schedule: &GroupSnapshotSchedule,
) -> Result<()> {
    let Some(k8s) = jobs.k8s() else {
        return Ok(());
    };
    let found = k8s
        .list_volume_group_snapshots(Some(&schedule.namespace))
        .await?;
    let newest_ready = found
        .iter()
        .filter(|g| g.schedule_id.as_deref() == Some(schedule.id.as_str()))
        .filter(|g| g.ready == Some(true))
        .filter_map(|g| g.requested_at.as_deref())
        .max();
    if let Some(at) = newest_ready {
        atlas_inventory::group_schedules::mark_succeeded(pool, &schedule.id, at).await?;
    }
    if schedule.keep <= 0 {
        return Ok(());
    }
    for old in expired(found, &schedule.id, schedule.keep) {
        let spec = JobSpec::GroupSnapshotDelete {
            schedule_id: schedule.id.clone(),
            namespace: old.namespace.clone(),
            name: old.name.clone(),
        };
        // One attempt per object and run: ticks in between find the same job, and a failed
        // delete is tried again after the next run.
        let key = format!(
            "vgs-retention:{}:{}:{}",
            schedule.id,
            old.name,
            schedule.last_run_at.as_deref().unwrap_or_default()
        );
        jobs.enqueue(
            &atlas_common::ids::job_id(),
            &schedule.tenant_id,
            "scheduler",
            spec,
            Some(&key),
        )
        .await?;
    }
    Ok(())
}

/// The snapshots retention removes: those of this schedule that are older than its `keep` newest
/// ready ones. Nothing goes while fewer than `keep` are ready, so failing runs never cost the last
/// good restore points; anything the schedule did not create is never considered.
fn expired(all: Vec<GroupSnapshot>, schedule_id: &str, keep: i64) -> Vec<GroupSnapshot> {
    let Ok(keep @ 1..) = usize::try_from(keep) else {
        return Vec::new();
    };
    let mut mine: Vec<GroupSnapshot> = all
        .into_iter()
        .filter(|g| g.managed_by_atlas && g.schedule_id.as_deref() == Some(schedule_id))
        .filter(|g| !g.deleting && g.requested_at.is_some())
        .collect();
    // Newest first; names carry the run time, which breaks ties within a second.
    mine.sort_by(|a, b| (&b.requested_at, &b.name).cmp(&(&a.requested_at, &a.name)));
    let oldest_kept = mine
        .iter()
        .enumerate()
        .filter(|(_, g)| g.ready == Some(true))
        .nth(keep - 1)
        .map(|(i, _)| i);
    match oldest_kept {
        Some(i) => mine.split_off(i + 1),
        None => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::{expired, GroupSnapshot};

    fn snap(name: &str, schedule: Option<&str>, ready: bool) -> GroupSnapshot {
        GroupSnapshot {
            namespace: "shop".into(),
            name: name.into(),
            class: None,
            match_labels: Default::default(),
            ready: Some(ready),
            content_name: None,
            created_at: None,
            error: None,
            managed_by_atlas: true,
            schedule_id: schedule.map(str::to_string),
            requested_at: Some(format!("2026-01-0{}T00:00:00Z", &name[1..2])),
            deleting: false,
        }
    }

    fn names(all: Vec<GroupSnapshot>, keep: i64) -> Vec<String> {
        expired(all, "s", keep)
            .into_iter()
            .map(|g| g.name)
            .collect()
    }

    #[test]
    fn only_this_schedules_older_snapshots_expire() {
        let mut outside = snap("a1-outside", Some("s"), true);
        outside.managed_by_atlas = false;
        let all = vec![
            snap("a1", Some("s"), true),
            snap("a2-manual", None, true),
            snap("a2-other", Some("other"), true),
            outside,
            snap("a3", Some("s"), true),
            snap("a4", Some("s"), true),
        ];
        assert_eq!(names(all.clone(), 2), ["a1"]);
        assert_eq!(names(all.clone(), 1), ["a3", "a1"]);
        assert!(names(all.clone(), 3).is_empty());
        assert!(names(all, 0).is_empty());
    }

    #[test]
    fn unready_snapshots_do_not_count_towards_keep() {
        let all = vec![
            snap("a1", Some("s"), true),
            snap("a2", Some("s"), true),
            snap("a3", Some("s"), false),
            snap("a4", Some("s"), false),
        ];
        assert!(names(all.clone(), 2).is_empty());
        assert_eq!(names(all, 1), ["a1"]);
    }
}
