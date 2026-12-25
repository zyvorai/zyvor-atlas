// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
// react-query hooks for the Atlas API. Queries auto-refetch; write helpers live in views.
import { useEffect, useRef, useSyncExternalStore } from "react";
import { useLocation } from "react-router-dom";
import { keepPreviousData, useQuery, useQueryClient } from "@tanstack/react-query";
import { http, kubeUnavailable, onKubeUnavailable } from "./client";
import { useUi } from "../store/ui";
import type {
  Health,
  ActivityEvent, AlertRecord, AuditRow, BackupRecord, CephNodeDevice, ClusterHealthState, JobRecord, MetricForecast, MetricHistoryPoint, MetricSample, MetricsSummary, Osd,
  SnapshotSchedule, StorageBucket, StorageCluster, StoragePool, StorageSnapshot, StorageVolume,
  TenantPolicy, TenantQuota, VolumeProtectionStatus, ZfsBlockDevice,
  MigrationSource, MigrationPlan, EdgeDbCluster, CdcStream, ValidationRun, ObjectMigration,
  IoAiReport, IoHeatmapReport, NvmeReport, ObjectStoreReport, SizingReport,
  ChangeList, Submission
} from "./types";

const g = async <T,>(path: string): Promise<T> => (await http.get<T>(path)).data;

function useApiQuery<T>(key: unknown[], path: string, refetch = 8000, enabled = true) {
  // Pause auto-refresh globally when the user toggles it (menu bar).
  return useQuery<T>({
    queryKey: key,
    queryFn: () => g<T>(path),
    refetchInterval: () => (useUi.getState().paused ? false : refetch),
    enabled,
  });
}

/**
 * Refetch when the user navigates to the page they are already on (clicking its nav link again).
 * react-router gives every navigation a new `location.key`, even to the same path; the first render
 * is skipped because the query already fetches on mount.
 */
export function useRefetchOnNavigate(refetch: () => unknown) {
  const { key } = useLocation();
  const seen = useRef(key);
  const fn = useRef(refetch);
  useEffect(() => {
    fn.current = refetch;
  });
  useEffect(() => {
    if (seen.current !== key) {
      seen.current = key;
      fn.current();
    }
  }, [key]);
}

/** One page of a server-paged list. `total` is absent when the gateway sent no `X-Total-Count` (older gateway). */
export type PagedResult<T> = { items: T[]; total: number | undefined };
export type PageReq = { limit: number; offset: number };

/** Parses `X-Total-Count`; anything that is not a non-negative integer counts as absent. */
export function totalFromHeaders(headers: unknown): number | undefined {
  const h = headers as { get?: (k: string) => unknown; [k: string]: unknown } | undefined;
  const raw = typeof h?.get === "function" ? h.get("x-total-count") : h?.["x-total-count"];
  if (raw == null || raw === "") return undefined;
  const n = Number(raw);
  return Number.isInteger(n) && n >= 0 ? n : undefined;
}

/**
 * Like `useApiQuery` for a `limit`/`offset` list. The key starts with `key[0]` so `useInvalidate`
 * still hits it, includes the page so each page caches on its own, and keeps the previous page on
 * screen while the next loads. The 6 s poll refetches the same page; it never moves it.
 */
function usePagedQuery<T>(key: unknown[], path: string, params: URLSearchParams, page: PageReq, refetch: number) {
  const qs = new URLSearchParams(params);
  qs.set("limit", String(page.limit));
  qs.set("offset", String(page.offset));
  return useQuery<PagedResult<T>>({
    queryKey: [...key, page.limit, page.offset],
    queryFn: async () => {
      const r = await http.get<T[]>(`${path}?${qs}`);
      return { items: r.data, total: totalFromHeaders(r.headers) };
    },
    placeholderData: keepPreviousData,
    refetchInterval: () => (useUi.getState().paused ? false : refetch),
  });
}

