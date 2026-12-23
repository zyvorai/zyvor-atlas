// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Explainable, read-only ransomware-pattern assessment for one workload's activity window.
//!
//! The caller (a gateway, the I/O sensor, a SIEM) supplies per-interval activity samples; Atlas
//! scores the latest interval against a median/MAD baseline of the earlier ones plus a few
//! absolute tells (mass renames, high-entropy rewrites). The verdict never executes anything
//! (`can_execute: false`): it names the next step, e.g. `POST /snapshots/{id}/lock`.

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    Extension, Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use atlas_api_types::{BlockChangeOptions, BlockChangeSample, CreateSnapshotRequest};

use crate::auth::Actor;
use crate::state::AppState;
use atlas_common::{AppError, AppResult};

/// Intervals needed before the baseline is trusted.
const MIN_BASELINE: usize = 6;
const MAX_SAMPLES: usize = 10_000;

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Sample {
    /// Bytes written in the interval.
    bytes_written: f64,
    /// Files created or overwritten in the interval.
    files_modified: f64,
    /// Files renamed in the interval (ransomware appends extensions).
    files_renamed: f64,
    /// Files deleted in the interval.
    files_deleted: f64,
    /// Share (0..=1) of written blocks that look encrypted/compressed (Shannon entropy > 7.5).
    high_entropy_ratio: f64,
}

#[derive(Debug, Deserialize)]
pub(crate) struct AssessRequest {
    workload: String,
    /// Oldest first; the last sample is the one being judged.
    samples: Vec<Sample>,
    /// 0.5 (quiet) … 2.0 (twitchy); default 1.0.
    #[serde(default = "one")]
    sensitivity: f64,
}

fn one() -> f64 {
    1.0
}

#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct Signal {
    name: &'static str,
    score: f64,
    detail: String,
}

#[derive(Debug, Serialize, PartialEq)]
pub(crate) struct Assessment {
    workload: String,
    model: &'static str,
    /// `insufficient_data` | `normal` | `suspicious` | `likely_ransomware`.
    verdict: &'static str,
    risk_score: f64,
    signals: Vec<Signal>,
    recommended_actions: Vec<&'static str>,
    can_execute: bool,
}

fn median(v: &[f64]) -> f64 {
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    match s.len() {
        0 => 0.0,
        n if n % 2 == 0 => (s[n / 2 - 1] + s[n / 2]) / 2.0,
        n => s[n / 2],
    }
}

/// Robust z-score of `current` against `baseline`; a flat baseline falls back to a relative change.
fn robust_score(baseline: &[f64], current: f64) -> f64 {
    let med = median(baseline);
    let mad = median(&baseline.iter().map(|x| (x - med).abs()).collect::<Vec<_>>());
    if mad > f64::EPSILON {
        0.674_489_75 * (current - med) / mad
    } else {
        (current - med) / med.abs().max(1.0)
    }
}

fn finite(s: &Sample) -> bool {
    [
        s.bytes_written,
        s.files_modified,
        s.files_renamed,
        s.files_deleted,
        s.high_entropy_ratio,
    ]
    .iter()
    .all(|x| x.is_finite() && *x >= 0.0)
        && s.high_entropy_ratio <= 1.0
}

