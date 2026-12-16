// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Health and limits of the atlas-native cluster (`docs/NATIVE_NODE.md`, `GET /native/health`).
//!
//! The driver probes every configured node (`/readyz`, `/v1/status`, `/metrics`) without failover
//! and this module turns the raw probe into one report: per-node state, per-group leader and
//! term, stopped metadata replicas with their cause and restart state, data nodes, rebuild
//! backlog and the limits that matter. Read-only. Nothing is invented: the node API reports no
//! disk capacity or device count, so the report says so (`capacity.total_bytes` is null).

use std::collections::BTreeMap;

use axum::{extract::State, Extension, Json};
use serde_json::{json, Map, Value};

use crate::auth::Actor;
use crate::startup::NATIVE_BACKEND_ID;
use crate::state::AppState;
use atlas_common::{AppError, AppResult};

/// Resident catalog cost of one inode on the leader (`docs/NATIVE_FS.md`, "Scaling limit").
const CATALOG_BYTES_PER_INODE: u64 = 6 * 1024;

#[derive(Debug)]
struct Sample {
    name: String,
    labels: Vec<(String, String)>,
    value: f64,
}

impl Sample {
    fn label(&self, k: &str) -> Option<&str> {
        self.labels
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.as_str())
    }
}

/// Parses the Prometheus text exposition (samples only; comments and malformed lines are skipped).
fn parse_metrics(text: &str) -> Vec<Sample> {
    let mut out = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, labels, rest) = match line.find('{') {
            Some(open) => {
                let Some((labels, rest)) = parse_labels(&line[open + 1..]) else {
                    continue;
                };
                (&line[..open], labels, rest)
            }
            None => match line.split_once(char::is_whitespace) {
                Some((n, r)) => (n, Vec::new(), r),
                None => continue,
            },
        };
        let Some(value) = rest
            .split_whitespace()
            .next()
            .and_then(|v| v.parse::<f64>().ok())
        else {
            continue;
        };
        out.push(Sample {
            name: name.to_string(),
            labels,
            value,
        });
    }
    out
}

/// `k="v",k2="v2"} value` -> (labels, text after the closing brace).
fn parse_labels(s: &str) -> Option<(Vec<(String, String)>, &str)> {
    let mut labels = Vec::new();
    let mut chars = s.char_indices().peekable();
    loop {
        // Key up to '=' (or the closing brace).
        let start = chars.peek()?.0;
        if s[start..].starts_with('}') {
            return Some((labels, &s[start + 1..]));
        }
        let key_end = loop {
            let (i, c) = chars.next()?;
            if c == '=' {
                break i;
            }
        };
        let key = s[start..key_end].trim_matches(|c: char| c == ',' || c.is_whitespace());
        if chars.next()?.1 != '"' {
            return None;
        }
        let mut val = String::new();
        loop {
            let (_, c) = chars.next()?;
            match c {
                '"' => break,
                '\\' => match chars.next()?.1 {
                    'n' => val.push('\n'),
                    o => val.push(o),
                },
                o => val.push(o),
            }
        }
        labels.push((key.to_string(), val));
        if let Some(&(_, ',')) = chars.peek() {
            chars.next();
        }
    }
}

fn sum(samples: &[Sample], name: &str) -> Option<u64> {
    let mut found = false;
    let mut total = 0.0;
    for s in samples.iter().filter(|s| s.name == name) {
        found = true;
        total += s.value;
    }
    found.then_some(total.max(0.0) as u64)
}

fn problem(list: &mut Vec<Value>, severity: &str, code: &str, message: String) {
    list.push(json!({ "severity": severity, "code": code, "message": message }));
}

fn u64_of(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(Value::as_u64)
}