export const useSummary = () => useApiQuery<MetricsSummary>(["summary"], "/metrics/summary", 6000);
export const useHistory = () =>
  useApiQuery<MetricHistoryPoint[]>(["history"], "/metrics/history?minutes=60", 30000);
export const useForecast = () =>
  useApiQuery<MetricForecast>(["forecast"], "/metrics/forecast?minutes=1440", 30000);
export type FleetCluster = {
  cluster_id: string;
  backend_id: string;
  name: string;
  health: Health;
  backend_type: string;
  mode: string;
  status: string;
  cordoned: boolean;
  raw_capacity_bytes: number | null;
  used_capacity_bytes: number | null;
  discovered_at: string | null;
  pools: number;
  osds: number;
  osds_up: number;
  volumes: number;
  /** Null for a tenant-confined caller: alerts are not attributed per tenant. */
  open_alerts: number | null;
};
export const useFleet = () => useApiQuery<{ clusters: FleetCluster[] }>(["fleet"], "/fleet", 10000);
export const useClusters = () => useApiQuery<StorageCluster[]>(["clusters"], "/clusters", 10000);
export const usePools = () => useApiQuery<StoragePool[]>(["pools"], "/pools", 10000);
export const useOsds = () => useApiQuery<Osd[]>(["osds"], "/osds", 10000);
export const useNodes = () => useApiQuery<{ host: string }[]>(["nodes"], "/nodes", 15000);
export const useZfsDevices = () =>
  useApiQuery<ZfsBlockDevice[]>(["zfs-devices"], "/zfs/devices", 15000);
export const useCephNodeDevices = (nodeName?: string) =>
  useApiQuery<CephNodeDevice[]>(
    ["ceph-node-devices", nodeName],
    `/ceph/nodes/${nodeName}/devices`,
    15000,
    !!nodeName,
  );
export const useVolumes = (state?: string, tenant?: string, backend?: string, kind?: string) => {
  const qs = new URLSearchParams();
  if (state) qs.set("state", state);
  if (tenant) qs.set("tenant", tenant);
  if (backend) qs.set("backend", backend);
  if (kind) qs.set("kind", kind);
  const s = qs.toString();
  return useApiQuery<StorageVolume[]>(["volumes", state, tenant, backend, kind], `/volumes${s ? "?" + s : ""}`, 6000);
};
export const useVolumesPage = (
  page: PageReq,
  f: { state?: string; tenant?: string; backend?: string; kind?: string } = {},
) => {
  const qs = new URLSearchParams();
  if (f.state) qs.set("state", f.state);
  if (f.tenant) qs.set("tenant", f.tenant);
  if (f.backend) qs.set("backend", f.backend);
  if (f.kind) qs.set("kind", f.kind);
  return usePagedQuery<StorageVolume>(["volumes", "page", f.state, f.tenant, f.backend, f.kind], "/volumes", qs, page, 6000);
};
export const useSnapshotsPage = (page: PageReq) =>
  usePagedQuery<StorageSnapshot>(["snapshots", "page"], "/snapshots", new URLSearchParams(), page, 6000);
export const useJobsPage = (page: PageReq) =>
  usePagedQuery<JobRecord>(["jobs", "page"], "/jobs", new URLSearchParams(), page, 4000);
export const useSnapshots = () => useApiQuery<StorageSnapshot[]>(["snapshots"], "/snapshots", 6000);
export const useSubmissions = (state?: string) =>
  useApiQuery<Submission[]>(["submissions", state], `/submissions${state ? "?state=" + state : ""}`, 8000);
export const useSubmission = (id: string) =>
  useApiQuery<Submission>(["submission", id], `/submissions/${encodeURIComponent(id)}`, 6000);
/**
 * One cursor page of a submission's changes. The sealed snapshot never changes, so nothing polls or
 * refetches: a cursor expires on the gateway, and re-reading an old page would fail.
 */
