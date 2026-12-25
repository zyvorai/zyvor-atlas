// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
// Compact read/light-write pages: Policies, Backends, Kubernetes, Cluster, Metrics.
import { useState } from "react";
import { useNavigate, useSearchParams } from "react-router-dom";
import { apiError, submit } from "../api/client";
import {
  useBackends,
  useBackendsSummary,
  useCephDf,
  useCephMetrics,
  useCephOsdDf,
  useClusters,
  useHistory,
  useInvalidate,
  useNodes,
  useOsds,
  usePolicies,
  usePools,
  useStorageClasses,
} from "../api/hooks";
import {
  ClusterHero,
  EmptyState,
  HealthIndicator,
  PoolUsageBars,
  TrendChart,
  formatBytesPerSecond,
  iopsSeries,
  replicaSizesFromPools,
  throughputSeries,
  topologyFromOsds,
  type PoolUsage,
} from "../graphics";
import { Badge, Button, FormModal, type FormField } from "../ui/kit";
import { confirmThen } from "../ui/confirm";
import { ROLE_ADMIN, ROLE_OPERATOR } from "../lib/auth";
import { useUi } from "../store/ui";
import { DashboardModule } from "../ui/templates/DashboardHero";
import { ListPage } from "../ui/templates/ListPage";
import { navCrumbs } from "../nav/routes";
import { Table } from "../ui/Table";
import { NativeCluster } from "./NativeCluster";
import { poolFill, poolUsage } from "../lib/poolUsage";
import { fmtBytesOpt, healthKind, worstHealth } from "../lib/format";
import "./Simple.css";

/** Capacity turns amber and red at the same points as lib/depth.ts. */
const FILL = { warnAt: 75, failAt: 90 };

export function Policies() {
  const { data } = usePolicies();
  const n = data?.length || 0;
  return (
    <ListPage
      crumbs={navCrumbs("policies")}
      eyebrow={null}
      title="Policies"
      state={
        n
          ? `${n} intent${n === 1 ? "" : "s"} in the built-in placement catalog (atlas-policy).`
          : "Built-in intent → placement catalog (atlas-policy)."
      }
    >
      <Table
        soundings
        panelTitle="Intent catalog"
        rows={data}
        rowKey={(p) => p.intent}
        empty="No policies loaded."
        cols={[
          { h: "Intent", f: (p) => <Badge kind="info">{p.intent}</Badge> },
          { h: "StorageClass", f: (p) => p.storage_class, mono: true },
          { h: "Access", f: (p) => p.access_mode },
          { h: "Volume mode", f: (p) => p.volume_mode },
          { h: "Description", f: (p) => <span className="sm-muted">{p.description}</span> },
        ]}
      />
    </ListPage>
  );
}

const BACKEND_KIND: Record<string, "success" | "info" | "warning" | "neutral"> = {
  ceph: "info",
  nfs: "success",
  zfs: "warning",
  rgw: "neutral",
};

const opts = (...values: string[]) => values.map((value) => ({ value, label: value }));

/** The fields `POST /backends` reads for each backend type. */
function backendFields(v: Record<string, string>): FormField[] {
  const type = v.backend_type || "ceph";
  const head: FormField[] = [
    { name: "name", label: "Name" },
    { name: "backend_type", label: "Type", options: opts("ceph", "nfs", "zfs", "san", "cloud_block", "kubernetes") },
    { name: "mode", label: "Mode", options: opts("external", "managed_rook", "read_only") },
  ];
  if (type === "ceph")
    return [
      ...head,
      { name: "mon_host", label: "Monitor hosts", optional: true, hint: "Leave all connection fields blank to register a pending row." },
      { name: "conf_path", label: "ceph.conf path on the gateway", optional: true },
      { name: "keyring_path", label: "Keyring path on the gateway", optional: true },
      { name: "ceph_user", label: "Ceph user", optional: true },
    ];
  if (type === "kubernetes") return head;
  const targets: FormField = {
    name: "targets",
    label: type === "nfs" ? "Exports" : type === "zfs" ? "Zpools" : type === "san" ? "Target IQNs" : "Volume IDs",
    hint: "Separate several with commas.",
  };
  const server: FormField =
    type === "cloud_block"
      ? { name: "server", label: "Provider", options: opts("aws", "gcp", "azure") }
      : { name: "server", label: type === "san" ? "iSCSI portal" : "Server host" };
  return [...head, server, targets];
}

