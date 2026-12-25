// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
//! Real Ceph driver: parses `ceph`/`rbd` CLI JSON into Atlas DTOs.

use async_trait::async_trait;
use atlas_api_types::{
    DiscoveryResult, Health, MetricSample, Osd, StorageCluster, StorageHealth, StoragePool,
    StorageVolume, VolumeKind,
};
use atlas_driver_core::{DriverError, StorageDriver};

use crate::dedup::{scan_export_diff, ScanEnd};
use crate::endpoint::CephEndpoint;

/// Live Ceph backend accessed through the `ceph`/`rbd` CLIs.
pub struct RealCephDriver {
    backend_id: String,
    endpoint: CephEndpoint,
}

impl RealCephDriver {
    /// The host's default Ceph config (`ceph` / `rbd` with no `--conf` or `--mon-host`).
    pub fn new(backend_id: impl Into<String>) -> Self {
        Self {
            backend_id: backend_id.into(),
            endpoint: CephEndpoint::default(),
        }
    }

    /// A cluster named by monitor addresses and/or a config file on this host.
    pub fn external(backend_id: impl Into<String>, endpoint: CephEndpoint) -> Result<Self, String> {
        if !endpoint.is_configured() {
            return Err(
                "invalid: external Ceph needs mon_host or conf_path (a keyring path alone cannot find the monitors)"
                    .into(),
            );
        }
        Ok(Self {
            backend_id: backend_id.into(),
            endpoint,
        })
    }

    fn prefix(&self) -> Vec<String> {
        self.endpoint.cli_args()
    }

    async fn ceph(&self, args: &[&str]) -> Result<serde_json::Value, DriverError> {
        crate::cmd::ceph_cmd_at(&self.prefix(), args).await
    }

    async fn rbd(&self, args: &[&str]) -> Result<serde_json::Value, DriverError> {
        crate::cmd::rbd_cmd_at(&self.prefix(), args).await
    }

    fn block_conf(&self) -> Result<String, DriverError> {
        if let Some(conf) = &self.endpoint.conf_path {
            return Ok(conf.clone());
        }
        if self.endpoint.is_configured() {
            return Err(DriverError::Backend(
                "invalid: external Ceph block I/O needs conf_path (a ceph.conf that names the monitors and keyring)"
                    .into(),
            ));
        }
        Ok(std::env::var("CEPH_CONF").unwrap_or_else(|_| "/etc/ceph/ceph.conf".into()))
    }

    async fn cluster_from_status(&self) -> Result<(StorageCluster, StorageHealth), DriverError> {
        let status = self.ceph(&["status"]).await?;
        let df = self.ceph(&["df", "detail"]).await?;

        let fsid = status
            .get("fsid")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown")
            .to_string();
        let health = map_health(
            status
                .pointer("/health/status")
                .and_then(|v| v.as_str())
                .unwrap_or("HEALTH_UNKNOWN"),
        );

        let stats = df.get("stats");
        let raw = stats
            .and_then(|s| s.get("total_bytes"))
            .and_then(|v| v.as_i64());
        let used = stats
            .and_then(|s| s.get("total_used_bytes"))
            .and_then(|v| v.as_i64());
        let avail = stats
            .and_then(|s| s.get("total_avail_bytes"))
            .and_then(|v| v.as_i64());

        let recovering = status
            .pointer("/pgmap/recovering_bytes_per_sec")
            .and_then(|v| v.as_i64())
            .map(|b| b > 0)
            .unwrap_or(false);
        let degraded = status
            .pointer("/pgmap/degraded_objects")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let summary = status
            .pointer("/health/status")
            .and_then(|v| v.as_str())
            .unwrap_or("HEALTH_UNKNOWN")
            .to_string();

        let cluster = StorageCluster {
            id: format!("cls_{fsid}"),
            backend_id: self.backend_id.clone(),
            name: self.backend_id.clone(),
            native_fsid: Some(fsid),
            health,
            raw_capacity_bytes: raw,
            used_capacity_bytes: used,
            available_capacity_bytes: avail,
        };
        let storage_health = StorageHealth {
            status: health,
            summary,
            raw_capacity_bytes: raw,
            used_capacity_bytes: used,
            available_capacity_bytes: avail,
            recovering,
            degraded_objects: degraded,
        };
        Ok((cluster, storage_health))
    }