/// Builds the report from the driver's raw probe. Pure, so it is tested without a cluster.
pub(crate) fn report(raw: &Value) -> AppResult<Value> {
    let probes = raw["nodes"]
        .as_array()
        .ok_or_else(|| AppError::Driver("bad native health probe: no nodes".into()))?;
    let mut problems: Vec<Value> = Vec::new();
    let mut nodes = Vec::new();
    // group -> (node_id, role, term, leader, voter)
    let mut group_reports: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
    let mut data_nodes: BTreeMap<String, Value> = BTreeMap::new();
    let mut layout: Option<Value> = None;
    let mut rebuild_total = (0u64, 0u64, 0u64);
    let mut lost_nodes: Vec<String> = Vec::new();
    let mut failed_devices: Vec<String> = Vec::new();
    let mut reachable_metadata = 0usize;
    let mut metadata_nodes = 0usize;
    // The node the cluster-wide gauges are read from: the group 0 leader if it answered.
    let mut reference: Option<(bool, Vec<Sample>)> = None;

    for p in probes {
        let endpoint = p["endpoint"].as_str().unwrap_or("?");
        let reachable = p["reachable"].as_bool().unwrap_or(false);
        let status = p.get("status").filter(|s| s.is_object());
        let samples = p["metrics"].as_str().map(parse_metrics).unwrap_or_default();
        let node_id = status
            .and_then(|s| s["node_id"].as_str())
            .unwrap_or(endpoint)
            .to_string();
        let runs_metadata = status.is_some_and(|s| s["metadata"].is_object());
        let runs_data = status.is_some_and(|s| s["data_node"].is_object());
        metadata_nodes += 1;
        if reachable && status.is_some() {
            reachable_metadata += 1;
        }

        // Stopped replicas: group and cause from the metric, error text and restart want from
        // the status failures.
        let failures: Vec<Value> = status
            .and_then(|s| s["failures"].as_array().cloned())
            .unwrap_or_default();
        let mut stopped = Vec::new();
        for s in samples
            .iter()
            .filter(|s| s.name == "atlas_native_replica_stopped" && s.value >= 1.0)
        {
            let meta_failure = failures.iter().find(|f| f["component"] == "metadata");
            stopped.push(json!({
                "group": s.label("group").and_then(|g| g.parse::<u64>().ok()),
                "reason": s.label("reason").unwrap_or("storage_error"),
                "error": meta_failure.and_then(|f| f["error"].as_str()),
                "restart_wanted": meta_failure.and_then(|f| f["restart_wanted"].as_bool()).unwrap_or(false),
            }));
        }
        // A status failure for the metadata replica without the metric (older node): still report it.
        if stopped.is_empty() {
            if let Some(f) = failures.iter().find(|f| f["component"] == "metadata") {
                stopped.push(json!({
                    "group": null,
                    "reason": f["reason"].as_str().unwrap_or("storage_error"),
                    "error": f["error"].as_str(),
                    "restart_wanted": f["restart_wanted"].as_bool().unwrap_or(false),
                }));
            }
        }
        let restart_wanted = failures
            .iter()
            .any(|f| f["restart_wanted"].as_bool().unwrap_or(false))
            || samples
                .iter()
                .any(|s| s.name == "atlas_native_restart_required" && s.value >= 1.0);

        let ready = p["ready"].as_bool();
        let state = if !reachable {
            "unreachable"
        } else if !stopped.is_empty() {
            "stopped"
        } else if ready == Some(false) || restart_wanted {
            "not_ready"
        } else if status.is_none() {
            "unknown"
        } else {
            "ready"
        };

        if let Some(st) = status {
            if layout.is_none() {
                layout = st.get("layout").filter(|l| l.is_object()).cloned();
            }
            let groups: Vec<Value> = match st["metadata_groups"].as_array() {
                Some(g) => g.clone(),
                None => st["metadata"]
                    .as_object()
                    .map(|_| vec![st["metadata"].clone()])
                    .unwrap_or_default(),
            };
            for g in &groups {
                let n = u64_of(g, "group").unwrap_or(0);
                group_reports.entry(n).or_default().push(json!({
                    "node": node_id,
                    "role": g["role"],
                    "term": g["term"],
                    "leader": g["leader"],
                    "voter": g["voter"].as_bool().unwrap_or(true),
                    "commit_index": g["commit_index"],
                    "applied_index": g["applied_index"],
                }));
            }
            let leads_group0 = st["metadata"]["role"] == "leader";
            let better = match &reference {
                None => true,
                Some((leader, _)) => leads_group0 && !leader,
            };
            if better && !samples.is_empty() {
                reference = Some((leads_group0, samples));
            }
            // Data nodes as the metadata engine sees them. Any answering node has the same view;
            // keep the one reporting a node down (the worst).
            for d in st["data_nodes"].as_array().into_iter().flatten() {
                let id = d["id"].as_str().unwrap_or("?").to_string();
                let up = d["up"].as_bool().unwrap_or(false);
                let entry = json!({
                    "id": id,
                    "up": up,
                    "failures": d["failures"],
                    "failed_devices": d["failed_devices"],
                    "draining": d["draining"].as_bool().unwrap_or(false),
                });
                let keep_prev = data_nodes.get(&id).is_some_and(|prev| prev["up"] == false);
                if !keep_prev {
                    data_nodes.insert(id, entry);
                }
            }
            for r in st["rebuild"].as_array().into_iter().flatten() {
                rebuild_total.0 += u64_of(r, "degraded_extents").unwrap_or(0);
                rebuild_total.1 += u64_of(r, "at_risk_extents").unwrap_or(0);
                rebuild_total.2 += u64_of(r, "unrecoverable_extents").unwrap_or(0);
                for (key, into) in [
                    ("lost_nodes", &mut lost_nodes),
                    ("failed_devices", &mut failed_devices),
                ] {
                    for v in r[key]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        if !into.iter().any(|x| x == v) {
                            into.push(v.to_string());
                        }
                    }
                }
            }
        }

        match state {
            "unreachable" => problem(
                &mut problems,
                "warning",
                "node_unreachable",
                format!(
                    "{node_id} is unreachable: {}",
                    p["error"].as_str().unwrap_or("no answer")
                ),
            ),
            "stopped" => {
                for s in &stopped {
                    let g = s["group"]
                        .as_u64()
                        .map_or(String::new(), |g| format!(" (group {g})"));
                    let why = if s["reason"] == "no_space" {
                        "its disk is full"
                    } else {
                        "a storage error"
                    };
                    let restart = if s["restart_wanted"] == true {
                        "a restart is wanted"
                    } else {
                        "no restart is wanted: it stays stopped until the process is restarted"
                    };
                    problem(
                        &mut problems,
                        "critical",
                        "replica_stopped",
                        format!("{node_id}: metadata replica stopped{g}, {why}; {restart}"),
                    );
                }
            }
            "not_ready" => problem(
                &mut problems,
                "warning",
                "node_not_ready",
                format!(
                    "{node_id} is not ready: {}",
                    p["ready_detail"].as_str().unwrap_or("no detail")
                ),
            ),
            _ => {}
        }
        for f in failures.iter().filter(|f| f["component"] != "metadata") {
            problem(
                &mut problems,
                "warning",
                "component_failed",
                format!(
                    "{node_id}: {} failed [{}]: {}",
                    f["component"].as_str().unwrap_or("?"),
                    f["reason"].as_str().unwrap_or("storage_error"),
                    f["error"].as_str().unwrap_or("")
                ),
            );
        }

        let mut roles = Vec::new();
        if runs_metadata {
            roles.push("metadata");
        }
        if runs_data {
            roles.push("data");
        }
        let mut node = Map::new();
        node.insert("node_id".into(), json!(node_id));
        node.insert("endpoint".into(), json!(endpoint));
        node.insert("state".into(), json!(state));
        node.insert("reachable".into(), json!(reachable));
        node.insert("ready".into(), json!(ready));
        node.insert("ready_detail".into(), p["ready_detail"].clone());
        node.insert("error".into(), p["error"].clone());
        node.insert("roles".into(), json!(roles));
        node.insert("stopped_replicas".into(), json!(stopped));
        node.insert("restart_wanted".into(), json!(restart_wanted));
        node.insert(
            "restarts_counted".into(),
            status.map_or(Value::Null, |s| s["restarts_counted"].clone()),
        );
        node.insert("failures".into(), json!(failures));
        nodes.push(Value::Object(node));
    }

    // Groups.
    let mut groups = Vec::new();
    for (g, reports) in &group_reports {
        let mut leaders: Vec<&str> = reports
            .iter()
            .filter_map(|r| r["leader"].as_str())
            .collect();
        leaders.sort_unstable();
        leaders.dedup();
        let term = reports.iter().filter_map(|r| r["term"].as_u64()).max();
        let leader = leaders.first().copied().filter(|_| leaders.len() == 1);
        let leaderless = leaders.is_empty();
        let disagree = leaders.len() > 1;
        let applied: Vec<u64> = reports
            .iter()
            .filter_map(|r| r["applied_index"].as_u64())
            .collect();
        let lag = match (applied.iter().max(), applied.iter().min()) {
            (Some(a), Some(b)) => a - b,
            _ => 0,
        };
        if leaderless {
            problem(
                &mut problems,
                "critical",
                "no_leader",
                format!("metadata group {g} has no leader"),
            );
        } else if disagree {
            problem(
                &mut problems,
                "warning",
                "leader_disagreement",
                format!(
                    "metadata group {g}: nodes name different leaders ({})",
                    leaders.join(", ")
                ),
            );
        }
        groups.push(json!({
            "group": g,
            "leader": leader,
            "term": term,
            "leaderless": leaderless,
            "leader_disagreement": disagree,
            "nodes_reporting": reports.len(),
            "voters_reporting": reports.iter().filter(|r| r["voter"] == true).count(),
            "applied_index_spread": lag,
            "members": reports,
        }));
    }
    if metadata_nodes > 0 && reachable_metadata * 2 <= metadata_nodes {
        problem(
            &mut problems,
            "critical",
            "no_quorum",
            format!("only {reachable_metadata} of {metadata_nodes} metadata node(s) answer: no majority"),
        );
    }

    // Data nodes.
    let data_list: Vec<Value> = data_nodes.into_values().collect();
    for d in &data_list {
        let id = d["id"].as_str().unwrap_or("?");
        if d["up"] == false {
            problem(
                &mut problems,
                "warning",
                "data_node_down",
                format!("data node {id} is down or backed off"),
            );
        }
        if let Some(n) = d["failed_devices"]
            .as_array()
            .map(Vec::len)
            .filter(|n| *n > 0)
        {
            problem(
                &mut problems,
                "warning",
                "device_failed",
                format!("data node {id}: {n} device(s) refuse writes until it restarts"),
            );
        }
        if d["draining"] == true {
            problem(
                &mut problems,
                "info",
                "draining",
                format!("data node {id} is draining"),
            );
        }
    }
    let (degraded, at_risk, unrebuildable) = rebuild_total;
    if unrebuildable > 0 {
        problem(
            &mut problems,
            "critical",
            "unrebuildable",
            format!("{unrebuildable} extent(s) have too few parts left to rebuild"),
        );
    }
    if at_risk > 0 {
        problem(
            &mut problems,
            "warning",
            "at_risk",
            format!("{at_risk} degraded extent(s) would be lost with one more failure"),
        );
    }
    if degraded > 0 {
        problem(
            &mut problems,
            "warning",
            "under_replicated",
            format!("{degraded} extent(s) are degraded or under-replicated"),
        );
    }

    // Cluster-wide gauges from the reference node.
    let samples: &[Sample] = reference.as_ref().map_or(&[], |r| &r.1);
    let device_used: BTreeMap<String, u64> = {
        let mut m = BTreeMap::new();
        for s in samples
            .iter()
            .filter(|s| s.name == "atlas_native_device_bytes")
        {
            if let Some(n) = s.label("node") {
                // Several groups report the same devices: take the largest.
                let e = m.entry(n.to_string()).or_insert(0u64);
                *e = (*e).max(s.value as u64);
            }
        }
        m
    };
    let data_with_use: Vec<Value> = data_list
        .into_iter()
        .map(|mut d| {
            let used = d["id"].as_str().and_then(|id| device_used.get(id)).copied();
            d["used_bytes"] = json!(used);
            d
        })
        .collect();
    let free_reusable = sum(samples, "atlas_native_allocator_free_bytes");
    let used_total: Option<u64> = (!device_used.is_empty()).then(|| device_used.values().sum());

    // Limits: inode count from the filesystem listing.
    let inodes: Option<u64> = raw["filesystems"]
        .as_array()
        .map(|f| f.iter().filter_map(|f| f["inodes"].as_u64()).sum());
    let limits = json!({
        "inodes": inodes,
        "filesystems": raw["filesystems"].as_array().map(Vec::len),
        "catalog_bytes_per_inode": CATALOG_BYTES_PER_INODE,
        "catalog_estimate_bytes": inodes.map(|i| i.saturating_mul(CATALOG_BYTES_PER_INODE)),
        "volumes": sum(samples, "atlas_native_volumes"),
        "snapshots": sum(samples, "atlas_native_snapshots"),
        "extents": sum(samples, "atlas_native_extents"),
        "filesystems_error": raw["filesystems_error"],
        "note": "The metadata catalog is held fully in memory on the leader of each group (about 6 KiB per inode, an estimate, docs/NATIVE_FS.md 'Scaling limit'); inodes are the sum over the filesystems the gateway can list.",
    });

    let any_critical = problems.iter().any(|p| p["severity"] == "critical");
    let any_warning = problems.iter().any(|p| p["severity"] == "warning");
    let status = if nodes.is_empty() {
        "unknown"
    } else if any_critical {
        "critical"
    } else if any_warning {
        "degraded"
    } else {
        "ok"
    };
    let ready_count = nodes.iter().filter(|n| n["state"] == "ready").count();
    let summary = format!(
        "{ready_count} of {} node(s) ready, {} metadata group(s), {} data node(s), {} problem(s)",
        nodes.len(),
        groups.len(),
        data_with_use.len(),
        problems.iter().filter(|p| p["severity"] != "info").count()
    );
    Ok(json!({
        "status": status,
        "summary": summary,
        "layout": layout,
        "nodes": nodes,
        "groups": groups,
        "data_nodes": data_with_use,
        "capacity": {
            "reported": false,
            "total_bytes": null,
            "used_device_bytes": used_total,
            "reusable_free_bytes": free_reusable,
            "note": "The node API reports no disk capacity or device count. used_device_bytes is the length of each data node's devices as the metadata engine sees it; reusable_free_bytes is space inside them already on the free lists (summed over replicas). Neither is free disk space.",
        },
        "rebuild": {
            "degraded_extents": degraded,
            "at_risk_extents": at_risk,
            "unrebuildable_extents": unrebuildable,
            "lost_nodes": lost_nodes,
            "failed_devices": failed_devices,
        },
        "limits": limits,
        "problems": problems,
    }))
}