/** Only the fields shown for the chosen type are sent; blank ones are left out. */
function backendBody(v: Record<string, string>) {
  const body: Record<string, string | string[]> = {};
  for (const { name } of backendFields(v)) {
    const value = (v[name] ?? "").trim();
    if (!value) continue;
    body[name] = name === "targets" ? value.split(",").map((t) => t.trim()).filter(Boolean) : value;
  }
  return body;
}

export function Backends() {
  const { data } = useBackends();
  const { data: summary } = useBackendsSummary();
  const inv = useInvalidate();
  const roleLevel = useUi((s) => s.roleLevel);
  const [adding, setAdding] = useState(false);
  const refresh = () => inv("backends", "backends-summary", "clusters", "pools");
  const n = data?.length || 0;
  const totals = new Map((summary || []).map((b) => [b.backend_id, b]));
  // Backends report a total, so used / total is a real fill level. 0 of 0 means "not surveyed".
  const bars: PoolUsage[] = (summary || []).map((b) => {
    const total = b.raw_capacity_bytes || 0;
    const used = b.used_capacity_bytes;
    return {
      id: b.backend_id,
      name: `${b.backend_type} · ${b.backend_id}`,
      usedBytes: total > 0 || used > 0 ? used : null,
      capacityBytes: total > 0 ? total : null,
    };
  });
  const discover = (id: string) =>
    submit("post", `/backends/${encodeURIComponent(id)}/discover`, null, `discovery of ${id}`, refresh).catch(() => {});
  const remove = (id: string) => {
    const volumes = totals.get(id)?.volumes ?? 0;
    return confirmThen(
      {
        title: `Remove backend ${id}?`,
        message: volumes
          ? `Atlas still lists ${volumes} volume(s) on this backend. Removing it also drops those inventory rows. Data on the storage itself is not touched.`
          : "Atlas forgets this backend. Data on the storage itself is not touched.",
        confirmLabel: "Remove",
        danger: true,
      },
      () =>
        submit("delete", `/backends/${encodeURIComponent(id)}${volumes ? "?purge=true" : ""}`, null, "remove backend", refresh),
    );
  };
  return (
    <ListPage
      crumbs={navCrumbs("backends")}
      eyebrow={null}
      title="Storage backends"
      state={
        n
          ? `${n} registered backend${n === 1 ? "" : "s"} — discovery and capacity summary.`
          : "No backends registered yet."
      }
      actions={
        roleLevel >= ROLE_ADMIN ? (
          <button type="button" className="at-btn primary" onClick={() => setAdding(true)}>
            Add backend
          </button>
        ) : undefined
      }
    >
      <DashboardModule title="Capacity" note={summary ? `${summary.length} backends` : undefined}>
        <div className="at-panel sm-bars">
          {bars.length ? (
            <PoolUsageBars label="Backend capacity" pools={bars} {...FILL} />
          ) : (
            <EmptyState art="cluster" title="No capacity summary yet" compact />
          )}
        </div>
      </DashboardModule>

      <Table
        soundings
        panelTitle="Backend registry"
        rows={data}
        rowKey={(b) => b.id}
        empty="No backends registered."
        cols={[
          { h: "ID", f: (b) => b.id, mono: true },
          { h: "Name", f: (b) => b.name },
          { h: "Type", f: (b) => <Badge kind={BACKEND_KIND[b.backend_type] || "neutral"}>{b.backend_type}</Badge> },
          { h: "Mode", f: (b) => b.mode },
          { h: "Clusters", f: (b) => totals.get(b.id)?.clusters },
          { h: "Volumes", f: (b) => totals.get(b.id)?.volumes },
          { h: "Status", f: (b) => <Badge kind={b.status === "active" ? "success" : "neutral"}>{b.status}</Badge> },
        ]}
        actions={
          roleLevel >= ROLE_OPERATOR
            ? (b) => (
                <>
                  <Button size="sm" aria-label={`Discover ${b.id}`} onClick={() => void discover(b.id)}>
                    Discover
                  </Button>
                  {roleLevel >= ROLE_ADMIN && (
                    <Button size="sm" variant="danger" aria-label={`Remove backend ${b.id}`} onClick={() => void remove(b.id)}>
                      Remove
                    </Button>
                  )}
                </>
              )
            : undefined
        }
      />
      {adding && (
        <FormModal
          open
          onClose={() => setAdding(false)}
          title="Add backend"
          submitLabel="Add"
          fields={backendFields}
          onSubmit={(v) => submit("post", "/backends", backendBody(v), "add backend", refresh)}
        />
      )}
    </ListPage>
  );
}