    async fn pools_for(&self, cluster_id: &str) -> Result<Vec<StoragePool>, DriverError> {
        let df = self.ceph(&["df", "detail"]).await?;
        let empty = vec![];
        let pools = df.get("pools").and_then(|v| v.as_array()).unwrap_or(&empty);
        Ok(pools
            .iter()
            .map(|p| {
                let name = p
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let id = p
                    .get("id")
                    .and_then(|v| v.as_i64())
                    .map(|n| format!("pool_{n}"))
                    .unwrap_or_else(|| format!("pool_{name}"));
                StoragePool {
                    id,
                    cluster_id: cluster_id.to_string(),
                    kind: pool_kind_from_name(&name),
                    name,
                    device_class: None,
                    replica_size: None,
                    used_bytes: p.pointer("/stats/bytes_used").and_then(|v| v.as_i64()),
                    max_bytes: p.pointer("/stats/max_avail").and_then(|v| v.as_i64()),
                    health: Health::Ok,
                }
            })
            .collect())
    }

    async fn osds_for(&self, cluster_id: &str) -> Result<Vec<Osd>, DriverError> {
        let tree = self.ceph(&["osd", "tree"]).await?;
        let empty = vec![];
        let nodes = tree
            .get("nodes")
            .and_then(|v| v.as_array())
            .unwrap_or(&empty);
        let host_of = osd_host_map(nodes);
        Ok(nodes
            .iter()
            .filter(|n| n.get("type").and_then(|v| v.as_str()) == Some("osd"))
            .filter_map(|n| {
                let id = n.get("id").and_then(|v| v.as_i64())?;
                let up = n.get("status").and_then(|v| v.as_str()) == Some("up");
                Some(Osd {
                    id,
                    cluster_id: cluster_id.to_string(),
                    up,
                    in_cluster: n
                        .get("reweight")
                        .and_then(|v| v.as_f64())
                        .map(|r| r > 0.0)
                        .unwrap_or(up),
                    device_class: n
                        .get("device_class")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    host: host_of.get(&id).cloned(),
                    used_bytes: None,
                    capacity_bytes: None,
                })
            })
            .collect())
    }
}

/// Ceiling on one extent listing.
const EXTENT_LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

#[async_trait]
impl StorageDriver for RealCephDriver {
    fn backend_id(&self) -> &str {
        &self.backend_id
    }

    async fn ceph_pool_mirror_info(&self, pool: &str) -> Result<serde_json::Value, DriverError> {
        self.rbd(&["mirror", "pool", "info", pool]).await
    }

    async fn estimate_dedup(
        &self,
        pool: &str,
        opts: atlas_api_types::DedupEstimateOptions,
    ) -> Result<atlas_api_types::DedupEstimate, DriverError> {
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_secs(opts.max_secs.max(1));
        // Only RBD pools hold images; `pool` goes into `rbd` as an argument, not a shell string.
        let known = self.list_pools().await?;
        if !known.iter().any(|p| p.name == pool && p.kind == "rbd") {
            return Err(DriverError::Backend(format!(
                "invalid: '{pool}' is not an RBD pool on this cluster"
            )));
        }
        let used: std::collections::HashMap<String, i64> =
            crate::cmd::rbd_du_pool_at(&self.prefix(), pool)
                .await?
                .into_iter()
                .collect();
        let total: u64 = used.values().map(|&u| u.max(0) as u64).sum();
        let mut images = crate::cmd::rbd_list_at(&self.prefix(), pool).await?;
        images.sort_by_key(|i| std::cmp::Reverse(used.get(i).copied().unwrap_or(0)));
        let mut scanner = atlas_driver_core::dedup::DedupScanner::new(
            opts.block_size,
            atlas_driver_core::dedup::DEFAULT_MAX_UNIQUE,
        );
        let mut stopped = false;
        // True only when every image's stream was read to its end.
        let mut complete = true;
        for image in images {
            let spent = scanner.examined_bytes();
            if stopped || spent >= opts.max_bytes || std::time::Instant::now() >= deadline {
                complete = false;
                break;
            }
            let mut child =
                crate::cmd::rbd_export_diff_head_child_at(&self.prefix(), pool, &image)?;
            let mut out = child
                .stdout
                .take()
                .ok_or_else(|| DriverError::Backend("rbd export-diff: no stdout".into()))?;
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let scan = tokio::time::timeout(
                left,
                scan_export_diff(
                    &mut out,
                    &mut scanner,
                    opts.max_bytes - spent,
                    opts.block_size,
                ),
            )
            .await;
            // The scan usually stops before the stream ends; reap the exporter either way.
            let _ = child.kill().await;
            match scan {
                Ok(Ok(ScanEnd::Complete)) => {}
                Ok(Ok(ScanEnd::Budget | ScanEnd::Truncated)) | Err(_) => stopped = true,
                Ok(Err(e)) => return Err(e),
            }
        }
        let scan = scanner.finish();
        // `rbd du` counts at object granularity, far above the extents `export-diff` emits, so
        // measuring a finished scan against it would flag a complete read as a lower bound.
        let total = if complete && !scan.truncated {
            scan.scanned_bytes + scan.zero_bytes
        } else {
            total
        };
        let mut est = atlas_driver_core::dedup::estimate_from_scan(
            &self.backend_id,
            pool,
            &scan,
            Some(total),
        );
        est.note.push_str(
            " Read from the live images' export-diff streams, so it is not crash-consistent.",
        );
        Ok(est)
    }

