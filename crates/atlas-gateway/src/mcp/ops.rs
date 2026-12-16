// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! More read-only MCP tools: Ceph status, DataBridge, policies and the audit trail.
//!
//! Every tool is stricter than (or equal to) its REST route: an explicit operator check where the REST
//! handler takes no actor, tenant filtering wherever the rows carry a `tenant_id`, bounded output, and
//! for the audit trail only the fields an agent needs (the stored request/result bodies are dropped).

use axum::{extract::State, Extension};
use rmcp::{
    handler::server::wrapper::{Json as ToolJson, Parameters},
    model::ErrorData as McpError,
    service::{RequestContext, RoleServer},
    tool, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{actor_from, internal_error, rest, AtlasMcp};
use crate::auth::{require_role, tenant_scope, ROLE_OPERATOR};
use crate::routes::{databridge, governance, inventory};

/// Largest response a tool will return. Anything bigger is a sign the REST API is the right tool.
const MAX_RESPONSE_BYTES: usize = 256 * 1024;
const MAX_OSD_LISTED: usize = 50;
const AUDIT_DEFAULT_LIMIT: i64 = 50;
const AUDIT_MAX_LIMIT: i64 = 200;

#[derive(Debug, Deserialize, JsonSchema)]
struct OsdIdsArgs {
    /// OSD ids to stop together, for example `[3, 4]`. At least one, at most 64.
    ids: Vec<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ForecastArgs {
    /// Minutes of metric history to fit, 1 to 20160. Default 1440 (one day).
    minutes: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ProtectionArgs {
    /// Only volumes with this verdict, as the API names it. Default: all.
    verdict: Option<String>,
}

pub(super) fn bounded(v: Value) -> Result<Value, McpError> {
    if v.to_string().len() > MAX_RESPONSE_BYTES {
        return Err(McpError::internal_error(
            "response too large for MCP; use the REST API for the full document",
            None,
        ));
    }
    Ok(v)
}

/// Keep only the rows of `tenant` when the caller is tenant-scoped (`scope` is `Some`); unscoped
/// callers (admin, or auth disabled) see every row. Rows without a `tenant_id` are dropped for scoped
/// callers rather than assumed to be theirs.
pub(super) fn scope_by_tenant(rows: Value, scope: Option<&str>) -> Value {
    let (Some(tenant), Value::Array(items)) = (scope, &rows) else {
        return rows;
    };
    Value::Array(
        items
            .iter()
            .filter(|r| r.get("tenant_id").and_then(Value::as_str) == Some(tenant))
            .cloned()
            .collect(),
    )
}

/// Compact view of `ceph osd tree`: counts by node type and the OSDs that are not serving
/// (`status != up` or `reweight == 0`), capped. A large cluster's full tree can be megabytes.
pub(super) fn summarise_osd_tree(tree: &Value) -> Value {
    let Some(nodes) = tree.get("nodes").and_then(Value::as_array) else {
        return json!({ "status": "unavailable", "reason": "unrecognised osd tree shape" });
    };
    let mut by_type = serde_json::Map::new();
    let mut not_serving = Vec::new();
    let mut osds = 0u64;
    for n in nodes {
        let ty = n.get("type").and_then(Value::as_str).unwrap_or("unknown");
        let c = by_type.entry(ty.to_string()).or_insert(json!(0));
        *c = json!(c.as_u64().unwrap_or(0) + 1);
        if ty == "osd" {
            osds += 1;
            let down = n
                .get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| s != "up");
            let out = n.get("reweight").and_then(Value::as_f64) == Some(0.0);
            if down || out {
                not_serving.push(json!({
                    "name": n.get("name"), "status": n.get("status"), "reweight": n.get("reweight")
                }));
            }
        }
    }
    let not_serving_total = not_serving.len();
    not_serving.truncate(MAX_OSD_LISTED);
    json!({
        "status": "ok",
        "nodes_by_type": by_type,
        "osds": osds,
        "osds_not_serving": not_serving_total,
        "not_serving": not_serving,
        "truncated": not_serving_total > MAX_OSD_LISTED,
    })
}

#[derive(Debug, Deserialize, JsonSchema)]
struct EventsArgs {
    /// Most recent N events (default 50, at most 200).
    #[serde(default)]
    limit: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct PlanFilterArgs {
    /// Only rows for this DataBridge plan id. Default: all.
    #[serde(default)]
    plan_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct VolumeFilterArgs {
    /// Only rows for this volume id. Default: all.
    #[serde(default)]
    volume_id: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct ListAuditArgs {
    /// Only entries by this actor id.
    #[serde(default)]
    actor: Option<String>,
    /// Only entries with this action, e.g. `mcp.create_snapshot`.
    #[serde(default)]
    action: Option<String>,
    /// Only entries about this resource type.
    #[serde(default)]
    resource_type: Option<String>,
    /// Only entries about this resource id.
    #[serde(default)]
    resource_id: Option<String>,
    /// Only entries made under this agent run id (the `X-Atlas-Run-Id` header of the calls).
    #[serde(default)]
    run_id: Option<String>,
    /// Most recent N entries (default 50, at most 200).
    #[serde(default)]
    limit: Option<i64>,
}

#[tool_router(router = ops_router, vis = "pub(super)")]
impl AtlasMcp {
    fn operator(
        &self,
        context: &RequestContext<RoleServer>,
    ) -> Result<crate::auth::Actor, McpError> {
        let actor = actor_from(context)?;
        require_role(self.state.config.auth_required, &actor, ROLE_OPERATOR)
            .map_err(|e| McpError::invalid_request(e.to_string(), None))?;
        Ok(actor)
    }

    #[tool(
        description = "Live `ceph status`: health, quorum, OSD map, PG map and client I/O. Read-only. \
                        Requires an operator-or-higher token."
    )]
    async fn ceph_status(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) = rest(
            inventory::get_ceph_status(State(self.state.clone()), axum::Extension(actor)).await,
        )?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Wear and health of the NVMe drives Ceph tracks (percentage used, media errors, \
                        spare, temperature) from its device-health SMART scrapes. Read-only. \
                        Requires an operator-or-higher token."
    )]
    async fn ceph_nvme(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) = rest(
            crate::routes::ceph_nvme::get_ceph_nvme(State(self.state.clone()), Extension(actor))
                .await,
        )?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Rook NVMe-oF gateways (CephNVMeOFGateway): instances, pod readiness, high-availability \
                        findings, and the NVMe-oF StorageClasses. Reports `installed: false` when the cluster \
                        has no such CRD, and fails when no Kubernetes cluster is attached. Read-only. \
                        Requires an operator-or-higher token."
    )]
    async fn ceph_nvmeof(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) = rest(
            crate::routes::ceph_nvmeof::get_ceph_nvmeof(
                State(self.state.clone()),
                Extension(actor),
                axum::extract::Query(Default::default()),
            )
            .await,
        )?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Cluster-wide compression and sharing savings of the atlas-native backend \
                        (logical, referenced and stored bytes with the derived ratios). Read-only; \
                        fails when the atlas-native driver is not enabled. Requires an \
                        operator-or-higher token."
    )]
    async fn native_reduction(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) = rest(
            crate::routes::reduction::native_reduction(
                State(self.state.clone()),
                axum::Extension(actor),
            )
            .await,
        )?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Health and limits of the atlas-native cluster: per-node state (ready, \
                        stopped replica with reason no_space or storage_error and restart state, \
                        unreachable), per-group leader and term, data nodes, degraded and \
                        under-replicated extents, and limits (inode count and the in-memory \
                        catalog estimate). Read-only; fails when the atlas-native backend is not \
                        enabled. Requires an operator-or-higher token."
    )]
    async fn native_health(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) = rest(
            crate::routes::native_health::native_health(
                State(self.state.clone()),
                axum::Extension(actor),
            )
            .await,
        )?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "One volume's inventory record (backend, pool, size, state, labels). Read-only. \
                        Limited to the caller's tenant unless admin: another tenant's volume reads as \
                        not found or forbidden, exactly like the REST route. Requires an \
                        operator-or-higher token."
    )]
    async fn get_volume(
        &self,
        Parameters(args): Parameters<super::IdArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) = rest(
            crate::routes::inventory::get_volume(
                State(self.state.clone()),
                axum::Extension(actor),
                axum::extract::Path(args.id),
            )
            .await,
        )?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Protection posture of one volume: its snapshot/backup schedules and the \
                        recovery points they have produced. Read-only. Limited to the caller's \
                        tenant unless admin. Requires an operator-or-higher token."
    )]
    async fn volume_protection(
        &self,
        Parameters(args): Parameters<super::IdArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) = rest(
            crate::routes::protection::get_volume_protection(
                State(self.state.clone()),
                axum::Extension(actor),
                axum::extract::Path(args.id),
            )
            .await,
        )?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Ransomware assessment of one atlas-native filesystem volume from the node's \
                        recorded activity windows (writes, renames, deletes, write entropy): a \
                        verdict with the evidence behind it. Read-only: it never snapshots or locks \
                        anything (that is an admin REST call). Limited to the caller's tenant \
                        unless admin. Requires an operator-or-higher token."
    )]
    async fn volume_ransomware(
        &self,
        Parameters(args): Parameters<super::IdArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let result = crate::routes::ransomware::volume_ransomware(
            State(self.state.clone()),
            axum::Extension(actor),
            axum::extract::Path(args.id),
        )
        .await
        .and_then(|axum::Json(a)| {
            serde_json::to_value(a)
                .map(axum::Json)
                .map_err(|e| atlas_common::AppError::Internal(e.to_string()))
        });
        let ToolJson(v) = rest(result)?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Would stopping these OSDs together leave every placement group available? \
                        Ask before taking a host down (`ceph osd ok-to-stop`); `ok_to_stop: false` \
                        carries Ceph's PG counts and reason. Read-only: it stops nothing. Up to 64 \
                        OSD ids. Requires an operator-or-higher token."
    )]
    async fn osd_ok_to_stop(
        &self,
        Parameters(args): Parameters<OsdIdsArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ids = args
            .ids
            .iter()
            .map(i64::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let query = serde_json::from_value(json!({ "ids": ids }))
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        let ToolJson(v) = rest(
            crate::routes::day2::osds_ok_to_stop(
                State(self.state.clone()),
                axum::Extension(actor),
                axum::extract::Query(query),
            )
            .await,
        )?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "One verdict for the Ceph cluster: health, capacity and Rook findings rolled up. \
                        Read-only. Requires an operator-or-higher token."
    )]
    async fn ceph_health_rollup(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) = rest(
            crate::routes::inventory::get_ceph_health_rollup(
                State(self.state.clone()),
                axum::Extension(actor),
            )
            .await,
        )?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Capacity forecast from the persisted metric history: when pools run out at the \
                        current growth. `minutes` of history to fit (1 to 20160, default 1440). \
                        Read-only. Requires an operator-or-higher token."
    )]
    async fn metrics_forecast(
        &self,
        Parameters(args): Parameters<ForecastArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let query = serde_json::from_value(json!({ "minutes": args.minutes }))
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        let ToolJson(v) = rest(
            crate::routes::observability::metrics_forecast(
                State(self.state.clone()),
                axum::Extension(actor),
                axum::extract::Query(query),
            )
            .await,
        )?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Upgrade pre-flight: the checks that must pass before upgrading Atlas, with \
                        each blocker named. Read-only; it upgrades nothing. Requires an \
                        operator-or-higher token."
    )]
    async fn upgrade_preflight(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) = rest(
            crate::routes::day2::upgrade_preflight(
                State(self.state.clone()),
                axum::Extension(actor),
            )
            .await,
        )?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Which volumes are protected (snapshots, backups, replication) and which are not, \
                        with a verdict each. Optional `verdict` filter. Limited to the caller's tenant \
                        unless admin. Read-only. Requires an operator-or-higher token."
    )]
    async fn protection_status(
        &self,
        Parameters(args): Parameters<ProtectionArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let query = serde_json::from_value(json!({ "verdict": args.verdict }))
            .map_err(|e| McpError::invalid_params(e.to_string(), None))?;
        let ToolJson(v) = rest(
            crate::routes::protection::list_protection_status(
                State(self.state.clone()),
                axum::Extension(actor),
                axum::extract::Query(query),
            )
            .await,
        )?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Each OSD's reported object store and Ceph version (`ceph osd metadata`), with counts \
                        and a mixed-versions flag. Read-only. Requires an operator-or-higher token."
    )]
    async fn ceph_osd_objectstore(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) = rest(
            crate::routes::ceph_objectstore::get_ceph_osd_objectstore(
                State(self.state.clone()),
                Extension(actor),
            )
            .await,
        )?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Whether hosts with NVMe drives have the CPU and RAM of the sizing rule of thumb \
                        (default 10 cores per NVMe device, 16 GiB plus 5 GiB per OSD), against Kubernetes \
                        node capacity; hosts it cannot match are `unknown`. Heuristic, read-only. \
                        Requires an operator-or-higher token."
    )]
    async fn ceph_sizing(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) = rest(
            crate::routes::ceph_sizing::get_ceph_sizing(
                State(self.state.clone()),
                Extension(actor),
            )
            .await,
        )?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Cluster and per-pool capacity, usage and object counts (`ceph df`). Read-only. \
                        Requires an operator-or-higher token."
    )]
    async fn ceph_df(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) =
            rest(inventory::get_ceph_df(State(self.state.clone()), axum::Extension(actor)).await)?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Summary of the CRUSH tree: node counts by type and the OSDs that are down or \
                        out (at most 50 listed). Read-only. Requires an operator-or-higher token."
    )]
    async fn ceph_osd_tree(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) = rest(
            inventory::get_ceph_osd_tree(State(self.state.clone()), axum::Extension(actor)).await,
        )?;
        Ok(ToolJson(summarise_osd_tree(&v)))
    }

    #[tool(
        description = "DataBridge migration plans (state, readiness score, cutover time), limited to \
                        the caller's tenant unless admin. Read-only. Requires an operator-or-higher token."
    )]
    async fn databridge_plans(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) = rest(
            databridge::db_list_plans(State(self.state.clone()), axum::Extension(actor.clone()))
                .await,
        )?;
        let scope = tenant_scope(self.state.config.auth_required, &actor);
        Ok(ToolJson(bounded(scope_by_tenant(v, scope))?))
    }

    #[tool(
        description = "DataBridge CDC streams (state, lag, events), limited to the caller's tenant \
                        unless admin. Read-only. Requires an operator-or-higher token."
    )]
    async fn databridge_cdc_streams(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) = rest(
            databridge::db_list_cdc_streams(
                State(self.state.clone()),
                axum::Extension(actor.clone()),
            )
            .await,
        )?;
        let scope = tenant_scope(self.state.config.auth_required, &actor);
        Ok(ToolJson(bounded(scope_by_tenant(v, scope))?))
    }

    #[tool(
        description = "DataBridge validation runs (tables checked and mismatched), optionally for one \
                        plan, limited to the caller's tenant unless admin. Read-only. Requires an \
                        operator-or-higher token."
    )]
    async fn databridge_validations(
        &self,
        Parameters(args): Parameters<PlanFilterArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let rows = atlas_inventory::databridge::validations::list_validations(
            &self.state.pool,
            args.plan_id.as_deref(),
        )
        .await
        .map_err(internal_error)?;
        let scope = tenant_scope(self.state.config.auth_required, &actor);
        Ok(ToolJson(bounded(scope_by_tenant(json!(rows), scope))?))
    }

    #[tool(
        description = "DataBridge cutovers (state, drain and rollback deadlines), limited to the \
                        caller's tenant unless admin. Read-only. Requires an operator-or-higher token."
    )]
    async fn databridge_cutovers(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let rows = atlas_inventory::databridge::cutovers::list_cutovers(&self.state.pool)
            .await
            .map_err(internal_error)?;
        let scope = tenant_scope(self.state.config.auth_required, &actor);
        Ok(ToolJson(bounded(scope_by_tenant(json!(rows), scope))?))
    }

    #[tool(
        description = "Object-storage buckets (backend, endpoint, state; the S3 secret is only a \
                        reference, never the keys), limited to the caller's tenant unless admin. \
                        Optional `limit` (1-1000) and `offset` page the list and return \
                        {total, limit, offset, items}. \
                        Read-only. Requires an operator-or-higher token."
    )]
    async fn list_buckets(
        &self,
        Parameters(args): Parameters<super::PageArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        super::check_page(args.limit, args.offset)?;
        let actor = self.operator(&context)?;
        let scope = tenant_scope(self.state.config.auth_required, &actor);
        if args.limit.is_none() && args.offset.is_none() {
            let (rows, _) =
                atlas_inventory::buckets::list_buckets_page(&self.state.pool, scope, None, 0)
                    .await
                    .map_err(internal_error)?;
            return Ok(ToolJson(bounded(json!(rows))?));
        }
        // LIMIT/OFFSET and the total are computed in SQL, after the tenant scope.
        let (rows, total) = atlas_inventory::buckets::list_buckets_page(
            &self.state.pool,
            scope,
            Some(args.limit.unwrap_or(super::MCP_DEFAULT_LIMIT)),
            args.offset.unwrap_or(0),
        )
        .await
        .map_err(internal_error)?;
        Ok(ToolJson(bounded(super::paged_object(
            json!(rows),
            total,
            args.limit,
            args.offset,
        ))?))
    }

    #[tool(
        description = "Showback: per-tenant used capacity, volume count, quota and estimated monthly \
                        cost (rate from ATLAS_CHARGEBACK_USD_PER_GIB_MONTH; 0 = usage only). A \
                        tenant-scoped token sees only its own tenant's row; admins see all. \
                        Point-in-time, read-only. Requires an operator-or-higher token."
    )]
    async fn chargeback(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let scope = tenant_scope(self.state.config.auth_required, &actor).map(str::to_owned);
        let ToolJson(mut v) = rest(
            crate::routes::observability::chargeback(
                State(self.state.clone()),
                axum::Extension(actor),
            )
            .await,
        )?;
        // The REST route reports every tenant (an operator-gated cross-tenant view); an agent token bound to
        // one tenant must not read the others' usage or spend, so keep only its own row.
        if let (Some(tenant), Some(rows)) = (scope.as_deref(), v.get_mut("tenants")) {
            let own = scope_by_tenant(rows.take(), Some(tenant));
            *rows = own;
        }
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Backup records (volume, bucket, object key, checksum, state), optionally for one \
                        volume, limited to the caller's tenant unless admin. No download URL is \
                        returned. Read-only. Requires an operator-or-higher token."
    )]
    async fn list_backups(
        &self,
        Parameters(args): Parameters<VolumeFilterArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let rows =
            atlas_inventory::backups::list_backups(&self.state.pool, args.volume_id.as_deref())
                .await
                .map_err(internal_error)?;
        let scope = tenant_scope(self.state.config.auth_required, &actor);
        Ok(ToolJson(bounded(scope_by_tenant(json!(rows), scope))?))
    }

    #[tool(
        description = "Snapshot and backup schedules (interval, keep, last and next run), optionally for \
                        one volume, limited to the caller's tenant unless admin. Read-only. Requires an \
                        operator-or-higher token."
    )]
    async fn list_schedules(
        &self,
        Parameters(args): Parameters<VolumeFilterArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let rows = atlas_inventory::schedules::list(&self.state.pool, args.volume_id.as_deref())
            .await
            .map_err(internal_error)?;
        let scope = tenant_scope(self.state.config.auth_required, &actor);
        Ok(ToolJson(bounded(scope_by_tenant(json!(rows), scope))?))
    }

    #[tool(
        description = "Ceph OSDs known to the inventory (host, state, usage). Cluster-wide like the other \
                        Ceph tools, so it needs a platform (non-tenant-bound) token; a \
                        tenant-bound token is refused. Read-only. Requires an operator-or-higher token."
    )]
    async fn list_osds(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let ToolJson(v) =
            rest(inventory::list_osds(State(self.state.clone()), axum::Extension(actor)).await)?;
        Ok(ToolJson(bounded(v)?))
    }

    #[tool(
        description = "Volumes whose applied StorageClass no longer matches their policy, or whose policy \
                        was deleted, limited to the caller's tenant unless admin. Read-only. Requires an \
                        operator-or-higher token."
    )]
    async fn policy_drift(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let drift = atlas_inventory::list_policy_drift(&self.state.pool)
            .await
            .map_err(internal_error)?;
        let scope = tenant_scope(self.state.config.auth_required, &actor);
        let mine = scope_by_tenant(json!(drift), scope);
        let count = mine.as_array().map_or(0, Vec::len);
        Ok(ToolJson(bounded(json!({ "drift": mine, "count": count }))?))
    }

    #[tool(
        description = "Backups whose source volume no longer exists, limited to the caller's tenant \
                        unless admin. Read-only: cleaning them up stays a REST call. Requires an \
                        operator-or-higher token."
    )]
    async fn orphan_backups(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let orphans = atlas_inventory::backups::list_orphans(&self.state.pool)
            .await
            .map_err(internal_error)?;
        let scope = tenant_scope(self.state.config.auth_required, &actor);
        let mine = scope_by_tenant(json!(orphans), scope);
        let count = mine.as_array().map_or(0, Vec::len);
        Ok(ToolJson(bounded(
            json!({ "orphan_backups": mine, "count": count }),
        )?))
    }

    #[tool(
        description = "Unified activity feed (jobs, audit and alerts), newest first. The feed carries no \
                        tenant, so a tenant-scoped token is refused: use list_audit, which is filtered \
                        by tenant. Read-only. Requires an operator-or-higher, unscoped-tenant token."
    )]
    async fn list_events(
        &self,
        Parameters(args): Parameters<EventsArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        if tenant_scope(self.state.config.auth_required, &actor).is_some() {
            return Err(McpError::invalid_request(
                "the event feed is not tenant-filtered; use list_audit for your tenant's activity",
                None,
            ));
        }
        let limit = args.limit.unwrap_or(50).clamp(1, 200);
        let rows = atlas_inventory::events::feed(&self.state.pool, limit)
            .await
            .map_err(internal_error)?;
        Ok(ToolJson(bounded(json!({ "events": rows }))?))
    }

    #[tool(
        description = "The provisioning policy catalogue: intent, storage class, access mode, volume \
                        mode. Static. Read-only."
    )]
    async fn list_policies(&self) -> Result<ToolJson<Value>, McpError> {
        let axum::Json(v) = governance::list_policies().await;
        Ok(ToolJson(v))
    }

    #[tool(
        description = "Recent audit-trail entries (who did what to which resource), newest first, \
                        limited to the caller's tenant unless admin. Request and result bodies are \
                        not included. Read-only. Requires an operator-or-higher token."
    )]
    async fn list_audit(
        &self,
        Parameters(args): Parameters<ListAuditArgs>,
        context: RequestContext<RoleServer>,
    ) -> Result<ToolJson<Value>, McpError> {
        let actor = self.operator(&context)?;
        let scope = tenant_scope(self.state.config.auth_required, &actor).map(str::to_owned);
        let limit = args
            .limit
            .unwrap_or(AUDIT_DEFAULT_LIMIT)
            .clamp(1, AUDIT_MAX_LIMIT);
        // A tenant-scoped caller's rows are filtered after the read, so fetch the maximum and trim.
        let fetch = if scope.is_some() {
            AUDIT_MAX_LIMIT * 5
        } else {
            limit
        };
        if let Some(r) = args.run_id.as_deref() {
            if !atlas_inventory::audit::valid_run_id(r) {
                return Err(McpError::invalid_params(
                    "run_id is not a valid run id",
                    None,
                ));
            }
        }
        let rows = atlas_inventory::audit::list_by_run(
            &self.state.pool,
            args.actor.as_deref(),
            args.action.as_deref(),
            args.resource_type.as_deref(),
            args.resource_id.as_deref(),
            args.run_id.as_deref(),
            fetch,
        )
        .await
        .map_err(internal_error)?;
        let rows = scope_by_tenant(json!(rows), scope.as_deref());
        let trimmed: Vec<Value> = rows
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .take(limit as usize)
            .map(|r| {
                let pick = |k: &str| r.get(k).cloned().unwrap_or(Value::Null);
                json!({
                    "created_at": pick("created_at"), "tenant_id": pick("tenant_id"),
                    "actor_id": pick("actor_id"), "action": pick("action"),
                    "resource_type": pick("resource_type"), "resource_id": pick("resource_id"),
                    "status": pick("status"), "run_id": pick("run_id"),
                })
            })
            .collect();
        Ok(ToolJson(bounded(json!(trimmed))?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tenant_filter_keeps_only_own_rows_and_drops_untagged() {
        let rows = json!([
            {"id": 1, "tenant_id": "acme"}, {"id": 2, "tenant_id": "globex"}, {"id": 3}
        ]);
        let mine = scope_by_tenant(rows.clone(), Some("acme"));
        assert_eq!(mine, json!([{"id": 1, "tenant_id": "acme"}]));
        assert_eq!(scope_by_tenant(rows.clone(), None), rows);
    }

    #[test]
    fn osd_tree_summary_lists_only_what_is_not_serving() {
        let tree = json!({"nodes": [
            {"id": -1, "type": "root", "name": "default"},
            {"id": 0, "type": "osd", "name": "osd.0", "status": "up", "reweight": 1.0},
            {"id": 1, "type": "osd", "name": "osd.1", "status": "down", "reweight": 0.0},
            {"id": 2, "type": "osd", "name": "osd.2", "status": "up", "reweight": 0.0},
        ]});
        let s = summarise_osd_tree(&tree);
        assert_eq!(s["osds"], 3);
        assert_eq!(s["osds_not_serving"], 2);
        assert_eq!(s["nodes_by_type"]["root"], 1);
        assert_eq!(
            summarise_osd_tree(&json!({"x": 1}))["status"],
            "unavailable"
        );
    }

    #[test]
    fn osd_list_is_capped_and_flagged() {
        let nodes: Vec<Value> = (0..80)
            .map(|i| json!({"type": "osd", "name": format!("osd.{i}"), "status": "down"}))
            .collect();
        let s = summarise_osd_tree(&json!({ "nodes": nodes }));
        assert_eq!(s["not_serving"].as_array().unwrap().len(), MAX_OSD_LISTED);
        assert_eq!(s["osds_not_serving"], 80);
        assert_eq!(s["truncated"], true);
    }

    #[test]
    fn oversized_responses_are_refused() {
        let big = json!({"x": "a".repeat(MAX_RESPONSE_BYTES + 1)});
        assert!(bounded(big).is_err());
        assert!(bounded(json!({"x": 1})).is_ok());
    }
}
