// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! gRPC edge (PDF §5.3): a typed contract for products, served alongside REST over the same
//! `AppState`. Read RPCs plus the async volume-create path (returns a job id).

use std::pin::Pin;

use tokio_stream::Stream;
use tonic::service::interceptor::InterceptedService;
use tonic::service::Interceptor;
use tonic::{Request, Response, Status};

use atlas_api_types::VolumeKind;

use crate::auth::CallerKind;
use crate::proto::atlas_storage_server::{AtlasStorage, AtlasStorageServer};
use crate::proto::{
    Alert, Bucket, Cluster, CreateSnapshotRequest, CreateVolumeReply, CreateVolumeRequest,
    DeleteVolumeRequest, Empty, ExpandVolumeRequest, GetJobRequest, GetVolumeRequest, HealthReply,
    HealthRequest, Job, JobReply, ListAlertsReply, ListAlertsRequest, ListBucketsReply,
    ListClustersReply, ListJobsReply, ListJobsRequest, ListPoolsReply, ListSchedulesReply,
    ListSchedulesRequest, ListSnapshotsReply, ListSnapshotsRequest, ListTenantsReply,
    ListVolumesByOwnerRequest, ListVolumesReply, MetricsSummary, Pool, Schedule, Snapshot, Tenant,
    Volume,
};
use crate::routes::util::{
    admit_capacity, check_pvc_namespace, enqueue_claimed, validate_volume_size, volume_create_key,
};
use crate::state::AppState;

/// The authenticated actor (id + role), injected into request extensions by the auth interceptor.
#[derive(Clone)]
pub struct GrpcActor {
    pub id: String,
    pub role: String,
    /// The token's tenant (`global` for anonymous/bootstrap); non-admin callers are scoped to it.
    pub tenant_id: String,
    /// The token id, checked against the revocation deny-list on every call (empty = not revocable).
    pub jti: String,
    /// The console session claim, checked on every call like the REST edge does.
    pub session: Option<String>,
    /// The token's issuer claim, checked the same way.
    pub issuer: Option<crate::auth::TokenIssuer>,
}

/// Build the tonic service with a JWT auth interceptor. When `auth_required` is false (dev), calls
/// pass through as `anonymous`; when true, a valid HS256 Bearer token in the `authorization`
/// metadata is required (mirrors the REST middleware).
// tonic's Interceptor must return `Result<_, Status>`; Status is large but this is the required
// signature, so silence the size lint.
#[allow(clippy::result_large_err)]
pub fn service(
    state: AppState,
) -> InterceptedService<AtlasStorageServer<GrpcService>, impl Interceptor + Clone> {
    let secret = state.config.jwt_secret.clone();
    let secret_previous = state.config.jwt_secret_previous.clone();
    let required = state.config.auth_required;
    let bootstrap = state.config.bootstrap_admin_token.clone();
    let rate = state.rate.clone();
    AtlasStorageServer::with_interceptor(
        GrpcService { state },
        move |mut req: Request<()>| -> Result<Request<()>, Status> {
            let (actor, kind) = if !required {
                let actor = GrpcActor {
                    id: "anonymous".into(),
                    role: "viewer".into(),
                    tenant_id: "global".into(),
                    jti: String::new(),
                    session: None,
                    issuer: None,
                };
                (actor, CallerKind::Anonymous)
            } else {
                let token = req
                    .metadata()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.strip_prefix("Bearer "));
                let Some(token) = token else {
                    return Err(Status::unauthenticated("missing bearer token"));
                };
                if bootstrap.as_deref().is_some_and(|boot| boot == token) {
                    let actor = GrpcActor {
                        id: "bootstrap".into(),
                        role: "admin".into(),
                        tenant_id: "global".into(),
                        jti: String::new(),
                        session: None,
                        issuer: None,
                    };
                    (actor, CallerKind::Bootstrap)
                } else {
                    match crate::auth::decode_token(token, &secret, secret_previous.as_deref()) {
                        // A scoped agent token is MCP-only (see `Claims::tools` and `Claims::scope`).
                        Ok(data)
                            if !data.claims.tools.is_empty() || data.claims.scope.is_some() =>
                        {
                            return Err(Status::permission_denied(
                                "this token is scoped to MCP tools and is not valid on gRPC",
                            ))
                        }
                        Ok(data) => {
                            let kind = match data.claims.session {
                                Some(_) => CallerKind::Console,
                                None => CallerKind::Token,
                            };
                            let actor = GrpcActor {
                                id: data.claims.sub,
                                role: data.claims.role,
                                tenant_id: data.claims.tenant_id,
                                jti: data.claims.jti,
                                session: data.claims.session,
                                issuer: data.claims.issuer,
                            };
                            (actor, kind)
                        }
                        Err(e) => {
                            return Err(Status::unauthenticated(format!("invalid token: {e}")))
                        }
                    }
                }
            };
            // Per-actor rate limit (mirrors the REST auth_middleware; disabled unless
            // ATLAS_RATE_LIMIT_RPM > 0), so the gRPC edge can't bypass the REST governance limit.
            if !rate.allow(&kind.rate_key(&actor.id)) {
                return Err(Status::resource_exhausted("rate limit exceeded"));
            }
            req.extensions_mut().insert(actor);
            Ok(req)
        },
    )
}