    async fn sample_block_changes(
        &self,
        native_volume_id: &str,
        from_snap: &str,
        to_snap: &str,
        opts: atlas_api_types::BlockChangeOptions,
    ) -> Result<atlas_api_types::BlockChangeSample, DriverError> {
        let (pool, image) = crate::cmd::parse_rbd_native_id(native_volume_id)?;
        crate::changes::check_snaps(from_snap, to_snap)?;
        let deadline =
            std::time::Instant::now() + std::time::Duration::from_secs(opts.max_secs.max(1));
        let mut sample = atlas_api_types::BlockChangeSample::default();
        // Extent listing first (no data read): the size of the change, and it fails early on a
        // snapshot that does not exist. Running out of time here leaves the size unknown.
        let spec = format!("{pool}/{image}@{to_snap}");
        let listing = tokio::time::timeout(
            std::time::Duration::from_secs(opts.max_secs.max(1)),
            self.rbd(&["diff", "--from-snap", from_snap, &spec]),
        )
        .await;
        if let Ok(listing) = listing {
            if let Some((data, zeroed)) = crate::changes::parse_diff_extents(&listing?) {
                sample.changed_bytes = Some(data);
                sample.zeroed_bytes = zeroed;
            }
        }
        let mut child = crate::cmd::rbd_export_diff_between_child_at(
            &self.prefix(),
            &pool,
            &image,
            from_snap,
            to_snap,
        )?;
        let mut out = child
            .stdout
            .take()
            .ok_or_else(|| DriverError::Backend("rbd export-diff: no stdout".into()))?;
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        let scan = tokio::time::timeout(
            left,
            crate::changes::sample_export_diff(&mut out, &mut sample, opts),
        )
        .await;
        let _ = child.kill().await;
        if let Ok(Err(e)) = scan {
            // A stream cut short usually means `rbd` failed; its own message says why.
            let mut msg = String::new();
            if let Some(mut err) = child.stderr.take() {
                use tokio::io::AsyncReadExt;
                let _ = err.read_to_string(&mut msg).await;
            }
            return Err(match msg.trim() {
                "" => e,
                msg => DriverError::Backend(format!("rbd export-diff {spec}: {msg}")),
            });
        }
        Ok(sample)
    }