pub(crate) fn assess(req: &AssessRequest) -> Assessment {
    let mut a = Assessment {
        workload: req.workload.clone(),
        model: "ransomware_mad_entropy_v1",
        verdict: "insufficient_data",
        risk_score: 0.0,
        signals: vec![],
        recommended_actions: vec![],
        can_execute: false,
    };
    if req.samples.len() <= MIN_BASELINE {
        return a;
    }
    let (cur, base) = req.samples.split_last().expect("checked length");
    let k = req.sensitivity.clamp(0.5, 2.0);
    let col = |f: fn(&Sample) -> f64| base.iter().map(f).collect::<Vec<_>>();

    // Each signal contributes 0..=1; the weights sum to 1.
    let mut push = |name: &'static str, weight: f64, raw: f64, scale: f64, detail: String| {
        let score = (raw * k / scale).clamp(0.0, 1.0);
        a.risk_score += weight * score;
        if score > 0.0 {
            a.signals.push(Signal {
                name,
                score,
                detail,
            });
        }
    };
    let z = robust_score(&col(|s| s.files_modified), cur.files_modified);
    push(
        "file_modification_burst",
        0.25,
        z,
        8.0,
        format!("{} files modified, robust z = {z:.1}", cur.files_modified),
    );
    let z = robust_score(&col(|s| s.files_renamed), cur.files_renamed);
    push(
        "mass_rename",
        0.25,
        z,
        8.0,
        format!("{} files renamed, robust z = {z:.1}", cur.files_renamed),
    );
    let z = robust_score(&col(|s| s.files_deleted), cur.files_deleted);
    push(
        "mass_delete",
        0.1,
        z,
        8.0,
        format!("{} files deleted, robust z = {z:.1}", cur.files_deleted),
    );
    let z = robust_score(&col(|s| s.bytes_written), cur.bytes_written);
    push(
        "write_volume_burst",
        0.1,
        z,
        8.0,
        format!("{} bytes written, robust z = {z:.1}", cur.bytes_written),
    );
    // Entropy is absolute: encrypted data is near-random whatever this workload normally writes,
    // but only counts when it is new relative to the baseline's own typical share.
    let base_entropy = median(&col(|s| s.high_entropy_ratio));
    let raw = (cur.high_entropy_ratio - base_entropy).max(0.0);
    push(
        "high_entropy_writes",
        0.3,
        raw,
        0.5,
        format!(
            "{:.0}% of written blocks look encrypted (baseline {:.0}%)",
            cur.high_entropy_ratio * 100.0,
            base_entropy * 100.0
        ),
    );
    a.risk_score = (a.risk_score * 100.0).round() / 100.0;

    // Entropy plus at least one behavioural tell is what separates ransomware from a backup or
    // media ingest, which are also bursty.
    let has = |n: &str| a.signals.iter().any(|s| s.name == n && s.score >= 0.5);
    let behavioural = has("file_modification_burst") || has("mass_rename") || has("mass_delete");
    a.verdict = if a.risk_score >= 0.6 && has("high_entropy_writes") && behavioural {
        "likely_ransomware"
    } else if a.risk_score >= 0.35 {
        "suspicious"
    } else {
        "normal"
    };
    a.recommended_actions = match a.verdict {
        "likely_ransomware" => vec![
            "Take and retention-lock a snapshot now (POST /snapshots/{id}/lock) before more data is overwritten",
            "Isolate the writing client or pause its share",
            "Do not delete older snapshots; restore from the last snapshot taken before the burst",
        ],
        "suspicious" => vec![
            "Take a retention-locked snapshot as a precaution",
            "Check whether a backup, migration or ingest job explains the burst",
        ],
        _ => vec![],
    };
    a
}

/// `POST /ai/ransomware/assess` — score one workload's recent activity. Read-only.
pub(crate) async fn ai_ransomware_assess(
    Extension(actor): Extension<Actor>,
    State(s): State<AppState>,
    Json(req): Json<AssessRequest>,
) -> AppResult<Json<Assessment>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    if req.workload.trim().is_empty() {
        return Err(AppError::Validation("workload is required".into()));
    }
    if req.samples.len() > MAX_SAMPLES || !req.samples.iter().all(finite) {
        return Err(AppError::Validation(format!(
            "samples must be at most {MAX_SAMPLES} finite, non-negative values \
             (high_entropy_ratio within 0..=1)"
        )));
    }
    if !(0.5..=2.0).contains(&req.sensitivity) {
        return Err(AppError::Validation(
            "sensitivity must be between 0.5 and 2.0".into(),
        ));
    }
    Ok(Json(assess(&req)))
}