pub struct GrpcService {
    state: AppState,
}

fn internal(e: impl std::fmt::Display) -> Status {
    Status::internal(e.to_string())
}

fn app_status(e: atlas_common::AppError) -> Status {
    use atlas_common::AppError;
    match e {
        AppError::Validation(m) => Status::invalid_argument(m),
        AppError::Forbidden(m) => Status::permission_denied(m),
        AppError::NotFound(m) => Status::not_found(m),
        // The only conflict admission raises is an exceeded quota.
        AppError::Conflict(m) => Status::resource_exhausted(m),
        AppError::Unavailable(m) => Status::unavailable(m),
        e => internal(e),
    }
}

impl GrpcService {
    /// Reject a revoked token and return the tenant a non-admin caller is confined to (`None` =
    /// unrestricted: auth off, or an admin). The interceptor is synchronous and cannot reach the
    /// database, so every handler calls this first. Fails open on a database error, exactly like the
    /// REST middleware, so a transient blip cannot lock everyone out.
    #[allow(clippy::result_large_err)]
    async fn authorize<T>(&self, req: &Request<T>) -> Result<Option<String>, Status> {
        if !self.state.config.auth_required {
            return Ok(None);
        }
        let Some(ga) = req.extensions().get::<GrpcActor>() else {
            return Ok(None);
        };
        if !ga.jti.is_empty() {
            match atlas_inventory::tokens::is_revoked(&self.state.pool, &ga.jti).await {
                Ok(true) => return Err(Status::unauthenticated("token has been revoked")),
                Ok(false) => {}
                Err(e) => tracing::warn!("grpc token revocation check failed: {e}"),
            }
        }
        if let Some(session) = &ga.session {
            match crate::session::is_current(&self.state, &ga.id, &ga.role, &ga.tenant_id, session)
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    return Err(Status::unauthenticated("session has ended: sign in again"))
                }
                Err(e) => {
                    tracing::warn!("grpc session check failed: {e:#}");
                    return Err(Status::unavailable(
                        "could not check the session, try again",
                    ));
                }
            }
        }
        if let Some(issuer) = &ga.issuer {
            match crate::session::issuer_is_current(&self.state, issuer).await {
                Ok(true) => {}
                Ok(false) => return Err(Status::unauthenticated(crate::session::ISSUER_ENDED)),
                Err(e) => {
                    tracing::warn!("grpc token issuer check failed: {e:#}");
                    return Err(Status::unavailable(
                        "could not check the token issuer, try again",
                    ));
                }
            }
        }
        if crate::auth::role_level(&ga.role) >= crate::auth::ROLE_ADMIN {
            Ok(None)
        } else {
            Ok(Some(ga.tenant_id.clone()))
        }
    }

    /// The tenant a caller is confined to on fleet-wide reads: `None` for an admin, auth off, and the
    /// platform `global` tenant (REST `confined_tenant`).
    fn confined(scope: Option<&str>) -> Option<&str> {
        scope.filter(|t| *t != "global")
    }

    /// The clusters a tenant-confined caller may see: those holding at least one of its volumes (the
    /// `GET /fleet` rule). `None` means unconfined.
    #[allow(clippy::result_large_err)]
    async fn visible_clusters(
        &self,
        scope: Option<&str>,
    ) -> Result<Option<std::collections::HashSet<String>>, Status> {
        let Some(t) = Self::confined(scope) else {
            return Ok(None);
        };
        Ok(Some(
            atlas_inventory::fleet(&self.state.pool, Some(t))
                .await
                .map_err(internal)?
                .iter()
                .filter_map(|r| r["cluster_id"].as_str().map(str::to_string))
                .collect(),
        ))
    }

    /// 404 (not 403, so ids can't be probed) when a tenant-scoped caller names another tenant's volume.
    #[allow(clippy::result_large_err)]
    async fn check_volume_tenant(
        &self,
        scope: Option<&str>,
        volume_id: &str,
    ) -> Result<(), Status> {
        if let Some(t) = scope {
            let owner = atlas_inventory::volume_tenant(&self.state.pool, volume_id)
                .await
                .map_err(internal)?;
            if owner != t {
                return Err(Status::not_found(format!("volume {volume_id}")));
            }
        }
        Ok(())
    }

    /// A job, or 404 when it does not exist or belongs to another tenant than a scoped caller's.
    #[allow(clippy::result_large_err)]
    async fn job_in_scope(
        &self,
        scope: Option<&str>,
        id: &str,
    ) -> Result<atlas_api_types::JobRecord, Status> {
        atlas_inventory::jobs::get_job(&self.state.pool, id)
            .await
            .map_err(internal)?
            .filter(|j| scope.is_none_or(|t| j.tenant_id == t))
            .ok_or_else(|| Status::not_found(format!("job {id}")))
    }

    /// The reply for a `volume.create` job, naming the volume that job was asked to make (an
    /// idempotent repeat answers with the original request's).
    #[allow(clippy::result_large_err)]
    async fn create_reply(
        &self,
        job: atlas_api_types::JobRecord,
    ) -> Result<Response<CreateVolumeReply>, Status> {
        let request = atlas_inventory::jobs::request(&self.state.pool, &job.id)
            .await
            .map_err(internal)?;
        Ok(Response::new(CreateVolumeReply {
            volume_id: request["volume_id"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            job_id: job.id,
            state: job.state,
        }))
    }

    /// Resolve the request actor and enforce a minimum role (only when auth is enabled). Returns the
    /// actor id to attribute the job to, or `permission_denied`. Mirrors the REST `require_role`.
    #[allow(clippy::result_large_err)]
    fn require_role<T>(&self, req: &Request<T>, min_role: u8) -> Result<String, Status> {
        let ga = req.extensions().get::<GrpcActor>().cloned();
        let actor = ga
            .as_ref()
            .map(|a| a.id.clone())
            .unwrap_or_else(|| "grpc".into());
        if self.state.config.auth_required {
            let role = ga.as_ref().map(|a| a.role.as_str()).unwrap_or("viewer");
            if crate::auth::role_level(role) < min_role {
                return Err(Status::permission_denied("insufficient role"));
            }
        }
        Ok(actor)
    }
}

