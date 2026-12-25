// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Guided replacement of a failed disk on a host-based Rook cluster (docs/OSD_REPLACEMENT.md),
//! following Rook's "Remove an OSD" then "Replace an OSD" procedure. Atlas runs only `ceph osd out`
//! and `ceph osd purge`, each after asking Ceph again whether it is safe. Everything that touches
//! Kubernetes or the disk is printed for the administrator to do; Atlas never wipes a device.

use std::collections::BTreeSet;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Extension, Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

use atlas_common::config::CephDriverMode;
use atlas_common::{ids, AppError, AppResult};
use atlas_driver_core::{DriverError, StorageDriver};
use atlas_inventory::osd_replacements::{self as store, Replacement};

use super::util::CEPH_BACKEND_ID;
use crate::auth::Actor;
use crate::state::AppState;

/// One advance at a time in this process; the stage compare-and-set covers other replicas.
static ADVANCING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// A Ceph question or command that takes longer than this is abandoned (the child is killed).
const QUESTION_TIMEOUT: Duration = Duration::from_secs(60);
const COMMAND_TIMEOUT: Duration = Duration::from_secs(120);

/// Health checks under which moving an OSD's data elsewhere can stop writes cluster-wide or make
/// an outage worse.
const OUT_BLOCKERS: [&str; 7] = [
    "OSD_FULL",
    "OSD_BACKFILLFULL",
    "OSD_NEARFULL",
    "POOL_FULL",
    "POOL_BACKFILLFULL",
    "POOL_NEARFULL",
    "PG_AVAILABILITY",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stage {
    MarkOut,
    Drain,
    StopDaemons,
    Purge,
    SwapDisk,
    Verify,
    Completed,
    Aborted,
}

impl Stage {
    const ALL: [Stage; 8] = [
        Stage::MarkOut,
        Stage::Drain,
        Stage::StopDaemons,
        Stage::Purge,
        Stage::SwapDisk,
        Stage::Verify,
        Stage::Completed,
        Stage::Aborted,
    ];

    fn as_str(self) -> &'static str {
        match self {
            Stage::MarkOut => "mark_out",
            Stage::Drain => "drain",
            Stage::StopDaemons => "stop_daemons",
            Stage::Purge => "purge",
            Stage::SwapDisk => "swap_disk",
            Stage::Verify => "verify",
            Stage::Completed => "completed",
            Stage::Aborted => "aborted",
        }
    }

    fn parse(raw: &str) -> AppResult<Stage> {
        Stage::ALL
            .into_iter()
            .find(|s| s.as_str() == raw)
            .ok_or_else(|| AppError::Internal(format!("unknown replacement stage '{raw}'")))
    }

    fn next(self) -> Stage {
        match self {
            Stage::MarkOut => Stage::Drain,
            Stage::Drain => Stage::StopDaemons,
            Stage::StopDaemons => Stage::Purge,
            Stage::Purge => Stage::SwapDisk,
            Stage::SwapDisk => Stage::Verify,
            Stage::Verify | Stage::Completed => Stage::Completed,
            Stage::Aborted => Stage::Aborted,
        }
    }

    fn kind(self) -> &'static str {
        match self {
            Stage::MarkOut | Stage::Purge => "destructive",
            Stage::StopDaemons | Stage::SwapDisk => "manual",
            Stage::Drain | Stage::Verify => "check",
            Stage::Completed | Stage::Aborted => "finished",
        }
    }

    /// What the administrator must type to advance from this stage. Checks need nothing.
    fn confirm_phrase(self, osd: i64) -> Option<String> {
        let verb = match self {
            Stage::MarkOut => "out",
            Stage::StopDaemons => "stopped",
            Stage::Purge => "purge",
            Stage::SwapDisk => "swapped",
            _ => return None,
        };
        Some(format!("{verb} osd.{osd}"))
    }
}

/// What Ceph says right now about the OSD under replacement.
#[derive(Debug, Default, Clone)]
pub(crate) struct Observed {
    exists: bool,
    up: bool,
    /// The host and data device still match what the replacement was started for.
    same_disk: bool,
    ok_to_stop: Option<bool>,
    safe_to_destroy: Option<bool>,
    /// Health checks that forbid marking this OSD out now.
    blockers: Vec<String>,
    /// An up and in OSD on the host that is new since the replacement started.
    new_osd: Option<i64>,
}