export function Kubernetes() {
  const { data: scs, isError, error, refetch } = useStorageClasses();
  const n = scs?.length || 0;
  return (
    <ListPage
      crumbs={navCrumbs("kubernetes")}
      eyebrow={null}
      title="Kubernetes"
      state={
        n
          ? `${n} StorageClass${n === 1 ? "" : "es"} discovered from the cluster.`
          : isError
            ? "Atlas could not read StorageClasses from Kubernetes. Without a cluster, atlas-native and other non-Kubernetes backends still work."
            : "No StorageClasses visible. The gateway needs a kubeconfig (KUBECONFIG, or run it in-cluster) with permission to list StorageClasses."
      }
    >
      <Table
        soundings
        panelTitle="StorageClasses"
        error={isError}
        errorDetail={isError ? apiError(error) : undefined}
        onRetry={() => void refetch()}
        rows={scs}
        rowKey={(s) => s.name}
        empty="No StorageClasses."
        cols={[
          { h: "Name", f: (s) => s.name, mono: true },
          { h: "Provisioner", f: (s) => s.provisioner, mono: true },
          { h: "Reclaim", f: (s) => s.reclaim_policy || "—" },
          { h: "Binding", f: (s) => s.volume_binding_mode || "—" },
          {
            h: "Default",
            f: (s) => (s.is_default ? <Badge kind="success">yes</Badge> : <span className="sm-muted">—</span>),
          },
        ]}
      />
    </ListPage>
  );
}