/// `GET /native/health` — per-node and per-group health and the limits of the atlas-native
/// cluster. Read-only; any platform role (refused to a tenant-confined caller). 404 when the atlas-native backend is not enabled.
pub(crate) async fn native_health(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
) -> AppResult<Json<Value>> {
    crate::auth::require_role(s.config.auth_required, &actor, crate::auth::ROLE_VIEWER)?;
    super::util::require_platform(&s, &actor, "read the atlas-native cluster health")?;
    let driver = s.drivers.get(NATIVE_BACKEND_ID).ok_or_else(|| {
        AppError::NotFound(
            "the atlas-native backend is not enabled on this gateway (set ATLAS_NATIVE_ENABLE)"
                .into(),
        )
    })?;
    let raw = driver
        .native_health()
        .await
        .map_err(super::volumes::driver_error)?;
    Ok(Json(report(&raw)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(id: &str, role: &str, leader: Option<&str>, data_up: bool) -> Value {
        json!({
            "node_id": id,
            "metadata": { "group": 0, "role": role, "term": 4, "leader": leader,
                          "commit_index": 10, "applied_index": 10, "voter": true },
            "layout": { "extent_bytes": 4096, "replicas": 3 },
            "data_nodes": [{ "id": "d1", "up": data_up, "failures": 0, "failed_devices": [], "draining": false }],
            "failures": [], "restarts_counted": {},
        })
    }

    fn healthy(id: &str, role: &str) -> Value {
        json!({
            "endpoint": format!("http://{id}:7480"), "reachable": true, "error": null,
            "ready": true, "ready_detail": "ready",
            "status": status(id, role, Some("m1"), true),
            "metrics": "# TYPE atlas_native_volumes gauge\natlas_native_volumes 2\natlas_native_extents 40\natlas_native_allocator_free_bytes 8192\natlas_native_device_bytes{node=\"d1\"} 1048576\n",
        })
    }

    fn raw(nodes: Vec<Value>) -> Value {
        json!({ "nodes": nodes, "filesystems": [{ "id": "a", "name": "x", "inodes": 1000, "bytes": 5 }],
                "filesystems_error": null })
    }

    #[test]
    fn parses_labels_with_escapes_and_plain_samples() {
        let s = parse_metrics("a{x=\"1\",y=\"q\\\"z\"} 3\nb 4.5\n# c 9\nbad{\n");
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].label("y"), Some("q\"z"));
        assert_eq!(s[1].value, 4.5);
    }

    #[test]
    fn healthy_cluster_is_ok_with_limits() {
        let r = report(&raw(vec![
            healthy("m1", "leader"),
            healthy("m2", "follower"),
            healthy("m3", "follower"),
        ]))
        .unwrap();
        assert_eq!(r["status"], "ok", "{r}");
        assert_eq!(r["groups"][0]["leader"], "m1");
        assert_eq!(r["groups"][0]["term"], 4);
        assert_eq!(r["limits"]["inodes"], 1000);
        assert_eq!(r["limits"]["catalog_estimate_bytes"], 1000 * 6144);
        assert_eq!(r["limits"]["volumes"], 2);
        assert_eq!(r["capacity"]["total_bytes"], Value::Null);
        assert_eq!(r["capacity"]["used_device_bytes"], 1_048_576);
        assert_eq!(r["data_nodes"][0]["used_bytes"], 1_048_576);
        assert_eq!(r["nodes"][0]["state"], "ready");
    }

    #[test]
    fn stopped_replica_reports_reason_and_restart_state() {
        let mut m3 = healthy("m3", "follower");
        m3["ready"] = json!(false);
        m3["ready_detail"] = json!("metadata replica (group 0) stopped [no_space]: disk full");
        m3["metrics"] =
            json!("atlas_native_replica_stopped{node=\"m3\",group=\"0\",reason=\"no_space\"} 1\n");
        m3["status"]["failures"] = json!([{ "component": "metadata", "error": "replica of group 0 stopped: disk full",
                                            "reason": "no_space", "restart_wanted": false }]);
        let r = report(&raw(vec![
            healthy("m1", "leader"),
            healthy("m2", "follower"),
            m3,
        ]))
        .unwrap();
        assert_eq!(r["status"], "critical");
        let n = &r["nodes"][2];
        assert_eq!(n["state"], "stopped");
        assert_eq!(n["stopped_replicas"][0]["reason"], "no_space");
        assert_eq!(n["stopped_replicas"][0]["group"], 0);
        assert_eq!(n["restart_wanted"], false);
        assert!(
            r["problems"].to_string().contains("no restart is wanted"),
            "{r}"
        );
    }

    #[test]
    fn unreachable_minority_degrades_majority_loss_is_critical() {
        // One of three down keeps a quorum: degraded. Two of three down is critical.
        let down = json!({ "endpoint": "http://m3:7480", "reachable": false, "error": "connection refused" });
        let r = report(&raw(vec![
            healthy("m1", "leader"),
            healthy("m2", "follower"),
            down.clone(),
        ]))
        .unwrap();
        assert_eq!(r["nodes"][2]["state"], "unreachable");
        assert_eq!(r["status"], "degraded", "{r}");
        let r = report(&raw(vec![healthy("m1", "leader"), down.clone(), down])).unwrap();
        assert_eq!(r["status"], "critical");
        assert!(r["problems"].to_string().contains("no_quorum"));
    }

    #[test]
    fn leaderless_group_and_rebuild_backlog() {
        let mut a = healthy("m1", "follower");
        a["status"]["metadata"]["leader"] = Value::Null;
        a["status"]["rebuild"] = json!([{ "group": 0, "lost_nodes": ["d1"], "failed_devices": [],
            "degraded_extents": 7, "at_risk_extents": 2, "unrecoverable_extents": 0 }]);
        let r = report(&raw(vec![a])).unwrap();
        assert_eq!(r["groups"][0]["leaderless"], true);
        assert_eq!(r["rebuild"]["degraded_extents"], 7);
        assert_eq!(r["rebuild"]["lost_nodes"][0], "d1");
        assert_eq!(r["status"], "critical");
    }

    #[test]
    fn down_data_node_degrades() {
        let mut a = healthy("m1", "leader");
        a["status"]["data_nodes"][0]["up"] = json!(false);
        let r = report(&raw(vec![a])).unwrap();
        assert_eq!(r["status"], "degraded");
    }

    #[test]
    fn missing_filesystem_listing_leaves_inodes_unknown() {
        let mut body = raw(vec![healthy("m1", "leader")]);
        body["filesystems"] = Value::Null;
        body["filesystems_error"] = json!("listing failed");
        let r = report(&body).unwrap();
        assert_eq!(r["limits"]["inodes"], Value::Null);
        assert_eq!(r["limits"]["filesystems_error"], "listing failed");
    }

    #[test]
    fn probe_without_nodes_is_an_error() {
        assert!(report(&json!({})).is_err());
        assert_eq!(
            report(&json!({ "nodes": [] })).unwrap()["status"],
            "unknown"
        );
    }
}
