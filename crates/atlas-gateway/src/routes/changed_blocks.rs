// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Changed block tracking for Ceph RBD volumes (`docs/CHANGED_BLOCKS.md`).

use atlas_api_types::{BlockExtentOptions, BlockExtentPage};
use atlas_common::{AppError, AppResult};
use axum::extract::{Extension, Path, Query, State};
use axum::Json;
use serde::{Deserialize, Serialize};

use crate::auth::Actor;
use crate::state::AppState;

const DEFAULT_RESULTS: u32 = 4096;
const MAX_RESULTS: u32 = 65_536;

#[derive(Debug, Deserialize)]
pub(crate) struct ChangedQuery {
    from: Option<String>,
    to: String,
    #[serde(default)]
    start_offset: u64,
    max_results: Option<u32>,
    #[serde(default)]
    whole_object: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct ChangedBlocks {
    volume_id: String,
    from: Option<String>,
    to: String,
    #[serde(flatten)]
    page: BlockExtentPage,
}

/// `GET /volumes/{id}/changed-blocks?from=&to=` — the extents that differ between two RBD
/// snapshots, or those allocated at `to`. Admin only: it shows the layout of a volume's data.
pub(crate) async fn volume_changed_blocks(
    State(s): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Query(q): Query<ChangedQuery>,
) -> AppResult<Json<ChangedBlocks>> {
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
    let unsupported = || AppError::Validation("changed blocks need a Ceph RBD volume".to_string());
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
    let opts = BlockExtentOptions {
        start_offset: q.start_offset,
        max_results: q
            .max_results
            .unwrap_or(DEFAULT_RESULTS)
            .clamp(1, MAX_RESULTS),
        whole_object: q.whole_object,
    };
    let page = driver
        .changed_extents(native, q.from.as_deref(), &q.to, opts)
        .await
        .map_err(|e| match e {
            atlas_driver_core::DriverError::NotImplemented(_) => unsupported(),
            e => super::volumes::driver_error(e),
        })?;
    Ok(Json(ChangedBlocks {
        volume_id: id,
        from: q.from,
        to: q.to,
        page,
    }))
}