export function useSubmissionChanges(id: string, limit: number, cursor?: string) {
  const qs = new URLSearchParams({ limit: String(limit) });
  if (cursor) qs.set("cursor", cursor);
  return useQuery<ChangeList>({
    queryKey: ["submission-changes", id, limit, cursor ?? ""],
    queryFn: () => g<ChangeList>(`/submissions/${encodeURIComponent(id)}/changes?${qs}`),
    staleTime: Infinity,
    refetchOnWindowFocus: false,
    // Keep the last page on screen while the next loads, but never another submission's.
    placeholderData: (prev, prevQuery) => (prevQuery?.queryKey[1] === id ? prev : undefined),
  });
}
export const useSchedules = (volumeId?: string) =>
  useApiQuery<SnapshotSchedule[]>(["schedules", volumeId], `/schedules${volumeId ? "?volume_id=" + volumeId : ""}`, 8000);
export const useBackups = (volumeId?: string) =>
  useApiQuery<BackupRecord[]>(["backups", volumeId], `/backups${volumeId ? "?volume_id=" + volumeId : ""}`, 6000);
export const useBuckets = () => useApiQuery<StorageBucket[]>(["buckets"], "/buckets", 8000);
export const useAlerts = (state?: string) =>
  useApiQuery<AlertRecord[]>(["alerts", state], `/alerts${state ? "?state=" + state : ""}`, 6000);
export const useJobs = () => useApiQuery<JobRecord[]>(["jobs"], "/jobs", 4000);
export const useAudit = (params: string) => useApiQuery<AuditRow[]>(["audit", params], `/audit${params}`, 10000);
export const useEvents = (limit = 100) =>
  useApiQuery<ActivityEvent[]>(["events", limit], `/events?limit=${limit}`, 8000);
export const useTenants = () => useApiQuery<TenantQuota[]>(["tenants"], "/tenants", 10000);
export type Showback = {
  usd_per_gib_month: number;
  tenants: { tenant_id: string; used_bytes: number; used_gib: number; volume_count: number; quota_bytes: number; estimated_usd_month: number }[];
};
export const useShowback = () => useApiQuery<Showback>(["showback"], "/chargeback", 30000);
export type VolumeGroup = { id: string; tenant_id: string; name: string; pool: string; members: number; snapshots: number; created_at: string };
export type VolumeGroupDetail = {
  id: string;
  name: string;
  pool: string;
  members: { volume_id: string; rbd: string }[];
  snapshots: { id: string; name: string; created_at: string }[];
};
export const useVolumeGroups = () => useApiQuery<VolumeGroup[]>(["volume-groups"], "/volume-groups", 8000);
export const useVolumeGroup = (id: string) =>
  useApiQuery<VolumeGroupDetail>(["volume-group", id], `/volume-groups/${id}`, 8000, !!id);
export const useTenantPolicies = (id: string) =>
  useApiQuery<TenantPolicy[]>(["tenantPolicies", id], `/tenants/${id}/policies`, 15000, !!id);
export const useCephMetrics = (prefix?: string) =>
  useApiQuery<MetricSample[]>(["cephMetrics", prefix], `/metrics/ceph${prefix ? "?prefix=" + prefix : ""}`, 8000);
export const usePolicies = () => useApiQuery<any[]>(["policies"], "/policies", 60000);
export type MacDevice = {
  device: string;
  internal: boolean;
  bus: string | null;
  media_name: string | null;
  smart: string | null;
  disk_image: boolean;
  containers: string[];
  erase_refusal: string | null;
};
/** Whole disks of one Mac backend (`bkd_macos` or an agent's `bkd_macos_<name>`). */
export const useMacDevices = (backend?: string) =>
  useApiQuery<MacDevice[]>(
    ["macos-devices", backend],
    `/macos/devices?backend=${encodeURIComponent(backend ?? "")}`,
    15000,
    !!backend,
  );
/** Local snapshot dates of one Mac backend (the Mac as a whole; macOS has no per-volume ones). */
export const useMacSnapshots = (backend?: string) =>
  useApiQuery<string[]>(
    ["macos-snapshots", backend],
    `/macos/snapshots?backend=${encodeURIComponent(backend ?? "")}`,
    15000,
    !!backend,
  );