/// Volume → (its tenant, the native driver, the samples the node recorded for it).
async fn volume_activity(
    s: &AppState,
    actor: &Actor,
    id: &str,
) -> AppResult<(
    String,
    String,
    std::sync::Arc<dyn atlas_driver_core::StorageDriver>,
    Vec<Sample>,
)> {
    let vol = atlas_inventory::get_volume(&s.pool, id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("volume {id}")))?;
    let tenant = atlas_inventory::volume_tenant(&s.pool, id).await?;
    crate::auth::require_tenant(
        s.config.auth_required,
        actor,
        &tenant,
        format!("volume {id}"),
    )?;
    let driver = super::volumes::native_driver_for_volume(s, id)
        .await?
        .ok_or_else(|| {
            AppError::Validation("ransomware activity is tracked on atlas-native only".into())
        })?;
    let native = vol
        .backend_native_id
        .clone()
        .unwrap_or_else(|| id.to_string());
    let raw = driver
        .filesystem_activity(&native)
        .await
        .map_err(super::volumes::driver_error)?;
    let samples = raw
        .into_iter()
        .map(serde_json::from_value::<Sample>)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| AppError::Driver(format!("bad activity sample from the node: {e}")))?;
    Ok((tenant, native, driver, samples))
}

/// `GET /volumes/{id}/ransomware` — assess a filesystem volume from the node's recorded
/// activity. Read-only.
pub(crate) async fn volume_ransomware(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> AppResult<Json<Assessment>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_OPERATOR)?;
    let (_, _, _, samples) = volume_activity(&s, &actor, &id).await?;
    Ok(Json(assess(&AssessRequest {
        workload: id,
        samples,
        sensitivity: 1.0,
    })))
}

#[derive(Debug, Deserialize, Default)]
pub(crate) struct ProtectBody {
    /// How long the protective snapshot is locked; 1 hour to 7 days (default 24 hours), kept short
    /// because a false positive still pins that capacity.
    retain_secs: Option<u64>,
}

const MIN_PROTECT_SECS: u64 = 3600;
const MAX_PROTECT_SECS: u64 = 7 * 24 * 3600;

/// `POST /volumes/{id}/ransomware/protect` — admin. Re-assesses on the server (the client's view is
/// never trusted) and, if the verdict is `suspicious` or `likely_ransomware`, takes a snapshot and
/// retention-locks it. Does nothing, with 409, when activity looks normal.
pub(crate) async fn protect_volume(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    body: Option<Json<ProtectBody>>,
) -> AppResult<(StatusCode, Json<Value>)> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_ADMIN)?;
    let secs = body.and_then(|b| b.0.retain_secs).unwrap_or(24 * 3600);
    if !(MIN_PROTECT_SECS..=MAX_PROTECT_SECS).contains(&secs) {
        return Err(AppError::Validation(format!(
            "retain_secs must be between {MIN_PROTECT_SECS} and {MAX_PROTECT_SECS}"
        )));
    }
    let out = protect(&s, &actor, &id, secs, &["suspicious", "likely_ransomware"]).await?;
    Ok((StatusCode::CREATED, Json(out)))
}