export function Cluster() {
  const nav = useNavigate();
  const [params, setParams] = useSearchParams();
  const { data: allClusters } = useClusters();
  const { data: nodes } = useNodes();
  const { data: allPools } = usePools();
  const { data: allOsds, isLoading: osdsLoading } = useOsds();
  const { data: backends, isError: backendsFailed } = useBackendsSummary();
  const { data: cephDf } = useCephDf();
  // Ask for native health only when the gateway runs that backend; a gateway without it answers 404.
  const nativeEnabled = backends
    ? backends.some((b) => b.backend_id === "bkd_native" && b.driver_loaded !== false)
    : backendsFailed
      ? true
      : null;
  // `?cluster=<id>` (from Fleet and Overview) focuses one cluster. An id we don't know is ignored,
  // so the page falls back to speaking for every cluster.
  const wanted = params.get("cluster");
  const focus = wanted ? allClusters?.find((c) => c.id === wanted) : undefined;
  const clusters = focus ? [focus] : allClusters;
  const pools = focus ? allPools?.filter((p) => p.cluster_id === focus.id) : allPools;
  const osds = focus ? allOsds?.filter((o) => o.cluster_id === focus.id) : allOsds;
  const total = clusters?.length ?? 0;
  const only = total === 1 ? clusters![0] : undefined;
  // With several clusters, the page speaks for all of them: the worst health, and who has it.
  const health = worstHealth((clusters || []).map((c) => c.health));
  const unwell = health === "ok" ? [] : (clusters || []).filter((c) => c.health === health).map((c) => c.name);
  const measured = (clusters || []).filter((c) => c.raw_capacity_bytes != null);
  const sum = (values: (number | null | undefined)[]) => {
    const known = values.filter((v): v is number => v != null);
    return known.length ? known.reduce((a, b) => a + b, 0) : null;
  };
  // What `max_bytes` means differs per driver, so the table shows poolUsage's reading of it.
  const usage = new Map((poolUsage(pools, { clusters, backends, cephDf }) ?? []).map((u) => [u.id, u]));
  const counts = [
    pools ? `${pools.length} pool${pools.length === 1 ? "" : "s"}` : null,
    osds ? `${osds.length} OSD${osds.length === 1 ? "" : "s"}` : null,
  ].filter(Boolean);
  return (
    <ListPage
      crumbs={navCrumbs("cluster")}
      eyebrow={null}
      title="Cluster topology"
      state={
        total
          ? `${[
              only ? only.name : `${total} clusters`,
              `health ${health}${!only && unwell.length ? ` (${unwell.join(", ")})` : ""}`,
              ...counts,
            ].join(" · ")}.`
          : "Waiting on cluster inventory…"
      }
      actions={
        <>
          {focus ? (
            <button type="button" className="at-btn" onClick={() => setParams({}, { replace: true })}>
              Show all clusters
            </button>
          ) : null}
          <button type="button" className="at-btn" onClick={() => nav("/ceph")}>
            Ceph detail
          </button>
        </>
      }
    >
      <DashboardModule title="Disks">
        <ClusterHero
          className="sm-hero"
          clusterName={clusters?.length === 1 ? clusters[0].name : (clusters?.length ?? 0) > 1 ? "All clusters" : undefined}
          nodes={topologyFromOsds(osds)}
          loading={osdsLoading}
          replicaSizes={replicaSizesFromPools(pools)}
        />
      </DashboardModule>

      <div className="at-instrs">
        <div className="at-instr">
          <div className="at-caption">Health</div>
          <div className="at-val md">
            {total ? <HealthIndicator health={health} size="lg" /> : "—"}
          </div>
          <div className="at-delta mono">
            {only ? only.name : unwell.join(", ") || (total ? `all ${total} clusters` : "—")}
          </div>
        </div>
        <div className="at-instr">
          <div className="at-caption">Raw</div>
          <div className="at-val md">{fmtBytesOpt(sum(measured.map((c) => c.raw_capacity_bytes)))}</div>
          <div className="at-delta">
            used {fmtBytesOpt(sum(measured.map((c) => c.used_capacity_bytes)))}
            {measured.length < total ? ` · ${measured.length} of ${total} clusters report` : ""}
          </div>
        </div>
        <div className="at-instr">
          <div className="at-caption">Pools</div>
          <div className="at-val md">{pools?.length ?? "—"}</div>
          <div className="at-delta">inventory</div>
        </div>
        <div className="at-instr">
          <div className="at-caption">OSDs</div>
          <div className="at-val md">{osds?.length ?? "—"}</div>
          <div className="at-delta">{nodes ? `${nodes.length} node${nodes.length === 1 ? "" : "s"}` : "—"}</div>
        </div>
      </div>

      <NativeCluster enabled={nativeEnabled} />

      <div className="at-stack">
        <Table
          soundings
          panelTitle="Clusters"
          rows={allClusters}
          rowKey={(c) => c.id}
          selected={focus ? new Set([focus.id]) : undefined}
          empty="No clusters."
          cols={[
            { h: "Name", f: (c) => c.name, mono: true },
            { h: "Health", f: (c) => <Badge kind={healthKind(c.health)} dot>{c.health}</Badge> },
            { h: "Raw", f: (c) => fmtBytesOpt(c.raw_capacity_bytes) },
            { h: "Used", f: (c) => fmtBytesOpt(c.used_capacity_bytes) },
          ]}
        />
        <Table
          soundings
          panelTitle="Nodes"
          rows={nodes}
          rowKey={(n) => n.host}
          empty="No nodes."
          cols={[{ h: "Host", f: (n) => n.host, mono: true }]}
        />
        <Table
          soundings
          panelTitle="Pools"
          rows={pools}
          rowKey={(p) => p.id}
          onRow={(p) => nav(`/pools/${p.id}`)}
          empty="No pools."
          cols={[
            { h: "Name", f: (p) => p.name, mono: true },
            { h: "Kind", f: (p) => p.kind },
            { h: "Used", f: (p) => fmtBytesOpt(usage.get(p.id)?.usedBytes) },
            { h: "Total", f: (p) => fmtBytesOpt(usage.get(p.id)?.capacityBytes) },
            { h: "Available", f: (p) => fmtBytesOpt(usage.get(p.id)?.availableBytes) },
            {
              h: "Fill",
              f: (p) => {
                const u = usage.get(p.id);
                const pct = u ? poolFill(u) : null;
                return pct == null ? "—" : `${Math.round(pct)}%`;
              },
            },
            { h: "Health", f: (p) => <Badge kind={healthKind(p.health)} dot>{p.health}</Badge> },
          ]}
        />
        <Table
          soundings
          panelTitle="OSDs"
          rows={osds}
          rowKey={(o) => String(o.id)}
          empty="No OSDs."
          cols={[
            { h: "OSD", f: (o) => `osd.${o.osd_num ?? o.id}`, mono: true },
            { h: "Host", f: (o) => o.host || "—" },
            { h: "Up", f: (o) => (o.up ? <Badge kind="success">up</Badge> : <Badge kind="danger">down</Badge>) },
            { h: "In", f: (o) => (o.in_cluster ? "in" : "out") },
            { h: "Class", f: (o) => o.device_class || "—" },
          ]}
        />
      </div>
    </ListPage>
  );
}