export const useBackends = () => useApiQuery<any[]>(["backends"], "/backends", 20000);
export const useBackendsSummary = () => useApiQuery<any[]>(["backends-summary"], "/backends/summary", 15000);

// Day-2 operations.
export const useMaintenance = () => useApiQuery<{ paused: boolean }>(["maintenance"], "/maintenance", 8000);
export const usePreflight = () =>
  useApiQuery<{ ready: boolean; checks: { check: string; ok: boolean; detail: string }[]; blockers: string[] }>(
    ["preflight"], "/upgrade/preflight", 10000);
export const useOrphans = () => useApiQuery<{ orphan_backups: any[]; count: number }>(["orphans"], "/maintenance/orphans", 20000);
export const useDrStatus = () =>
  useApiQuery<{
    peers: number;
    mirrors: number;
    primary: number;
    secondary: number;
    worst_rpo_seconds: number | null;
    control_plane_ready?: boolean;
    dataplane_verified?: boolean;
    verified?: boolean;
    note?: string;
  }>(["dr-status"], "/dr/status", 10000);
export const useDrPeers = () => useApiQuery<any[]>(["dr-peers"], "/dr/peers", 15000);
export const useDrMirrors = () => useApiQuery<any[]>(["dr-mirrors"], "/dr/mirrors", 10000);
export const useDrPreflight = () =>
  useApiQuery<{
    ready: boolean;
    control_plane_ready?: boolean;
    dataplane_verified?: boolean;
    checks: { id: string; ok: boolean; detail: string }[];
    blockers: string[];
    warnings?: string[];
  }>(["dr-preflight"], "/dr/preflight", 10000);
export const useProtectionStatus = (params?: { tenant?: string; verdict?: string }) => {
  const qs = new URLSearchParams();
  if (params?.tenant) qs.set("tenant", params.tenant);
  if (params?.verdict) qs.set("verdict", params.verdict);
  const suffix = qs.toString() ? `?${qs.toString()}` : "";
  return useApiQuery<VolumeProtectionStatus[]>(["protection-status", params?.tenant, params?.verdict], `/protection-status${suffix}`, 15000);
};
export const useVolumeProtection = (id: string) =>
  useApiQuery<VolumeProtectionStatus>(["volume-protection", id], `/volumes/${id}/protection`, 15000, !!id);
export const useCephStatus = () => useApiQuery<any>(["ceph-status"], "/ceph/status", 8000);
export const useCephHealthRollup = () =>
  useApiQuery<{
    state: ClusterHealthState;
    summary: string;
    reasons: string[];
    raw_status: string;
    osds_up: number;
    osds_in: number;
    osds_total: number;
    pgs_total: number;
    pgs_not_clean: number;
    recovering: boolean;
  }>(["ceph-health-rollup"], "/ceph/health-rollup", 8000);
export const useCephOsdTree = () => useApiQuery<any>(["ceph-osd-tree"], "/ceph/osd-tree", 15000);
export const useCephOsdDf = () => useApiQuery<any>(["ceph-osd-df"], "/ceph/osd-df", 12000);
export const useCephDf = () => useApiQuery<any>(["ceph-df"], "/ceph/df", 12000);
export const useStorageClasses = () => useApiQuery<any[]>(["scs"], "/storage-classes", 20000);
/** An empty `pool` lists the gateway's default pool; the reply names it. */
export const useRbdImages = (pool: string) =>
  useApiQuery<{ pool: string; images: string[] }>(["rbd", pool], pool ? `/rbd-images?pool=${pool}` : "/rbd-images", 8000);