fn kind_str(k: VolumeKind) -> String {
    match k {
        VolumeKind::Block => "block",
        VolumeKind::Filesystem => "filesystem",
        VolumeKind::Object => "object",
    }
    .into()
}

fn health_str(h: atlas_api_types::Health) -> String {
    match h {
        atlas_api_types::Health::Ok => "ok",
        atlas_api_types::Health::Warn => "warn",
        atlas_api_types::Health::Critical => "critical",
        atlas_api_types::Health::Unknown => "unknown",
    }
    .into()
}

#[tonic::async_trait]
impl AtlasStorage for GrpcService {
    async fn health(&self, req: Request<HealthRequest>) -> Result<Response<HealthReply>, Status> {
        self.authorize(&req).await?;
        Ok(Response::new(HealthReply {
            status: "ok".into(),
            version: env!("CARGO_PKG_VERSION").into(),
        }))
    }

    async fn list_clusters(
        &self,
        req: Request<Empty>,
    ) -> Result<Response<ListClustersReply>, Status> {
        let scope = self.authorize(&req).await?;
        // A tenant-confined caller sees only the clusters holding its volumes (REST `GET /clusters`,
        // the `GET /fleet` rule). The platform `global` tenant is unconfined, as in REST.
        let visible = self.visible_clusters(scope.as_deref()).await?;
        let clusters = atlas_inventory::list_clusters(&self.state.pool)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|c| visible.as_ref().is_none_or(|v| v.contains(&c.id)))
            .map(|c| Cluster {
                id: c.id,
                name: c.name,
                health: health_str(c.health),
                raw_capacity_bytes: c.raw_capacity_bytes.unwrap_or(0),
                used_capacity_bytes: c.used_capacity_bytes.unwrap_or(0),
                available_capacity_bytes: c.available_capacity_bytes.unwrap_or(0),
            })
            .collect();
        Ok(Response::new(ListClustersReply { clusters }))
    }

    async fn list_pools(&self, req: Request<Empty>) -> Result<Response<ListPoolsReply>, Status> {
        let scope = self.authorize(&req).await?;
        // Same rule as REST `GET /pools`: only the pools of clusters holding the caller's volumes.
        let visible = self.visible_clusters(scope.as_deref()).await?;
        let pools = atlas_inventory::list_pools(&self.state.pool)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|p| visible.as_ref().is_none_or(|v| v.contains(&p.cluster_id)))
            .map(|p| Pool {
                id: p.id,
                name: p.name,
                kind: p.kind,
                used_bytes: p.used_bytes.unwrap_or(0),
                max_bytes: p.max_bytes.unwrap_or(0),
                health: health_str(p.health),
            })
            .collect();
        Ok(Response::new(ListPoolsReply { pools }))
    }

    async fn list_volumes(
        &self,
        req: Request<Empty>,
    ) -> Result<Response<ListVolumesReply>, Status> {
        let scope = self.authorize(&req).await?;
        let volumes = atlas_inventory::list_volumes_filtered(
            &self.state.pool,
            None,
            scope.as_deref(),
            None,
            None,
        )
        .await
        .map_err(internal)?
        .into_iter()
        .map(volume_to_proto)
        .collect();
        Ok(Response::new(ListVolumesReply { volumes }))
    }

    async fn get_volume(&self, req: Request<GetVolumeRequest>) -> Result<Response<Volume>, Status> {
        let scope = self.authorize(&req).await?;
        let id = req.into_inner().id;
        let v = atlas_inventory::get_volume(&self.state.pool, &id)
            .await
            .map_err(internal)?
            .ok_or_else(|| Status::not_found(format!("volume {id}")))?;
        self.check_volume_tenant(scope.as_deref(), &id).await?;
        Ok(Response::new(volume_to_proto(v)))
    }

    async fn create_volume(
        &self,
        req: Request<CreateVolumeRequest>,
    ) -> Result<Response<CreateVolumeReply>, Status> {
        let ga = req.extensions().get::<GrpcActor>().cloned();
        let actor = ga
            .as_ref()
            .map(|a| a.id.clone())
            .unwrap_or_else(|| "grpc".into());
        // RBAC: creating a volume requires operator (enforced only when auth is on).
        if self.state.config.auth_required {
            let role = ga.as_ref().map(|a| a.role.as_str()).unwrap_or("viewer");
            if crate::auth::role_level(role) < crate::auth::ROLE_OPERATOR {
                return Err(Status::permission_denied("requires operator role"));
            }
        }
        let scope = self.authorize(&req).await?;
        let r = req.into_inner();
        if r.name.trim().is_empty() {
            return Err(Status::invalid_argument("name is required"));
        }
        validate_volume_size("size_bytes", r.size_bytes).map_err(app_status)?;
        let policy = (!r.policy.is_empty()).then_some(r.policy.as_str());
        let placement = atlas_policy::resolve(policy, VolumeKind::Block, None)
            .map_err(Status::invalid_argument)?;
        let namespace = if r.namespace.is_empty() {
            "default".to_string()
        } else {
            r.namespace
        };
        let tenant_id = if r.tenant_id.is_empty() {
            "global".to_string()
        } else {
            r.tenant_id
        };
        // A tenant-scoped operator may only create for its own tenant (mirrors REST create_volume).
        if let Some(t) = scope.as_deref() {
            if tenant_id != t {
                return Err(Status::permission_denied(format!(
                    "actor '{actor}' may only create volumes for tenant '{t}'"
                )));
            }
        }
        check_pvc_namespace(&self.state, scope.as_deref(), &namespace).map_err(app_status)?;
        let volume_id = atlas_common::ids::volume_id();
        let job_id = atlas_common::ids::job_id();
        let idem = volume_create_key(
            &tenant_id,
            CEPH_BACKEND_ID,
            &namespace,
            &r.name,
            r.size_bytes,
            &placement.storage_class,
        );
        if let Some(job) = atlas_inventory::jobs::find_by_idempotency(&self.state.pool, &idem)
            .await
            .map_err(internal)?
        {
            return self.create_reply(job).await;
        }
        // Tenant quota admission (PDF §14): reject a create that would exceed the tenant's limits.
        admit_capacity(
            &self.state.pool,
            &tenant_id,
            &job_id,
            &volume_id,
            r.size_bytes,
        )
        .await
        .map_err(app_status)?;
        let owner =
            r.owner
                .as_ref()
                .filter(|o| !o.product.is_empty())
                .map(|o| atlas_jobs::OwnerRef {
                    product: o.product.clone(),
                    resource_type: o.resource_type.clone(),
                    resource_id: o.resource_id.clone(),
                    role: if o.role.is_empty() {
                        "owner".into()
                    } else {
                        o.role.clone()
                    },
                });
        let spec = atlas_jobs::JobSpec::VolumeCreate {
            volume_id: volume_id.clone(),
            backend_id: CEPH_BACKEND_ID.into(),
            name: r.name,
            namespace,
            storage_class: placement.storage_class,
            access_mode: placement.access_mode,
            volume_mode: placement.volume_mode,
            size_bytes: r.size_bytes,
            kind: "block".into(),
            policy: Some(placement.intent),
            owner,
        };
        let job = enqueue_claimed(&self.state, &job_id, &tenant_id, &actor, spec, Some(&idem))
            .await
            .map_err(app_status)?;
        self.create_reply(job).await
    }

    async fn delete_volume(
        &self,
        req: Request<DeleteVolumeRequest>,
    ) -> Result<Response<JobReply>, Status> {
        let actor = self.require_role(&req, crate::auth::ROLE_ADMIN)?;
        self.authorize(&req).await?;
        let body = req.into_inner();
        let id = body.id;
        let vol = atlas_inventory::get_volume(&self.state.pool, &id)
            .await
            .map_err(internal)?
            .ok_or_else(|| Status::not_found(format!("volume {id}")))?;
        let sc = vol
            .storage_class_name
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase();
        let needs_confirm =
            sc.contains("prod") || sc.contains("production") || sc.contains("database");
        if needs_confirm && !body.confirm {
            return Err(Status::failed_precondition(
                "confirm=true is required to delete this volume (production / protected class)",
            ));
        }
        crate::routes::volumes::refuse_if_snapshots(&self.state.pool, &id)
            .await
            .map_err(|e| match e {
                atlas_common::AppError::Conflict(m) => Status::failed_precondition(m),
                e => internal(e),
            })?;
        let namespace = vol
            .kubernetes_namespace
            .ok_or_else(|| Status::failed_precondition("volume has no kubernetes namespace"))?;
        let pvc_name = vol
            .pvc_name
            .ok_or_else(|| Status::failed_precondition("volume has no pvc"))?;
        let tenant = atlas_inventory::volume_tenant(&self.state.pool, &id)
            .await
            .map_err(internal)?;
        let job_id = atlas_common::ids::job_id();
        let spec = atlas_jobs::JobSpec::VolumeDelete {
            volume_id: id.clone(),
            namespace,
            pvc_name,
        };
        let job = self
            .state
            .jobs
            .enqueue(&job_id, &tenant, &actor, spec, None)
            .await
            .map_err(internal)?;
        Ok(Response::new(JobReply {
            job_id: job.id,
            state: job.state,
        }))
    }

    async fn expand_volume(
        &self,
        req: Request<ExpandVolumeRequest>,
    ) -> Result<Response<JobReply>, Status> {
        let actor = self.require_role(&req, crate::auth::ROLE_OPERATOR)?;
        let scope = self.authorize(&req).await?;
        let r = req.into_inner();
        self.check_volume_tenant(scope.as_deref(), &r.id).await?;
        let vol = atlas_inventory::get_volume(&self.state.pool, &r.id)
            .await
            .map_err(internal)?
            .ok_or_else(|| Status::not_found(format!("volume {}", r.id)))?;
        if r.new_size_bytes <= vol.size_bytes {
            return Err(Status::invalid_argument(
                "new_size_bytes must be larger than the current size",
            ));
        }
        let namespace = vol
            .kubernetes_namespace
            .ok_or_else(|| Status::failed_precondition("volume has no kubernetes namespace"))?;
        let pvc_name = vol
            .pvc_name
            .ok_or_else(|| Status::failed_precondition("volume has no pvc"))?;
        validate_volume_size("new_size_bytes", r.new_size_bytes).map_err(app_status)?;
        let tenant = atlas_inventory::volume_tenant(&self.state.pool, &r.id)
            .await
            .map_err(internal)?;
        let job_id = atlas_common::ids::job_id();
        let spec = atlas_jobs::JobSpec::VolumeExpand {
            volume_id: r.id.clone(),
            namespace,
            pvc_name,
            new_size_bytes: r.new_size_bytes,
        };
        admit_capacity(&self.state.pool, &tenant, &job_id, &r.id, r.new_size_bytes)
            .await
            .map_err(app_status)?;
        let job = enqueue_claimed(&self.state, &job_id, &tenant, &actor, spec, None)
            .await
            .map_err(app_status)?;
        Ok(Response::new(JobReply {
            job_id: job.id,
            state: job.state,
        }))
    }

    async fn list_snapshots(
        &self,
        req: Request<ListSnapshotsRequest>,
    ) -> Result<Response<ListSnapshotsReply>, Status> {
        let scope = self.authorize(&req).await?;
        let vid = req.into_inner().volume_id;
        let filter = (!vid.trim().is_empty()).then_some(vid.as_str());
        let snapshots = atlas_inventory::snapshots::list_snapshots(&self.state.pool, filter)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|s| scope.as_deref().is_none_or(|t| s.tenant_id == t))
            .map(|s| Snapshot {
                id: s.id,
                volume_id: s.volume_id,
                name: s.name,
                state: s.state,
                protected: s.protected,
                created_at: s.created_at.unwrap_or_default(),
            })
            .collect();
        Ok(Response::new(ListSnapshotsReply { snapshots }))
    }

    async fn create_snapshot(
        &self,
        req: Request<CreateSnapshotRequest>,
    ) -> Result<Response<JobReply>, Status> {
        let actor = self.require_role(&req, crate::auth::ROLE_OPERATOR)?;
        let scope = self.authorize(&req).await?;
        let r = req.into_inner();
        if r.volume_id.trim().is_empty() {
            return Err(Status::invalid_argument("volume_id is required"));
        }
        self.check_volume_tenant(scope.as_deref(), &r.volume_id)
            .await?;
        let vol = atlas_inventory::get_volume(&self.state.pool, &r.volume_id)
            .await
            .map_err(internal)?
            .ok_or_else(|| Status::not_found(format!("volume {}", r.volume_id)))?;
        let namespace = vol
            .kubernetes_namespace
            .ok_or_else(|| Status::failed_precondition("volume has no kubernetes namespace"))?;
        let pvc_name = vol
            .pvc_name
            .ok_or_else(|| Status::failed_precondition("volume has no pvc"))?;
        let snapshot_id = atlas_common::ids::snapshot_id();
        let name = if r.name.trim().is_empty() {
            format!("{}-{}", vol.name, &snapshot_id[5..])
        } else {
            r.name
        };
        let tenant = atlas_inventory::volume_tenant(&self.state.pool, &r.volume_id)
            .await
            .map_err(internal)?;
        let job_id = atlas_common::ids::job_id();
        let spec = atlas_jobs::JobSpec::SnapshotCreate {
            snapshot_id,
            volume_id: r.volume_id,
            name,
            namespace,
            pvc_name,
            snapshot_class: "zyvor-rbd-snapclass".into(),
        };
        let job = self
            .state
            .jobs
            .enqueue(&job_id, &tenant, &actor, spec, None)
            .await
            .map_err(internal)?;
        Ok(Response::new(JobReply {
            job_id: job.id,
            state: job.state,
        }))
    }

    async fn list_volumes_by_owner(
        &self,
        req: Request<ListVolumesByOwnerRequest>,
    ) -> Result<Response<ListVolumesReply>, Status> {
        let scope = self.authorize(&req).await?;
        let r = req.into_inner();
        if r.product.trim().is_empty() {
            return Err(Status::invalid_argument("product is required"));
        }
        let resource_id = (!r.resource_id.trim().is_empty()).then_some(r.resource_id.as_str());
        let mut volumes = Vec::new();
        for v in atlas_inventory::list_volumes_by_owner(&self.state.pool, &r.product, resource_id)
            .await
            .map_err(internal)?
        {
            if self
                .check_volume_tenant(scope.as_deref(), &v.id)
                .await
                .is_ok()
            {
                volumes.push(volume_to_proto(v));
            }
        }
        Ok(Response::new(ListVolumesReply { volumes }))
    }

    async fn get_job(&self, req: Request<GetJobRequest>) -> Result<Response<Job>, Status> {
        let scope = self.authorize(&req).await?;
        let id = req.into_inner().id;
        let j = self.job_in_scope(scope.as_deref(), &id).await?;
        Ok(Response::new(job_to_proto(j)))
    }

    async fn list_jobs(
        &self,
        req: Request<ListJobsRequest>,
    ) -> Result<Response<ListJobsReply>, Status> {
        let scope = self.authorize(&req).await?;
        let r = req.into_inner();
        let limit = if r.limit <= 0 { 50 } else { i64::from(r.limit) };
        let state = (!r.state.trim().is_empty()).then_some(r.state.as_str());
        let (jobs, _) = atlas_inventory::jobs::list_jobs_page(
            &self.state.pool,
            scope.as_deref(),
            state,
            limit,
            0,
        )
        .await
        .map_err(internal)?;
        let jobs = jobs.into_iter().map(job_to_proto).collect();
        Ok(Response::new(ListJobsReply { jobs }))
    }

    type WatchJobStream = Pin<Box<dyn Stream<Item = Result<Job, Status>> + Send>>;

    /// Stream a job on each state change until it reaches a terminal state (or a ~2 min cap).
    async fn watch_job(
        &self,
        req: Request<GetJobRequest>,
    ) -> Result<Response<Self::WatchJobStream>, Status> {
        let scope = self.authorize(&req).await?;
        let id = req.into_inner().id;
        self.job_in_scope(scope.as_deref(), &id).await?;
        let pool = self.state.pool.clone();
        let stream = async_stream::try_stream! {
            let mut last = String::new();
            for _ in 0..240 {
                match atlas_inventory::jobs::get_job(&pool, &id).await.map_err(internal)? {
                    Some(j) => {
                        let terminal = j.state == "succeeded" || j.state == "failed";
                        if j.state != last {
                            last = j.state.clone();
                            yield job_to_proto(j);
                        }
                        if terminal {
                            break;
                        }
                    }
                    None => Err(Status::not_found(format!("job {id}")))?,
                }
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
        };
        Ok(Response::new(Box::pin(stream) as Self::WatchJobStream))
    }

    async fn list_alerts(
        &self,
        req: Request<ListAlertsRequest>,
    ) -> Result<Response<ListAlertsReply>, Status> {
        let scope = self.authorize(&req).await?;
        let state = req.into_inner().state;
        let filter = (!state.is_empty()).then_some(state.as_str());
        let tenant = scope.as_deref().filter(|t| *t != "global");
        let alerts = atlas_inventory::alerts::list_for(&self.state.pool, filter, tenant)
            .await
            .map_err(internal)?
            .into_iter()
            .map(|a| Alert {
                id: a.id,
                severity: a.severity,
                title: a.title,
                description: a.description,
                state: a.state,
                resource_id: a.resource_id,
            })
            .collect();
        Ok(Response::new(ListAlertsReply { alerts }))
    }

    async fn get_metrics_summary(
        &self,
        req: Request<Empty>,
    ) -> Result<Response<MetricsSummary>, Status> {
        let scope = self.authorize(&req).await?;
        // Same rule as REST `GET /metrics/summary`: a tenant gets its own counts, infra figures zeroed.
        let v = match Self::confined(scope.as_deref()) {
            Some(t) => atlas_inventory::metrics_summary_for_tenant(&self.state.pool, t).await,
            None => atlas_inventory::metrics_summary(&self.state.pool).await,
        }
        .map_err(internal)?;
        let io = v.get("client_io").cloned().unwrap_or(serde_json::json!({}));
        let rec = v.get("recovery").cloned().unwrap_or(serde_json::json!({}));
        Ok(Response::new(MetricsSummary {
            raw_capacity_bytes: v["raw_capacity_bytes"].as_i64().unwrap_or(0),
            used_capacity_bytes: v["used_capacity_bytes"].as_i64().unwrap_or(0),
            available_capacity_bytes: v["available_capacity_bytes"].as_i64().unwrap_or(0),
            used_capacity_percent: v["used_capacity_percent"].as_f64().unwrap_or(0.0),
            clusters: v["clusters"].as_i64().unwrap_or(0),
            pools: v["pools"].as_i64().unwrap_or(0),
            volumes: v["volumes"].as_i64().unwrap_or(0),
            snapshots: v["snapshots"].as_i64().unwrap_or(0),
            buckets: v["buckets"].as_i64().unwrap_or(0),
            backups: v["backups"].as_i64().unwrap_or(0),
            read_ops_total: io["read_ops_total"].as_f64().unwrap_or(0.0),
            write_ops_total: io["write_ops_total"].as_f64().unwrap_or(0.0),
            pg_recovering: rec["pg_recovering"].as_i64().unwrap_or(0),
            pg_backfilling: rec["pg_backfilling"].as_i64().unwrap_or(0),
            objects_degraded: rec["objects_degraded"].as_i64().unwrap_or(0),
        }))
    }

    async fn list_buckets(
        &self,
        req: Request<Empty>,
    ) -> Result<Response<ListBucketsReply>, Status> {
        let scope = self.authorize(&req).await?;
        let buckets = atlas_inventory::buckets::list_buckets(&self.state.pool)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|b| scope.as_deref().is_none_or(|t| b.tenant_id == t))
            .map(|b| Bucket {
                id: b.id,
                name: b.name,
                bucket_name: b.bucket_name.unwrap_or_default(),
                state: b.state,
                tenant_id: b.tenant_id,
                namespace: b.namespace.unwrap_or_default(),
                endpoint: b.endpoint.unwrap_or_default(),
            })
            .collect();
        Ok(Response::new(ListBucketsReply { buckets }))
    }

    async fn list_tenants(
        &self,
        req: Request<Empty>,
    ) -> Result<Response<ListTenantsReply>, Status> {
        let scope = self.authorize(&req).await?;
        // Inventory overview keys tenants by `tenant_id` only (no separate display name).
        let tenants = atlas_inventory::tenants::list_overview(&self.state.pool)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|t| scope.as_deref().is_none_or(|s| t.tenant_id == s))
            .map(|t| Tenant {
                id: t.tenant_id.clone(),
                name: t.tenant_id,
            })
            .collect();
        Ok(Response::new(ListTenantsReply { tenants }))
    }

    async fn list_schedules(
        &self,
        req: Request<ListSchedulesRequest>,
    ) -> Result<Response<ListSchedulesReply>, Status> {
        let scope = self.authorize(&req).await?;
        let q = req.into_inner();
        let volume = if q.volume_id.is_empty() {
            None
        } else {
            Some(q.volume_id.as_str())
        };
        let schedules = atlas_inventory::schedules::list(&self.state.pool, volume)
            .await
            .map_err(internal)?
            .into_iter()
            .filter(|s| scope.as_deref().is_none_or(|t| s.tenant_id == t))
            .map(|s| Schedule {
                id: s.id,
                tenant_id: s.tenant_id,
                volume_id: s.volume_id,
                kind: s.kind,
                mode: s.mode,
                interval_secs: s.interval_secs,
                keep: s.keep,
                enabled: s.enabled,
                next_run_at: s.next_run_at,
            })
            .collect();
        Ok(Response::new(ListSchedulesReply { schedules }))
    }
}

/// The single Ceph backend id (mirrors startup::CEPH_BACKEND_ID).
pub const CEPH_BACKEND_ID: &str = "bkd_ceph_lab";

fn job_to_proto(j: atlas_api_types::JobRecord) -> Job {
    Job {
        id: j.id,
        job_type: j.job_type,
        state: j.state,
        progress_percent: j.progress_percent,
        error: j.error.unwrap_or_default(),
    }
}

fn volume_to_proto(v: atlas_api_types::StorageVolume) -> Volume {
    Volume {
        id: v.id,
        name: v.name,
        kind: kind_str(v.kind),
        size_bytes: v.size_bytes,
        state: v.state,
        pvc_name: v.pvc_name.unwrap_or_default(),
        storage_class: v.storage_class_name.unwrap_or_default(),
        namespace: v.kubernetes_namespace.unwrap_or_default(),
    }
}