export function Metrics() {
  const { data } = useCephMetrics();
  const { data: osdDf } = useCephOsdDf();
  const { data: history, isLoading: historyLoading } = useHistory();
  const n = data?.length || 0;
  const avg = osdDf?.summary?.average_utilization;
  return (
    <ListPage
      crumbs={navCrumbs("metrics")}
      eyebrow={null}
      title="Ceph metrics"
      state={
        n
          ? `${n} Ceph metric sample${n === 1 ? "" : "s"}${avg != null ? ` · OSD avg ${avg.toFixed(1)}%` : ""}.`
          : "Ceph-native metrics stream — waiting on samples."
      }
    >
      <DashboardModule title="Client I/O" note="Last hour">
        <div className="at-2col">
          <div className="at-panel sm-chart">
            <TrendChart
              title="Client throughput"
              series={throughputSeries(history)}
              formatValue={formatBytesPerSecond}
              loading={historyLoading}
            />
          </div>
          <div className="at-panel sm-chart">
            <TrendChart title="Client IOPS" series={iopsSeries(history)} loading={historyLoading} />
          </div>
        </div>
      </DashboardModule>

      <Table
        soundings
        panelTitle="Metric samples"
        rows={data}
        rowKey={(_, i) => String(i)}
        empty="No metrics yet."
        cols={[
          { h: "Name", f: (m) => m.name, mono: true },
          { h: "Value", f: (m) => String(m.value), mono: true },
          { h: "Labels", f: (m) => <span className="mono sm-muted">{JSON.stringify(m.labels || {})}</span> },
        ]}
      />
    </ListPage>
  );
}