/// Whether the step of `stage` may run now. `Err` is the reason it may not.
pub(crate) fn gate(stage: Stage, osd: i64, o: &Observed) -> Result<(), String> {
    match stage {
        Stage::MarkOut | Stage::Drain | Stage::StopDaemons | Stage::Purge => {
            if !o.exists {
                // A purge that already happened (lost response, restart) is resumed, not repeated.
                if stage == Stage::Purge {
                    return Ok(());
                }
                return Err(format!(
                    "osd.{osd} is no longer in the cluster; abort this replacement"
                ));
            }
            if !o.same_disk {
                return Err(format!(
                    "osd.{osd} is no longer on the host and device this replacement was started \
                     for; abort it"
                ));
            }
            if stage == Stage::MarkOut {
                if o.ok_to_stop != Some(true) {
                    return Err(format!("Ceph does not report osd.{osd} ok to stop"));
                }
                if !o.blockers.is_empty() {
                    return Err(format!(
                        "the cluster reports {}; fix that before moving data off osd.{osd}",
                        o.blockers.join(", ")
                    ));
                }
                return Ok(());
            }
            if o.safe_to_destroy != Some(true) {
                return Err(format!(
                    "Ceph does not report osd.{osd} safe to destroy (data may still be draining)"
                ));
            }
            if matches!(stage, Stage::StopDaemons | Stage::Purge) && o.up {
                return Err(format!(
                    "osd.{osd} is still up; stop the operator and the OSD deployment first"
                ));
            }
            Ok(())
        }
        Stage::SwapDisk => Ok(()),
        Stage::Verify => match o.new_osd {
            Some(_) => Ok(()),
            None => Err("no new OSD is up and in on this host yet".into()),
        },
        Stage::Completed | Stage::Aborted => Err("this replacement has ended".into()),
    }
}

/// The disk behind one OSD, from `ceph osd metadata`, `ceph device ls` and the OSD tree.
#[derive(Debug, Default, PartialEq, Eq)]
struct Disk {
    host: Option<String>,
    devices: Vec<String>,
    device_ids: Vec<String>,
}