    async fn changed_extents(
        &self,
        native_volume_id: &str,
        from_snap: Option<&str>,
        to_snap: &str,
        opts: atlas_api_types::BlockExtentOptions,
    ) -> Result<atlas_api_types::BlockExtentPage, DriverError> {
        let (pool, image) = crate::cmd::parse_rbd_native_id(native_volume_id)?;
        crate::changes::check_extent_snaps(from_snap, to_snap)?;
        let spec = format!("{pool}/{image}@{to_snap}");
        let mut args = vec!["diff"];
        if let Some(from) = from_snap {
            args.extend(["--from-snap", from]);
        }
        if opts.whole_object {
            args.push("--whole-object");
        }
        args.push(&spec);
        let missing = |e: DriverError| match e {
            DriverError::Backend(m) if m.contains("No such file or directory") => {
                DriverError::Backend(format!("not found: {m}"))
            }
            e => e,
        };
        // `rbd diff` has no offset option, so every page lists the whole difference again.
        let (info, listing) = tokio::time::timeout(EXTENT_LIST_TIMEOUT, async {
            let info = self.rbd(&["info", &spec]).await?;
            Ok::<_, DriverError>((info, self.rbd(&args).await?))
        })
        .await
        .map_err(|_| {
            DriverError::Unreachable(format!(
                "`rbd diff {spec}` timed out after {}s; `whole_object=true` is much faster",
                EXTENT_LIST_TIMEOUT.as_secs()
            ))
        })?
        .map_err(missing)?;
        let size = info
            .get("size")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| DriverError::Parse(format!("`rbd info {spec}`: no size")))?;
        let extents = crate::changes::parse_diff_list(&listing)
            .ok_or_else(|| DriverError::Parse(format!("`rbd diff {spec}`: unexpected shape")))?;
        crate::changes::page_extents(extents, size, opts)
    }

    async fn discover(&self) -> Result<DiscoveryResult, DriverError> {
        let (cluster, health) = self.cluster_from_status().await?;
        let pools = self.pools_for(&cluster.id).await?;
        let osds = self.osds_for(&cluster.id).await?;

        // Enumerate RBD images in each rbd-kind pool, reconciling each volume's foreign keys to
        // the pool/cluster ids the inventory will store (list_volumes only knows the pool *name*).
        let mut volumes = Vec::new();
        for pool in pools.iter().filter(|p| p.kind == "rbd") {
            let mut vols = self.list_volumes(&pool.name).await.unwrap_or_default();
            // Images behind CSI snapshots are not volumes: they are tracked as snapshots.
            vols.retain(|v| !is_csi_snapshot_image(&v.name));
            for v in &mut vols {
                v.pool_id = Some(pool.id.clone());
                v.cluster_id = Some(cluster.id.clone());
            }
            volumes.extend(vols);
        }

        Ok(DiscoveryResult {
            cluster,
            pools,
            osds,
            volumes,
            health,
        })
    }

    async fn health(&self) -> Result<StorageHealth, DriverError> {
        Ok(self.cluster_from_status().await?.1)
    }

    async fn list_pools(&self) -> Result<Vec<StoragePool>, DriverError> {
        let (cluster, _) = self.cluster_from_status().await?;
        self.pools_for(&cluster.id).await
    }

    async fn list_volumes(&self, pool: &str) -> Result<Vec<StorageVolume>, DriverError> {
        let out = self.rbd(&["ls", "-l", pool]).await?;
        let empty = vec![];
        let images = out.as_array().unwrap_or(&empty);
        // `rbd ls -l` has no `used_size` field (only `size`, the provisioned size); fetch actual
        // usage separately via `rbd du`. A failure leaves usage unknown, which keeps the last
        // measured value in the inventory.
        let used: std::collections::HashMap<String, i64> =
            crate::cmd::rbd_du_pool_at(&self.prefix(), pool)
                .await
                .unwrap_or_else(|e| {
                    tracing::warn!("usage of pool {pool} unknown: {e}");
                    Vec::new()
                })
                .into_iter()
                .collect();
        Ok(images
            .iter()
            // `rbd ls -l` also lists snapshot rows (with a "snapshot" field); keep base images.
            .filter(|img| img.get("snapshot").is_none())
            .filter_map(|img| {
                let name = img.get("image").and_then(|v| v.as_str())?.to_string();
                let size = img.get("size").and_then(|v| v.as_i64()).unwrap_or(0);
                Some(StorageVolume {
                    id: format!("vol_{pool}_{name}"),
                    cluster_id: None,
                    pool_id: Some(format!("pool_{pool}")),
                    backend_native_id: Some(format!("rbd:{pool}/{name}")),
                    size_bytes: size,
                    used_bytes: used.get(&name).copied(),
                    name,
                    kind: VolumeKind::Block,
                    state: "available".into(),
                    health: Health::Ok,
                    kubernetes_namespace: None,
                    pvc_name: None,
                    storage_class_name: None,
                })
            })
            .collect())
    }

    async fn metrics(&self) -> Result<Vec<MetricSample>, DriverError> {
        let (_, h) = self.cluster_from_status().await?;
        let mut out = Vec::new();
        if let Some(v) = h.raw_capacity_bytes {
            out.push(metric("ceph_cluster_total_bytes", v as f64));
        }
        if let Some(v) = h.used_capacity_bytes {
            out.push(metric("ceph_cluster_used_bytes", v as f64));
        }
        if let Some(v) = h.available_capacity_bytes {
            out.push(metric("ceph_cluster_avail_bytes", v as f64));
        }
        out.push(metric("ceph_degraded_objects", h.degraded_objects as f64));
        Ok(out)
    }

    async fn ceph_status(&self) -> Result<serde_json::Value, DriverError> {
        self.ceph(&["status"]).await
    }
    async fn ceph_osd_tree(&self) -> Result<serde_json::Value, DriverError> {
        self.ceph(&["osd", "tree"]).await
    }
    async fn ceph_df(&self) -> Result<serde_json::Value, DriverError> {
        self.ceph(&["df", "detail"]).await
    }
    async fn ceph_osd_df(&self) -> Result<serde_json::Value, DriverError> {
        self.ceph(&["osd", "df"]).await
    }
    async fn ceph_osd_ok_to_stop(&self, osd_ids: &[i64]) -> Result<serde_json::Value, DriverError> {
        crate::cmd::ceph_osd_ok_to_stop_at(&self.prefix(), osd_ids).await
    }
    async fn ceph_osd_out(&self, osd_id: i64) -> Result<(), DriverError> {
        crate::cmd::ceph_plain_at(&self.prefix(), &["osd", "out", &osd_id.to_string()]).await
    }
    async fn ceph_osd_safe_to_destroy(
        &self,
        osd_id: i64,
    ) -> Result<serde_json::Value, DriverError> {
        crate::cmd::ceph_osd_safe_to_destroy_at(&self.prefix(), osd_id).await
    }
    async fn ceph_osd_purge(&self, osd_id: i64) -> Result<(), DriverError> {
        let id = osd_id.to_string();
        crate::cmd::ceph_plain_at(
            &self.prefix(),
            &["osd", "purge", &id, "--yes-i-really-mean-it"],
        )
        .await
    }
    async fn ceph_device_ls(&self) -> Result<serde_json::Value, DriverError> {
        self.ceph(&["device", "ls"]).await
    }
    async fn ceph_osd_metadata(&self) -> Result<serde_json::Value, DriverError> {
        self.ceph(&["osd", "metadata"]).await
    }
    async fn ceph_device_health(&self, devid: &str) -> Result<serde_json::Value, DriverError> {
        self.ceph(&["device", "get-health-metrics", devid]).await
    }

    async fn read_volume(
        &self,
        volume_id: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, DriverError> {
        let (pool, image) = crate::cmd::parse_rbd_native_id(volume_id)?;
        let conf = self.block_conf()?;
        crate::cmd::rbd_read_conf(&conf, &pool, &image, offset, len).await
    }

    async fn write_volume(
        &self,
        volume_id: &str,
        offset: u64,
        data: Vec<u8>,
    ) -> Result<(), DriverError> {
        let (pool, image) = crate::cmd::parse_rbd_native_id(volume_id)?;
        let conf = self.block_conf()?;
        crate::cmd::rbd_write_conf(&conf, &pool, &image, offset, &data).await
    }
}