/// Assesses `id` and, when the verdict is one of `act_on`, takes a snapshot and retention-locks it.
async fn protect(
    s: &AppState,
    actor: &Actor,
    id: &str,
    secs: u64,
    act_on: &[&str],
) -> AppResult<Value> {
    let (tenant, native, driver, samples) = volume_activity(s, actor, id).await?;
    let verdict = assess(&AssessRequest {
        workload: id.to_string(),
        samples,
        sensitivity: 1.0,
    });
    if !act_on.contains(&verdict.verdict) {
        return Err(AppError::Conflict(format!(
            "activity on {id} is {}; nothing to protect",
            verdict.verdict
        )));
    }
    let name = format!(
        "ransomware-guard-{}",
        chrono::Utc::now().format("%Y%m%dT%H%M%SZ")
    );
    let snap = driver
        .create_snapshot(CreateSnapshotRequest {
            volume_id: native,
            name: name.clone(),
        })
        .await
        .map_err(super::volumes::driver_error)?;
    atlas_inventory::snapshots::insert_snapshot(
        &s.pool,
        &snap.snapshot_id,
        &tenant,
        id,
        &name,
        Some(&snap.backend_native_id),
        "crash",
        "ready",
    )
    .await?;
    let until = driver
        .lock_snapshot(&snap.backend_native_id, secs)
        .await
        .map_err(super::volumes::driver_error)?;
    super::volumes::record_locked_until(s, &snap.snapshot_id, until).await;
    super::volumes::audit(
        s,
        Some(&tenant),
        actor,
        "snapshot.ransomware_guard",
        "volume",
        id,
        Some(json!({
            "snapshot_id": snap.snapshot_id,
            "retain_until_unix": until,
            "verdict": verdict.verdict,
            "risk_score": verdict.risk_score,
        })),
    )
    .await;
    Ok(json!({
        "snapshot_id": snap.snapshot_id,
        "retain_until_unix": until,
        "assessment": verdict,
    }))
}

/// Opt-in (`ATLAS_RANSOMWARE_AUTOPROTECT=1`): every `ATLAS_RANSOMWARE_INTERVAL_SECS` (default 60)
/// check each native filesystem volume and, on a `likely_ransomware` verdict only, take and
/// lock a snapshot for 24 hours. At most one per volume per `COOLDOWN` so a long attack (or a
/// false positive) cannot pin unbounded capacity.
pub fn spawn_autoprotect(s: AppState) {
    // Case-insensitive, so `TRUE` does not silently leave protection off. An unrecognised value
    // stays off: this worker creates retention-locked snapshots, which cannot be undone.
    if !std::env::var("ATLAS_RANSOMWARE_AUTOPROTECT")
        .is_ok_and(|v| atlas_common::config::parse_bool(&v) == Some(true))
    {
        return;
    }
    let every = std::env::var("ATLAS_RANSOMWARE_INTERVAL_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|v| *v >= 10)
        .unwrap_or(60);
    tracing::info!(every_secs = every, "ransomware auto-protect enabled");
    tokio::spawn(async move {
        let actor = Actor {
            id: "system:ransomware-guard".into(),
            role: "admin".into(),
            tenant_id: "global".into(),
            tools: Vec::new(),
            scope: None,
            workspace_bytes: None,
            jti: String::new(),
        };
        let mut last: std::collections::HashMap<String, std::time::Instant> = Default::default();
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(every));
        loop {
            tick.tick().await;
            let Ok(vols) = atlas_inventory::list_volumes(&s.pool).await else {
                continue;
            };
            for v in vols {
                if v.kind != atlas_api_types::VolumeKind::Filesystem
                    || last.get(&v.id).is_some_and(|t| t.elapsed() < COOLDOWN)
                {
                    continue;
                }
                match protect(&s, &actor, &v.id, 24 * 3600, &["likely_ransomware"]).await {
                    Ok(out) => {
                        tracing::warn!(volume = %v.id, snapshot = %out["snapshot_id"], "ransomware pattern: locked snapshot taken");
                        last.insert(v.id.clone(), std::time::Instant::now());
                    }
                    // Not native, normal activity, or no history yet: nothing to do.
                    Err(
                        AppError::Conflict(_) | AppError::Validation(_) | AppError::NotFound(_),
                    ) => {}
                    Err(e) => tracing::warn!(volume = %v.id, error = %e, "ransomware check failed"),
                }
            }
        }
    });
}

const COOLDOWN: std::time::Duration = std::time::Duration::from_secs(6 * 3600);

/// Least data entropy must have been measured on before it says anything.
const MIN_SCORED_BYTES: u64 = 1 << 20;
/// Share of measured data that looks encrypted or compressed at which a change is suspicious.
const SUSPICIOUS_ENTROPY_SHARE: f64 = 0.5;
const MAX_EXAMINE_BYTES: u64 = 4 << 30;
const MAX_READ_BYTES: u64 = 64 << 30;
const MAX_SCAN_SECS: u64 = 900;