// ---- DataBridge ----
export const useSources = () => useApiQuery<MigrationSource[]>(["db-sources"], "/databridge/sources", 6000);
export const useSource = (id: string) => useApiQuery<MigrationSource>(["db-source", id], `/databridge/sources/${id}`, 4000, !!id);
export const usePlans = () => useApiQuery<MigrationPlan[]>(["db-plans"], "/databridge/plans", 6000);
export const usePlan = (id: string) => useApiQuery<MigrationPlan>(["db-plan", id], `/databridge/plans/${id}`, 4000);
export const useEdgeClusters = () => useApiQuery<EdgeDbCluster[]>(["db-edge"], "/databridge/edge-clusters", 8000);
export const useObjectMigrations = () => useApiQuery<ObjectMigration[]>(["db-object"], "/databridge/object", 4000);
export const useCdcStreams = () => useApiQuery<CdcStream[]>(["db-cdc"], "/databridge/cdc-streams", 4000);
export const useValidations = (planId?: string) =>
  useApiQuery<ValidationRun[]>(["db-val", planId], `/databridge/validations${planId ? "?plan_id=" + planId : ""}`, 6000);

export function useInvalidate() {
  const qc = useQueryClient();
  return (...keys: string[]) => keys.forEach((k) => qc.invalidateQueries({ queryKey: [k] }));
}

// Fast storage (NVMe health, host sizing, object stores, AI I/O shapes). Slow-moving, so refreshed lazily.
export const useCephNvme = () => useApiQuery<NvmeReport>(["ceph-nvme"], "/ceph/nvme", 30000);
export const useCephSizing = () => useApiQuery<SizingReport>(["ceph-sizing"], "/ceph/sizing", 60000);
export const useCephObjectStore = () =>
  useApiQuery<ObjectStoreReport>(["ceph-osd-objectstore"], "/ceph/osd-objectstore", 60000);
export const useIoAi = () => useApiQuery<IoAiReport>(["io-ai"], "/io/ai", 15000);
export const useIoHeatmap = () => useApiQuery<IoHeatmapReport>(["io-heatmap"], "/io/heatmap?minutes=15", 15000);

/** True once this tab has seen the gateway refuse a write for lack of a Kubernetes cluster. */
export const useKubeUnavailable = () => useSyncExternalStore(onKubeUnavailable, kubeUnavailable, () => false);

// Kubernetes VolumeGroupSnapshots (docs/SNAPSHOTS.md); not the RBD volume groups above.
export type GroupSnapshotClass = { name: string; driver: string; deletion_policy: string };
export type GroupSnapshot = {
  namespace: string;
  name: string;
  class: string | null;
  match_labels: Record<string, string>;
  ready: boolean | null;
  created_at: string | null;
  requested_at: string | null;
  error: string | null;
  managed_by_atlas: boolean;
  schedule_id: string | null;
};
export type GroupSnapshotDetail = {
  group_snapshot: GroupSnapshot;
  members: { snapshot: string; pvc: string | null; ready: boolean | null; restore_size: string | null }[];
};
export type GroupSnapshotSchedule = {
  id: string;
  namespace: string;
  name: string;
  class: string;
  match_labels: Record<string, string>;
  interval_secs: number;
  keep: number;
  last_run_at: string | null;
  next_run_at: string;
};
export const useGroupSnapshotClasses = () =>
  useApiQuery<GroupSnapshotClass[]>(["vgs-classes"], "/kubernetes/volume-group-snapshot-classes", 30000);
export const useGroupSnapshots = (namespace: string) =>
  useApiQuery<GroupSnapshot[]>(
    ["vgs", namespace],
    `/kubernetes/volume-group-snapshots${namespace ? "?namespace=" + encodeURIComponent(namespace) : ""}`,
    8000,
  );
export const useGroupSnapshot = (namespace: string, name: string) =>
  useApiQuery<GroupSnapshotDetail>(["vgs-one", namespace, name], `/kubernetes/volume-group-snapshots/${namespace}/${name}`, 8000);
export const useGroupSnapshotSchedules = () =>
  useApiQuery<GroupSnapshotSchedule[]>(["vgs-schedules"], "/kubernetes/volume-group-snapshot-schedules", 8000);