fn metric(name: &str, value: f64) -> MetricSample {
    MetricSample {
        name: name.to_string(),
        value,
        labels: Default::default(),
    }
}

fn map_health(s: &str) -> Health {
    match s {
        "HEALTH_OK" => Health::Ok,
        "HEALTH_WARN" => Health::Warn,
        "HEALTH_ERR" => Health::Critical,
        _ => Health::Unknown,
    }
}

/// Build an OSD-id → host-name lookup from `ceph osd tree`'s flat `nodes` array. Each `host`-typed
/// node lists its OSD ids in `children`; individual `osd`-typed nodes carry no host field of their
/// own, so the host has to be resolved by scanning the host nodes (mirrors the CRUSH hierarchy the
/// fake driver's fixture already models in `FakeCephDriver::osds`/`ceph_osd_tree`).
fn osd_host_map(nodes: &[serde_json::Value]) -> std::collections::HashMap<i64, String> {
    let mut host_of = std::collections::HashMap::new();
    for n in nodes {
        if n.get("type").and_then(|v| v.as_str()) != Some("host") {
            continue;
        }
        let Some(host_name) = n.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        if let Some(children) = n.get("children").and_then(|v| v.as_array()) {
            for child in children {
                if let Some(id) = child.as_i64() {
                    host_of.insert(id, host_name.to_string());
                }
            }
        }
    }
    host_of
}