#[derive(Debug, Serialize)]
pub(crate) struct BlockAssessment {
    workload: String,
    model: &'static str,
    /// `complete` (every changed byte was examined) | `partial`.
    status: &'static str,
    /// `insufficient_data` | `normal` | `suspicious`. Never `likely_ransomware`: a block volume
    /// shows no renames or deletes, and encrypted data looks the same as compressed data.
    verdict: &'static str,
    risk_score: f64,
    signals: Vec<Signal>,
    /// Examined share of the changed data; `None` when the size of the change is unknown.
    coverage: Option<f64>,
    sample: BlockChangeSample,
    recommended_actions: Vec<&'static str>,
    note: &'static str,
    can_execute: bool,
}

/// Score a sample of changed extents. `volume_bytes` is the provisioned size.
fn assess_block(workload: String, sample: BlockChangeSample, volume_bytes: u64) -> BlockAssessment {
    let share = if sample.scored_bytes == 0 {
        0.0
    } else {
        sample.high_entropy_bytes as f64 / sample.scored_bytes as f64
    };
    // Without the listing, what was read is only the least that changed.
    let changed = sample
        .changed_bytes
        .unwrap_or(sample.read_bytes)
        .saturating_add(sample.zeroed_bytes);
    let changed_share = if volume_bytes == 0 {
        0.0
    } else {
        (changed as f64 / volume_bytes as f64).min(1.0)
    };
    let enough = sample.scored_bytes >= MIN_SCORED_BYTES;
    let high = share >= SUSPICIOUS_ENTROPY_SHARE;
    let verdict = if enough && high {
        "suspicious"
    } else if !sample.complete || high {
        "insufficient_data"
    } else {
        "normal"
    };
    let entropy_score = if enough { share } else { 0.0 };
    let volume_score = (changed_share / 0.25).min(1.0);
    let mut signals = Vec::new();
    if share > 0.0 {
        signals.push(Signal {
            name: "high_entropy_changes",
            score: share,
            detail: format!(
                "{:.0}% of {} measured bytes look encrypted or compressed",
                share * 100.0,
                sample.scored_bytes
            ),
        });
    }
    if changed > 0 {
        signals.push(Signal {
            name: "change_volume",
            score: volume_score,
            detail: format!(
                "{changed} bytes changed ({} zeroed or discarded), {:.1}% of the volume",
                sample.zeroed_bytes,
                changed_share * 100.0
            ),
        });
    }
    let coverage = if sample.complete {
        Some(1.0)
    } else {
        sample
            .changed_bytes
            .filter(|t| *t > 0)
            .map(|t| (sample.examined_bytes as f64 / t as f64).min(1.0))
    };
    BlockAssessment {
        workload,
        model: "block_changed_extent_entropy_v1",
        status: if sample.complete {
            "complete"
        } else {
            "partial"
        },
        verdict,
        risk_score: ((0.7 * entropy_score + 0.3 * volume_score) * 100.0).round() / 100.0,
        signals,
        coverage,
        recommended_actions: if verdict == "suspicious" {
            vec![
                "Keep the earlier snapshot; do not delete or roll over it",
                "Check whether compression, guest-side encryption, a backup or a media ingest explains the change",
                "Verify the data by mounting a clone of the later snapshot",
            ]
        } else {
            vec![]
        },
        note: if sample.complete {
            "Entropy cannot tell encryption from compression."
        } else {
            "Partial: unexamined changes may contain anything. Entropy cannot tell encryption from compression."
        },
        sample,
        can_execute: false,
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct BlockQuery {
    from: String,
    to: String,
    max_bytes: Option<u64>,
    max_read_bytes: Option<u64>,
    max_secs: Option<u64>,
}

/// `GET /volumes/{id}/ransomware/block?from=&to=` — assess what changed between two RBD snapshots.
/// Read-only, but it reads volume data, so admin only.
pub(crate) async fn volume_block_ransomware(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Query(q): Query<BlockQuery>,
) -> AppResult<Json<BlockAssessment>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_ADMIN)?;
    let vol = atlas_inventory::get_volume(&s.pool, &id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("volume {id}")))?;
    let tenant = atlas_inventory::volume_tenant(&s.pool, &id).await?;
    crate::auth::require_tenant(
        s.config.auth_required,
        &actor,
        &tenant,
        format!("volume {id}"),
    )?;
    let unsupported =
        || AppError::Validation("block assessment needs a Ceph RBD volume".to_string());
    let native = vol
        .backend_native_id
        .as_deref()
        .filter(|n| n.starts_with("rbd:"))
        .ok_or_else(unsupported)?;
    let cluster_id = vol.cluster_id.as_deref().ok_or_else(unsupported)?;
    let cluster = atlas_inventory::get_cluster(&s.pool, cluster_id)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("cluster {cluster_id}")))?;
    let driver = s.drivers.get(&cluster.backend_id).ok_or_else(|| {
        AppError::Unavailable(format!("no driver for backend {}", cluster.backend_id))
    })?;
    let d = BlockChangeOptions::default();
    let opts = BlockChangeOptions {
        max_bytes: q
            .max_bytes
            .unwrap_or(d.max_bytes)
            .clamp(4096, MAX_EXAMINE_BYTES),
        max_read_bytes: q
            .max_read_bytes
            .unwrap_or(d.max_read_bytes)
            .clamp(4096, MAX_READ_BYTES),
        max_secs: q.max_secs.unwrap_or(d.max_secs).clamp(1, MAX_SCAN_SECS),
    };
    let sample = driver
        .sample_block_changes(native, &q.from, &q.to, opts)
        .await
        .map_err(|e| match e {
            atlas_driver_core::DriverError::NotImplemented(_) => unsupported(),
            e => super::volumes::driver_error(e),
        })?;
    let size = u64::try_from(vol.size_bytes).unwrap_or(0);
    Ok(Json(assess_block(id, sample, size)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(m: f64, r: f64, d: f64, e: f64) -> Sample {
        Sample {
            bytes_written: m * 4096.0,
            files_modified: m,
            files_renamed: r,
            files_deleted: d,
            high_entropy_ratio: e,
        }
    }

    fn req(mut samples: Vec<Sample>, last: Sample) -> AssessRequest {
        samples.push(last);
        AssessRequest {
            workload: "w".into(),
            samples,
            sensitivity: 1.0,
        }
    }

    fn quiet() -> Vec<Sample> {
        (0..10)
            .map(|i| sample(20.0 + f64::from(i % 3), 1.0, 1.0, 0.05))
            .collect()
    }

    /// Varied plain text: words picked pseudo-randomly from a small vocabulary.
    fn text(len: usize) -> Vec<u8> {
        const WORDS: [&str; 16] = [
            "invoice", "total", "customer", "order", "shipped", "pending", "amount", "date",
            "account", "report", "the", "of", "and", "paid", "region", "quarter",
        ];
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let mut out = Vec::with_capacity(len + 16);
        while out.len() < len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            out.extend_from_slice(WORDS[(x >> 32) as usize % WORDS.len()].as_bytes());
            out.push(b' ');
        }
        out.truncate(len);
        out
    }

    /// Put `data` in an export-diff stream, sample it as the driver does, and assess it.
    async fn judge(data: &[u8], max_bytes: u64) -> BlockAssessment {
        let mut stream = b"rbd diff v1\nw".to_vec();
        stream.extend_from_slice(&0u64.to_le_bytes());
        stream.extend_from_slice(&(data.len() as u64).to_le_bytes());
        stream.extend_from_slice(data);
        stream.push(b'e');
        let mut sample = BlockChangeSample {
            changed_bytes: Some(data.len() as u64),
            ..Default::default()
        };
        let opts = BlockChangeOptions {
            max_bytes,
            ..Default::default()
        };
        atlas_driver_ceph::changes::sample_export_diff(&mut stream.as_slice(), &mut sample, opts)
            .await
            .unwrap();
        assess_block("v".into(), sample, 1 << 30)
    }

    #[tokio::test]
    async fn really_encrypted_data_is_suspicious() {
        use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};

        let mut data = text(4 << 20);
        let before = judge(&data, 1 << 30).await;
        assert_eq!((before.verdict, before.status), ("normal", "complete"));

        let key = LessSafeKey::new(UnboundKey::new(&CHACHA20_POLY1305, &[7u8; 32]).unwrap());
        key.seal_in_place_append_tag(
            Nonce::assume_unique_for_key([1u8; 12]),
            Aad::empty(),
            &mut data,
        )
        .unwrap();
        let after = judge(&data, 1 << 30).await;
        assert_eq!(after.verdict, "suspicious", "{after:?}");
        assert!(!after.can_execute);

        let partial = judge(&data, 2 << 20).await;
        assert_eq!((partial.verdict, partial.status), ("suspicious", "partial"));
    }

    /// A known false positive: compression alone, no encryption, reads the same way.
    #[tokio::test]
    async fn compressed_data_is_a_false_positive() {
        use std::io::Write;

        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(&text(16 << 20)).unwrap();
        let data = enc.finish().unwrap();
        let a = judge(&data, 1 << 30).await;
        assert_eq!(a.verdict, "suspicious", "{a:?}");
    }

    #[test]
    fn a_partial_sample_that_saw_nothing_odd_is_not_called_normal() {
        let sample = BlockChangeSample {
            changed_bytes: Some(1 << 30),
            read_bytes: 4 << 20,
            examined_bytes: 4 << 20,
            scored_bytes: 4 << 20,
            ..Default::default()
        };
        let a = assess_block("v".into(), sample, 1 << 30);
        assert_eq!((a.verdict, a.status), ("insufficient_data", "partial"));
    }

    #[test]
    fn short_history_is_insufficient() {
        let r = req(quiet()[..3].to_vec(), sample(5000.0, 5000.0, 0.0, 0.99));
        assert_eq!(assess(&r).verdict, "insufficient_data");
    }

    #[test]
    fn steady_activity_is_normal() {
        let a = assess(&req(quiet(), sample(21.0, 1.0, 1.0, 0.05)));
        assert_eq!(a.verdict, "normal");
        assert!(a.recommended_actions.is_empty());
        assert!(!a.can_execute);
    }

    #[test]
    fn encrypt_and_rename_burst_is_flagged() {
        let a = assess(&req(quiet(), sample(4000.0, 3900.0, 10.0, 0.97)));
        assert_eq!(a.verdict, "likely_ransomware", "{a:?}");
        assert!(a.signals.iter().any(|s| s.name == "high_entropy_writes"));
        assert!(!a.recommended_actions.is_empty());
    }

    #[test]
    fn a_big_low_entropy_burst_is_not_ransomware() {
        // A backup or ingest job: bursty, but the data is not encrypted.
        let a = assess(&req(quiet(), sample(4000.0, 2.0, 0.0, 0.05)));
        assert_ne!(a.verdict, "likely_ransomware", "{a:?}");
    }

    #[test]
    fn high_entropy_alone_is_not_enough() {
        // A workload that starts writing compressed media, with no behavioural change.
        let a = assess(&req(quiet(), sample(21.0, 1.0, 1.0, 0.99)));
        assert_ne!(a.verdict, "likely_ransomware", "{a:?}");
    }

    #[test]
    fn a_noisy_baseline_does_not_alarm_on_normal_noise() {
        let noisy: Vec<Sample> = [5.0, 90.0, 12.0, 70.0, 8.0, 85.0, 15.0, 60.0]
            .iter()
            .map(|m| sample(*m, 2.0, 1.0, 0.05))
            .collect();
        assert_eq!(
            assess(&req(noisy, sample(80.0, 2.0, 1.0, 0.05))).verdict,
            "normal"
        );
    }
}