fn list_field(entry: &Value, key: &str) -> Vec<String> {
    entry[key]
        .as_str()
        .unwrap_or("")
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

fn tree_host(tree: &Value, osd: i64) -> Option<String> {
    tree["nodes"].as_array()?.iter().find_map(|n| {
        let holds = n["type"] == "host"
            && n["children"]
                .as_array()
                .is_some_and(|c| c.iter().any(|i| i.as_i64() == Some(osd)));
        holds.then(|| n["name"].as_str().map(String::from))?
    })
}

fn disk_of(osd: i64, metadata: &Value, device_ls: &Value, tree: &Value) -> Disk {
    let empty = Vec::new();
    let meta = metadata
        .as_array()
        .unwrap_or(&empty)
        .iter()
        .find(|m| m["id"].as_i64() == Some(osd));
    let mut disk = Disk {
        host: meta
            .and_then(|m| m["hostname"].as_str().map(String::from))
            .or_else(|| tree_host(tree, osd)),
        ..Disk::default()
    };
    if let Some(m) = meta {
        // The data device; `devices` also lists a separate DB device.
        disk.devices = list_field(m, "bluestore_bdev_devices");
        if disk.devices.is_empty() {
            disk.devices = list_field(m, "devices");
        }
    }
    let name = format!("osd.{osd}");
    for d in device_ls.as_array().unwrap_or(&empty) {
        let used_by_osd = d["daemons"]
            .as_array()
            .is_some_and(|a| a.iter().any(|v| v.as_str() == Some(name.as_str())));
        if !used_by_osd {
            continue;
        }
        let devs: Vec<String> = d["location"]
            .as_array()
            .unwrap_or(&empty)
            .iter()
            .filter_map(|l| l["dev"].as_str().map(String::from))
            .collect();
        if disk.devices.is_empty() {
            disk.devices = devs.clone();
        }
        if devs.iter().any(|x| disk.devices.contains(x)) {
            if let Some(id) = d["devid"].as_str() {
                disk.device_ids.push(id.to_string());
            }
        }
    }
    disk.devices.sort();
    disk.device_ids.sort();
    disk
}

/// `(id, up, in)` of every OSD in the tree, including `stray` ones outside the CRUSH hierarchy:
/// those still exist, so they must not be mistaken for purged.
fn tree_osds(tree: &Value) -> Vec<(i64, bool, bool)> {
    ["nodes", "stray"]
        .iter()
        .filter_map(|key| tree[*key].as_array())
        .flatten()
        .filter(|n| n["type"] == "osd")
        .filter_map(|n| {
            Some((
                n["id"].as_i64()?,
                n["status"] == "up",
                n["reweight"].as_f64().is_some_and(|w| w > 0.0),
            ))
        })
        .collect()
}

/// The blocking health checks in `ceph status`. `None` when it carries no health report.
fn out_blockers(status: &Value) -> Option<Vec<String>> {
    let checks = status["health"]["checks"].as_object()?;
    Some(
        OUT_BLOCKERS
            .iter()
            .filter(|c| checks.contains_key(**c))
            .map(|c| c.to_string())
            .collect(),
    )
}

async fn ask<T>(question: impl Future<Output = Result<T, DriverError>>) -> AppResult<T> {
    match tokio::time::timeout(QUESTION_TIMEOUT, question).await {
        Ok(answer) => answer.map_err(unanswered),
        Err(_) => Err(AppError::Unavailable(
            "cannot ask Ceph whether this is safe: it did not answer in time".into(),
        )),
    }
}

fn driver(s: &AppState) -> AppResult<Arc<dyn StorageDriver>> {
    s.driver_for(CEPH_BACKEND_ID)
        .ok_or_else(|| AppError::Driver("no ceph driver".into()))
}

/// A Ceph question that cannot be answered refuses the step.
fn unanswered(e: DriverError) -> AppError {
    AppError::Unavailable(format!("cannot ask Ceph whether this is safe: {e}"))
}

struct Cluster {
    tree: Value,
    metadata: Value,
    devices: Value,
}

async fn read_cluster(d: &Arc<dyn StorageDriver>) -> AppResult<Cluster> {
    let c = Cluster {
        tree: ask(d.ceph_osd_tree()).await?,
        metadata: ask(d.ceph_osd_metadata()).await?,
        devices: ask(d.ceph_device_ls()).await?,
    };
    // An empty answer must not read as "that OSD is gone".
    if tree_osds(&c.tree).is_empty() {
        return Err(AppError::Unavailable(
            "Ceph returned an OSD tree without any OSD".into(),
        ));
    }
    Ok(c)
}

fn strings(raw: &str) -> Vec<String> {
    serde_json::from_str(raw).unwrap_or_default()
}

async fn observe(d: &Arc<dyn StorageDriver>, r: &Replacement, stage: Stage) -> AppResult<Observed> {
    let c = read_cluster(d).await?;
    let osds = tree_osds(&c.tree);
    let me = osds.iter().find(|o| o.0 == r.osd_id);
    let disk = disk_of(r.osd_id, &c.metadata, &c.devices, &c.tree);
    let ids = strings(&r.device_ids);
    let mut o = Observed {
        exists: me.is_some(),
        up: me.is_some_and(|o| o.1),
        same_disk: disk.host.as_deref() == Some(r.host.as_str())
            && disk.devices == strings(&r.devices)
            && (ids.is_empty() || disk.device_ids.is_empty() || disk.device_ids == ids),
        ..Observed::default()
    };
    if stage == Stage::MarkOut && o.exists {
        let v = ask(d.ceph_osd_ok_to_stop(&[r.osd_id])).await?;
        o.ok_to_stop = v["ok_to_stop"].as_bool();
        // An OSD that is already out moves no more data.
        if me.is_some_and(|o| o.2) {
            let status = ask(d.ceph_status()).await?;
            o.blockers = out_blockers(&status)
                .ok_or_else(|| AppError::Unavailable("Ceph returned no health report".into()))?;
        }
    }
    if matches!(stage, Stage::Drain | Stage::StopDaemons | Stage::Purge) && o.exists {
        let v = ask(d.ceph_osd_safe_to_destroy(r.osd_id)).await?;
        o.safe_to_destroy = v["safe_to_destroy"].as_bool();
    }
    if stage == Stage::Verify {
        let baseline: Vec<i64> = serde_json::from_str(&r.baseline).unwrap_or_default();
        o.new_osd = osds
            .iter()
            .filter(|(id, up, is_in)| *up && *is_in && (*id == r.osd_id || !baseline.contains(id)))
            .map(|o| o.0)
            // The same source as `r.host`: a CRUSH host name can differ from the node's name.
            .find(|id| {
                disk_of(*id, &c.metadata, &c.devices, &c.tree)
                    .host
                    .as_deref()
                    == Some(r.host.as_str())
            });
    }
    Ok(o)
}

/// The text of each step: what it does, and the commands the administrator runs by hand.
fn instructions(stage: Stage, r: &Replacement, ns: &str) -> Value {
    let (osd, host) = (r.osd_id, r.host.as_str());
    let devices = strings(&r.devices).join(", ");
    let ids = strings(&r.device_ids);
    let serial = if ids.is_empty() {
        "Ceph reported no device id, so identify the drive by hand".to_string()
    } else {
        format!("Ceph device id {}", ids.join(", "))
    };
    let (summary, commands): (String, Vec<String>) = match stage {
        Stage::MarkOut => (
            format!("Atlas runs `ceph osd out {osd}` so Ceph moves its data elsewhere."),
            vec![],
        ),
        Stage::Drain => (
            format!(
                "Wait until Ceph reports osd.{osd} safe to destroy, then advance. Follow progress \
                 with `ceph status`."
            ),
            vec![],
        ),
        Stage::StopDaemons => (
            "Stop the Rook operator so it does not re-create the OSD, then stop the OSD. Run \
             these, then advance once the OSD reports down."
                .into(),
            vec![
                format!("kubectl -n {ns} scale deployment rook-ceph-operator --replicas=0"),
                format!("kubectl -n {ns} scale deployment rook-ceph-osd-{osd} --replicas=0"),
            ],
        ),
        Stage::Purge => (
            format!(
                "Atlas runs `ceph osd purge {osd}`. This cannot be undone. The disk is not touched."
            ),
            vec![],
        ),
        Stage::SwapDisk => (
            format!(
                "By hand, on host {host}: delete the old deployment, replace the disk behind \
                 {devices} ({serial}; names can change after a reboot), and check the new disk is \
                 empty. Atlas never wipes a disk; if it must \
                 be wiped, check the device twice and follow Rook's teardown guide. If the \
                 CephCluster lists devices or uses a filter, update it for the new disk. A \
                 separate DB device may still hold the old OSD's volume; clean only that volume. \
                 Then start the operator and advance."
            ),
            vec![
                format!("kubectl -n {ns} delete deployment rook-ceph-osd-{osd}"),
                format!("kubectl -n {ns} scale deployment rook-ceph-operator --replicas=1"),
            ],
        ),
        Stage::Verify => (
            format!(
                "Wait for Rook to create an OSD on {host} (it may reuse id {osd}), then advance. \
                 If none appears, delete the operator pod."
            ),
            vec!["ceph osd tree".into()],
        ),
        Stage::Completed => (
            "Replacement finished. Ceph backfills the new OSD.".into(),
            vec![],
        ),
        Stage::Aborted => ("Replacement aborted.".into(), vec![]),
    };
    json!({ "summary": summary, "commands": commands })
}

fn record_json(r: &Replacement) -> Value {
    json!({
        "id": r.id,
        "osd_id": r.osd_id,
        "host": r.host,
        "devices": strings(&r.devices),
        "device_ids": strings(&r.device_ids),
        "stage": r.stage,
        "active": r.active,
        "created_by": r.created_by,
        "created_at": r.created_at,
        "updated_at": r.updated_at,
    })
}

/// Admin and platform only, reads included.
fn require_admin(s: &AppState, actor: &Actor) -> AppResult<()> {
    crate::auth::require_role(s.config.auth_required, actor, crate::auth::ROLE_ADMIN)?;
    super::util::require_platform(s, actor, "replace OSDs")
}

async fn audit(s: &AppState, actor: &Actor, step: &str, r: &Replacement, status: &str, why: &str) {
    let _ = atlas_inventory::audit::record(
        &s.pool,
        None,
        &actor.id,
        &format!("ceph.osd.replace.{step}"),
        "osd",
        &r.osd_id.to_string(),
        status,
        Some(json!({ "replacement": r.id, "host": r.host, "devices": strings(&r.devices) })),
        (!why.is_empty()).then(|| json!({ "reason": why })),
    )
    .await;
}

/// Rook's PVC-based clusters follow a different procedure, which this flow does not cover.
async fn refuse_pvc_based(s: &AppState) -> AppResult<()> {
    let real = matches!(s.config.ceph_driver_mode, CephDriverMode::Real);
    let Some(k8s) = s.k8s.as_ref() else {
        if real {
            return Err(AppError::Unavailable(
                "no Kubernetes connection, so the CephCluster cannot be checked".into(),
            ));
        }
        return Ok(());
    };
    let spec = k8s
        .get_cr_spec(
            atlas_driver_k8s::rook::ROOK_GROUP,
            atlas_driver_k8s::rook::ROOK_VERSION,
            "CephCluster",
            &s.config.rook_namespace,
            &s.config.rook_cluster_name,
        )
        .await
        .map_err(|e| AppError::Unavailable(format!("cannot read the CephCluster: {e}")))?;
    let spec = spec.ok_or_else(|| {
        AppError::Conflict(format!(
            "CephCluster {}/{} was not found; this flow only covers Rook clusters",
            s.config.rook_namespace, s.config.rook_cluster_name
        ))
    })?;
    let pvc_based = spec["storage"]["storageClassDeviceSets"]
        .as_array()
        .is_some_and(|a| !a.is_empty());
    if pvc_based {
        return Err(AppError::Conflict(
            "this CephCluster uses storageClassDeviceSets (PVC-based OSDs); follow Rook's \
             PVC-based OSD removal by hand"
                .into(),
        ));
    }
    Ok(())
}

struct Plan {
    disk: Disk,
    host: String,
    baseline: Vec<i64>,
    up: bool,
    ok_to_stop: bool,
}

async fn plan_for(s: &AppState, osd: i64) -> AppResult<Plan> {
    refuse_pvc_based(s).await?;
    let d = driver(s)?;
    let c = read_cluster(&d).await?;
    let osds = tree_osds(&c.tree);
    let (_, up, _) = *osds
        .iter()
        .find(|o| o.0 == osd)
        .ok_or_else(|| AppError::NotFound(format!("osd.{osd}")))?;
    let disk = disk_of(osd, &c.metadata, &c.devices, &c.tree);
    let host = disk.host.clone().ok_or_else(|| {
        AppError::Conflict(format!("Ceph does not say which host osd.{osd} is on"))
    })?;
    if disk.devices.is_empty() {
        return Err(AppError::Conflict(format!(
            "Ceph does not say which device osd.{osd} uses"
        )));
    }
    let shared: BTreeSet<i64> = osds
        .iter()
        .filter(|o| o.0 != osd)
        .filter(|o| {
            let other = disk_of(o.0, &c.metadata, &c.devices, &c.tree);
            other.host.as_deref() == Some(host.as_str())
                && other.devices.iter().any(|x| disk.devices.contains(x))
        })
        .map(|o| o.0)
        .collect();
    if !shared.is_empty() {
        return Err(AppError::Conflict(format!(
            "the data device of osd.{osd} also serves OSDs {shared:?}; this flow handles one OSD \
             per disk"
        )));
    }
    let ok = ask(d.ceph_osd_ok_to_stop(&[osd])).await?;
    Ok(Plan {
        disk,
        host,
        baseline: osds.iter().map(|o| o.0).collect(),
        up,
        ok_to_stop: ok["ok_to_stop"].as_bool().unwrap_or(false),
    })
}

fn start_phrase(osd: i64, host: &str) -> String {
    format!("replace osd.{osd} on {host}")
}

#[derive(Debug, Deserialize)]
pub(crate) struct PlanQuery {
    osd_id: i64,
}

/// `GET /osd-replacements/plan?osd_id=N`: which OSD, host and device would be affected. Read-only.
pub(crate) async fn plan_osd_replacement(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Query(q): Query<PlanQuery>,
) -> AppResult<Json<Value>> {
    require_admin(&s, &actor)?;
    let p = plan_for(&s, q.osd_id).await?;
    Ok(Json(json!({
        "osd_id": q.osd_id,
        "host": p.host,
        "devices": p.disk.devices,
        "device_ids": p.disk.device_ids,
        "up": p.up,
        "ok_to_stop": p.ok_to_stop,
        "confirm_phrase": start_phrase(q.osd_id, &p.host),
    })))
}

/// `GET /osd-replacements`: newest first.
pub(crate) async fn list_osd_replacements(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> AppResult<Json<Value>> {
    require_admin(&s, &actor)?;
    let all = store::list(&s.pool).await?;
    Ok(Json(json!(all.iter().map(record_json).collect::<Vec<_>>())))
}

#[derive(Debug, Deserialize)]
pub(crate) struct StartBody {
    osd_id: i64,
    #[serde(default)]
    confirm: String,
}

/// `POST /osd-replacements`: record a replacement. Changes nothing in the cluster.
pub(crate) async fn start_osd_replacement(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<StartBody>,
) -> AppResult<(StatusCode, Json<Value>)> {
    require_admin(&s, &actor)?;
    let p = plan_for(&s, body.osd_id).await?;
    let phrase = start_phrase(body.osd_id, &p.host);
    if body.confirm != phrase {
        return Err(AppError::Validation(format!(
            "type \"{phrase}\" in confirm to start this replacement"
        )));
    }
    let r = Replacement {
        id: format!("osdr_{}", ids::job_id()),
        osd_id: body.osd_id,
        host: p.host,
        devices: json!(p.disk.devices).to_string(),
        device_ids: json!(p.disk.device_ids).to_string(),
        baseline: json!(p.baseline).to_string(),
        stage: Stage::MarkOut.as_str().into(),
        active: true,
        created_by: actor.id.clone(),
        created_at: String::new(),
        updated_at: String::new(),
    };
    if !store::insert(&s.pool, &r).await? {
        audit(
            &s,
            &actor,
            "start",
            &r,
            "refused",
            "another replacement is running",
        )
        .await;
        return Err(AppError::Conflict(
            "another OSD replacement is running; finish or abort it first".into(),
        ));
    }
    audit(&s, &actor, "start", &r, "ok", "").await;
    let saved = load(&s, &r.id).await?;
    Ok((StatusCode::CREATED, Json(record_json(&saved))))
}

async fn load(s: &AppState, id: &str) -> AppResult<Replacement> {
    store::get(&s.pool, id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("osd replacement {id}")))
}

/// `GET /osd-replacements/{id}`: the record, the current step and whether it may run now.
pub(crate) async fn get_osd_replacement(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Value>> {
    require_admin(&s, &actor)?;
    let r = load(&s, &id).await?;
    let stage = Stage::parse(&r.stage)?;
    let mut out = record_json(&r);
    let mut next = instructions(stage, &r, &s.config.rook_namespace);
    next["step"] = json!(stage.as_str());
    next["kind"] = json!(stage.kind());
    next["confirm_phrase"] = json!(stage.confirm_phrase(r.osd_id));
    out["next"] = next;
    if r.active {
        let checked = match driver(&s) {
            Ok(d) => observe(&d, &r, stage).await,
            Err(e) => Err(e),
        };
        // Do not offer the stop commands once Ceph no longer says the data is elsewhere.
        let safe = matches!(&checked, Ok(o) if o.same_disk && o.safe_to_destroy == Some(true));
        if stage == Stage::StopDaemons && !safe {
            out["next"]["commands"] = json!([]);
        }
        out["check"] = match checked {
            Ok(o) => match gate(stage, r.osd_id, &o) {
                Ok(()) => json!({ "ready": true, "new_osd": o.new_osd }),
                Err(reason) => json!({ "ready": false, "reason": reason }),
            },
            Err(e) => json!({ "ready": false, "reason": e.to_string() }),
        };
    }
    Ok(Json(out))
}

#[derive(Debug, Deserialize)]
pub(crate) struct AdvanceBody {
    /// The step the caller saw, so a repeated request cannot run the following one.
    step: String,
    #[serde(default)]
    confirm: String,
}

/// `POST /osd-replacements/{id}/advance`: run or acknowledge the current step, if Ceph allows it.
pub(crate) async fn advance_osd_replacement(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<AdvanceBody>,
) -> AppResult<Json<Value>> {
    require_admin(&s, &actor)?;
    let one = ADVANCING
        .try_lock()
        .map_err(|_| AppError::Conflict("a replacement step is already running".into()))?;
    // On its own task: a client that disconnects must not kill a command half way or leave it
    // unrecorded.
    tokio::spawn(async move {
        let _one = one;
        advance(s, actor, id, body).await
    })
    .await
    .map_err(|e| AppError::Internal(e.to_string()))?
    .map(Json)
}

async fn advance(s: AppState, actor: Actor, id: String, body: AdvanceBody) -> AppResult<Value> {
    let r = load(&s, &id).await?;
    let stage = Stage::parse(&r.stage)?;
    if !r.active {
        return Err(AppError::Conflict("this replacement has ended".into()));
    }
    if body.step != stage.as_str() {
        return Err(AppError::Conflict(format!(
            "the current step is {}, not {}",
            stage.as_str(),
            body.step
        )));
    }
    if let Some(phrase) = stage.confirm_phrase(r.osd_id) {
        if body.confirm != phrase {
            return Err(AppError::Validation(format!(
                "type \"{phrase}\" in confirm to run this step"
            )));
        }
    }
    let d = driver(&s)?;
    // Asked here, immediately before the command, not when the page was loaded.
    let o = observe(&d, &r, stage).await?;
    if let Err(reason) = gate(stage, r.osd_id, &o) {
        audit(&s, &actor, stage.as_str(), &r, "refused", &reason).await;
        return Err(AppError::Conflict(reason));
    }
    let destructive = match stage {
        Stage::MarkOut => true,
        Stage::Purge => o.exists,
        _ => false,
    };
    if destructive {
        audit(&s, &actor, stage.as_str(), &r, "started", "").await;
        let command = async {
            match stage {
                Stage::MarkOut => d.ceph_osd_out(r.osd_id).await,
                _ => d.ceph_osd_purge(r.osd_id).await,
            }
        };
        let ran = match tokio::time::timeout(COMMAND_TIMEOUT, command).await {
            Ok(ran) => ran.map_err(|e| e.to_string()),
            Err(_) => Err("the command did not finish in time; check `ceph osd tree`".into()),
        };
        if let Err(e) = ran {
            audit(&s, &actor, stage.as_str(), &r, "error", &e).await;
            return Err(AppError::Driver(e));
        }
    }
    let next = stage.next();
    let finished = next == Stage::Completed;
    // Audited before the stage is recorded, so a command that ran is never missing from the log.
    audit(&s, &actor, stage.as_str(), &r, "ok", "").await;
    if !store::set_stage(&s.pool, &id, stage.as_str(), next.as_str(), finished).await? {
        return Err(AppError::Conflict(format!(
            "the replacement changed while step {} ran; reload it and check `ceph osd tree`",
            stage.as_str()
        )));
    }
    Ok(record_json(&load(&s, &id).await?))
}

#[derive(Debug, Deserialize)]
pub(crate) struct AbortBody {
    #[serde(default)]
    confirm: String,
}

/// `POST /osd-replacements/{id}/abort`: stop tracking it. Undoes nothing; the answer says what is
/// left to do by hand.
pub(crate) async fn abort_osd_replacement(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<AbortBody>,
) -> AppResult<Json<Value>> {
    require_admin(&s, &actor)?;
    let _one = ADVANCING
        .try_lock()
        .map_err(|_| AppError::Conflict("a replacement step is already running".into()))?;
    let r = load(&s, &id).await?;
    let stage = Stage::parse(&r.stage)?;
    let phrase = format!("abort osd.{}", r.osd_id);
    if body.confirm != phrase {
        return Err(AppError::Validation(format!(
            "type \"{phrase}\" in confirm to abort"
        )));
    }
    if !r.active
        || !store::set_stage(&s.pool, &id, stage.as_str(), Stage::Aborted.as_str(), true).await?
    {
        return Err(AppError::Conflict("this replacement has ended".into()));
    }
    audit(&s, &actor, "abort", &r, "ok", stage.as_str()).await;
    let left = match stage {
        Stage::MarkOut => "Nothing was changed.".to_string(),
        Stage::Drain => format!(
            "osd.{0} is still out. `ceph osd in {0}` returns it.",
            r.osd_id
        ),
        Stage::StopDaemons | Stage::Purge => format!(
            "osd.{0} may be out and stopped (check `ceph osd tree`: if it is absent, it was \
             purged). Scale rook-ceph-osd-{0} and rook-ceph-operator back \
             to 1 replica, then `ceph osd in {0}`.",
            r.osd_id
        ),
        _ => format!(
            "osd.{} is already purged. Finish the disk swap by hand and make sure \
             rook-ceph-operator has 1 replica.",
            r.osd_id
        ),
    };
    let mut out = record_json(&load(&s, &id).await?);
    out["left_to_do"] = json!(left);
    Ok(Json(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn safe() -> Observed {
        Observed {
            exists: true,
            up: false,
            same_disk: true,
            ok_to_stop: Some(true),
            safe_to_destroy: Some(true),
            blockers: Vec::new(),
            new_osd: None,
        }
    }

    #[test]
    fn a_full_or_unavailable_cluster_is_not_given_more_to_move() {
        let status = json!({ "health": { "checks": { "OSD_NEARFULL": {}, "OSD_DOWN": {} } } });
        assert_eq!(out_blockers(&status).unwrap(), vec!["OSD_NEARFULL"]);
        assert_eq!(out_blockers(&json!({ "health": {} })), None);
        let o = Observed {
            blockers: vec!["OSD_NEARFULL".into()],
            ..safe()
        };
        assert!(gate(Stage::MarkOut, 3, &o).is_err());
    }

    #[test]
    fn a_stray_osd_still_exists() {
        let tree = json!({ "nodes": [],
            "stray": [{ "id": 3, "type": "osd", "status": "down", "reweight": 0.0 }] });
        assert_eq!(tree_osds(&tree), vec![(3, false, false)]);
    }

    #[test]
    fn mark_out_needs_ok_to_stop() {
        assert!(gate(Stage::MarkOut, 3, &safe()).is_ok());
        for answer in [Some(false), None] {
            let o = Observed {
                ok_to_stop: answer,
                ..safe()
            };
            assert!(gate(Stage::MarkOut, 3, &o).is_err());
        }
    }

    #[test]
    fn draining_stopping_and_purging_need_safe_to_destroy() {
        for stage in [Stage::Drain, Stage::StopDaemons, Stage::Purge] {
            for answer in [Some(false), None] {
                let o = Observed {
                    safe_to_destroy: answer,
                    ..safe()
                };
                assert!(gate(stage, 3, &o).is_err(), "{stage:?}");
            }
        }
    }

    #[test]
    fn an_up_osd_is_never_purged_and_a_moved_one_is_never_touched() {
        let up = Observed { up: true, ..safe() };
        assert!(gate(Stage::Purge, 3, &up).is_err());
        assert!(gate(Stage::StopDaemons, 3, &up).is_err());
        let moved = Observed {
            same_disk: false,
            ..safe()
        };
        for stage in [Stage::MarkOut, Stage::Purge] {
            assert!(gate(stage, 3, &moved).is_err());
        }
    }

    #[test]
    fn only_the_purge_step_resumes_when_the_osd_is_already_gone() {
        let gone = Observed::default();
        assert!(gate(Stage::Purge, 3, &gone).is_ok());
        for stage in [Stage::MarkOut, Stage::Drain, Stage::StopDaemons] {
            assert!(gate(stage, 3, &gone).is_err());
        }
        assert!(gate(Stage::Verify, 3, &gone).is_err());
        assert!(gate(Stage::Completed, 3, &safe()).is_err());
    }

    #[test]
    fn the_data_device_is_preferred_over_the_db_device() {
        let meta = json!([{ "id": 1, "hostname": "h", "devices": "nvme0n1,sdb",
                            "bluestore_bdev_devices": "sdb" }]);
        let ls = json!([
            { "devid": "DB", "daemons": ["osd.1"], "location": [{ "dev": "nvme0n1" }] },
            { "devid": "DATA", "daemons": ["osd.1"], "location": [{ "dev": "sdb" }] },
        ]);
        let d = disk_of(1, &meta, &ls, &json!({}));
        assert_eq!(d.devices, vec!["sdb"]);
        assert_eq!(d.device_ids, vec!["DATA"]);
    }
}