/// Heuristic pool classification from its name — the fallback used when no more precise source is
/// available (non-Rook Ceph, or no k8s driver attached). On a Rook-managed cluster,
/// `atlas-discovery::run_discovery`'s `rook_pool_kinds` enrichment overrides this with an exact
/// classification read from live `CephBlockPool`/`CephFilesystem`/`CephObjectStore` CRs
/// (`atlas_driver_k8s::rook::known_rook_pool_kinds`) after this heuristic runs, since this crate
/// has no Kubernetes API access of its own (see `crates/atlas-driver-k8s/src/rook.rs`).
fn pool_kind_from_name(name: &str) -> String {
    let n = name.to_lowercase();
    if n.contains("cephfs") && n.contains("meta") {
        "cephfs_metadata".into()
    } else if n.contains("cephfs") {
        "cephfs_data".into()
    } else if n.contains("rgw") || n.starts_with(".rgw") {
        "rgw".into()
    } else if n == "device_health_metrics" || n.starts_with('.') {
        "other".into()
    } else {
        "rbd".into()
    }
}

/// Whether `name` is an image ceph-csi made to hold a volume snapshot: `csi-snap-<uuid>`.
pub fn is_csi_snapshot_image(name: &str) -> bool {
    name.strip_prefix("csi-snap-")
        .is_some_and(|id| id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_ceph_csi_snapshot_images_are_left_out_of_volumes() {
        use super::is_csi_snapshot_image;
        assert!(is_csi_snapshot_image(
            "csi-snap-9d9976c3-87d0-48bc-860c-7c654744b153"
        ));
        assert!(!is_csi_snapshot_image(
            "csi-vol-9d9976c3-87d0-48bc-860c-7c654744b153"
        ));
        assert!(!is_csi_snapshot_image("csi-snap-backup"));
    }

    use super::*;

    #[test]
    fn pool_kind_classification() {
        assert_eq!(pool_kind_from_name("rbd-nvme-prod"), "rbd");
        assert_eq!(pool_kind_from_name("cephfs-data0"), "cephfs_data");
        assert_eq!(pool_kind_from_name("cephfs-metadata"), "cephfs_metadata");
        assert_eq!(pool_kind_from_name(".rgw.root"), "rgw");
    }

    #[test]
    fn health_mapping() {
        assert_eq!(map_health("HEALTH_OK"), Health::Ok);
        assert_eq!(map_health("HEALTH_WARN"), Health::Warn);
        assert_eq!(map_health("HEALTH_ERR"), Health::Critical);
        assert_eq!(map_health("nonsense"), Health::Unknown);
    }

    /// Regression test for a real/fake parity gap: `osds_for` used to always leave `Osd.host`
    /// `None` because the flat `ceph osd tree` "osd" nodes carry no host field of their own — only
    /// the fake driver's fixture populated it, so `GET /nodes` (which derives storage nodes from
    /// distinct OSD hosts) silently returned nothing against a real cluster while every gateway
    /// test (which only exercises `FakeCephDriver`) passed.
    #[test]
    fn osd_host_map_resolves_hosts_from_crush_tree() {
        let tree = serde_json::json!({ "nodes": [
            { "id": -1, "name": "default", "type": "root", "children": [-2, -3] },
            { "id": -2, "name": "node01", "type": "host", "children": [0, 1] },
            { "id": 0, "name": "osd.0", "type": "osd", "status": "up" },
            { "id": 1, "name": "osd.1", "type": "osd", "status": "up" },
            { "id": -3, "name": "node02", "type": "host", "children": [2] },
            { "id": 2, "name": "osd.2", "type": "osd", "status": "down" }
        ]});
        let nodes = tree["nodes"].as_array().unwrap();
        let hosts = osd_host_map(nodes);
        assert_eq!(hosts.get(&0).map(String::as_str), Some("node01"));
        assert_eq!(hosts.get(&1).map(String::as_str), Some("node01"));
        assert_eq!(hosts.get(&2).map(String::as_str), Some("node02"));
        assert_eq!(hosts.len(), 3);
    }
}
