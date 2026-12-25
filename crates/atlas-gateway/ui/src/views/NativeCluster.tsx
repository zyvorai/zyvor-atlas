// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
// Native cluster panel (Cluster page): per-node state, metadata groups, data nodes, rebuild backlog
// and limits from GET /native/health. Every state is a word as well as a colour.
import { apiError } from "../api/client";
import {
  isNativeDisabled,
  useNativeHealth,
  type NativeDataNode,
  type NativeGroupHealth,
  type NativeHealthStatus,
  type NativeNodeHealth,
  type NativeNodeState,
} from "../api/nativeHealth";
import { Badge } from "../ui/kit";
import { Table } from "../ui/Table";
import { fmtBytesOpt, num } from "../lib/format";
import "./NativeCluster.css";

const STATUS: Record<NativeHealthStatus, { word: string; kind: "success" | "warning" | "danger" | "neutral" }> = {
  ok: { word: "Healthy", kind: "success" },
  degraded: { word: "Degraded", kind: "warning" },
  critical: { word: "Critical", kind: "danger" },
  unknown: { word: "Unknown", kind: "neutral" },
};

const NODE: Record<NativeNodeState, { word: string; kind: "success" | "warning" | "danger" | "neutral" }> = {
  ready: { word: "Ready", kind: "success" },
  not_ready: { word: "Not ready", kind: "warning" },
  stopped: { word: "Replica stopped", kind: "danger" },
  unreachable: { word: "Unreachable", kind: "danger" },
  unknown: { word: "Unknown", kind: "neutral" },
};

const REASON: Record<string, string> = { no_space: "disk full", storage_error: "storage error" };

/** `enabled`: whether the gateway runs the native backend; `null` while that is not yet known. */
export function NativeCluster({ enabled = true }: { enabled?: boolean | null }) {
  const { data, isLoading, isError, error, refetch } = useNativeHealth(enabled === true);

  if (enabled === false || (isError && isNativeDisabled(error))) {
    return (
      <section className="at-panel nc-note" aria-label="Native cluster">
        <h2 className="at-caption nc-title">Native cluster</h2>
        <p>The atlas-native backend is not enabled on this gateway.</p>
      </section>
    );
  }
  if (isError) {
    return (
      <section className="at-panel nc-note" aria-label="Native cluster">
        <h2 className="at-caption nc-title">Native cluster</h2>
        <p role="alert">Couldn&apos;t read native cluster health. {apiError(error)}</p>
        <button type="button" className="at-btn" onClick={() => refetch()}>
          Retry
        </button>
      </section>
    );
  }
  if (isLoading || !data) {
    return (
      <section className="at-panel nc-note" aria-label="Native cluster" aria-busy="true">
        <h2 className="at-caption nc-title">Native cluster</h2>
        <p>Loading native cluster health…</p>
      </section>
    );
  }

  const st = STATUS[data.status] ?? STATUS.unknown;
  const nodes = data.nodes ?? [];
  const groups = data.groups ?? [];
  const dataNodes = data.data_nodes ?? [];
  const problems = (data.problems ?? []).filter((p) => p.severity !== "info");
  const maxUsed = Math.max(0, ...dataNodes.map((d) => d.used_bytes ?? 0));
  const lim = data.limits;
  const rb = data.rebuild;

  return (
    <section className="at-panel nc" aria-label="Native cluster">
      <header className="nc-head">
        <h2 className="at-caption nc-title">Native cluster</h2>
        <Badge kind={st.kind} dot>
          {st.word}
        </Badge>
        <span className="nc-summary">{data.summary}</span>
        <button type="button" className="at-btn" onClick={() => refetch()}>
          Refresh
        </button>
      </header>

      {problems.length > 0 && (
        <ul className="nc-problems" aria-label="Problems">
          {problems.map((p, i) => (
            <li key={`${p.code}-${i}`}>
              <Badge kind={p.severity === "critical" ? "danger" : "warning"}>{p.severity === "critical" ? "Critical" : "Warning"}</Badge>{" "}
              {p.message}
            </li>
          ))}
        </ul>
      )}

      <div className="at-instrs">
        <div className="at-instr">
          <div className="at-caption">Inodes</div>
          <div className="at-val md">{lim?.inodes == null ? "—" : num(lim.inodes)}</div>
          <div className="at-delta">
            {lim?.catalog_estimate_bytes == null ? (lim?.filesystems_error ?? "not listed") : `≈ ${fmtBytesOpt(lim.catalog_estimate_bytes)} catalog memory`}
          </div>
        </div>
        <div className="at-instr">
          <div className="at-caption">Degraded extents</div>
          <div className="at-val md">{num(rb?.degraded_extents)}</div>
          <div className="at-delta">
            {num(rb?.at_risk_extents)} at risk · {num(rb?.unrebuildable_extents)} unrebuildable
          </div>
        </div>
        <div className="at-instr">
          <div className="at-caption">Device bytes in use</div>
          <div className="at-val md">{fmtBytesOpt(data.capacity?.used_device_bytes)}</div>
          <div className="at-delta">{fmtBytesOpt(data.capacity?.reusable_free_bytes)} reusable</div>
        </div>
        <div className="at-instr">
          <div className="at-caption">Layout</div>
          <div className="at-val md">{data.layout ? `${data.layout.replicas}×` : "—"}</div>
          <div className="at-delta">{data.layout ? `${fmtBytesOpt(data.layout.extent_bytes)} extents` : "—"}</div>
        </div>
      </div>
      <p className="nc-fine">{data.capacity?.note}</p>

      <div className="at-stack">
        <Table
          soundings
          panelTitle="Nodes"
          rows={nodes}
          rowKey={(n: NativeNodeHealth) => n.endpoint}
          empty="No native nodes answered."
          cols={[
            { h: "Node", f: (n: NativeNodeHealth) => n.node_id, mono: true },
            {
              h: "State",
              f: (n: NativeNodeHealth) => {
                const s = NODE[n.state] ?? NODE.unknown;
                return (
                  <Badge kind={s.kind} dot title={n.error || n.ready_detail || undefined}>
                    {s.word}
                  </Badge>
                );
              },
            },
            { h: "Roles", f: (n: NativeNodeHealth) => n.roles.join(", ") || "—" },
            {
              h: "Stopped replica",
              f: (n: NativeNodeHealth) =>
                n.stopped_replicas.length
                  ? n.stopped_replicas
                      .map(
                        (r) =>
                          `${r.group != null ? `group ${r.group}: ` : ""}${REASON[r.reason] ?? r.reason}, ${r.restart_wanted ? "restart wanted" : "no restart wanted"}`,
                      )
                      .join("; ")
                  : "—",
            },
          ]}
        />
        <Table
          soundings
          panelTitle="Metadata groups"
          rows={groups}
          rowKey={(g: NativeGroupHealth) => String(g.group)}
          empty="No metadata group reported."
          cols={[
            { h: "Group", f: (g: NativeGroupHealth) => g.group, mono: true },
            {
              h: "Leader",
              f: (g: NativeGroupHealth) =>
                g.leaderless ? <Badge kind="danger" dot>No leader</Badge> : g.leader_disagreement ? <Badge kind="warning" dot>Disagreement</Badge> : g.leader,
            },
            { h: "Term", f: (g: NativeGroupHealth) => g.term ?? "—" },
            { h: "Voters reporting", f: (g: NativeGroupHealth) => `${g.voters_reporting} of ${g.nodes_reporting}` },
            { h: "Applied spread", f: (g: NativeGroupHealth) => num(g.applied_index_spread) },
          ]}
        />
        <Table
          soundings
          panelTitle="Data nodes"
          rows={dataNodes}
          rowKey={(d: NativeDataNode) => d.id}
          empty="No data nodes reported."
          cols={[
            { h: "Node", f: (d: NativeDataNode) => d.id, mono: true },
            {
              h: "State",
              f: (d: NativeDataNode) =>
                d.draining ? <Badge kind="info" dot>Draining</Badge> : d.up ? <Badge kind="success" dot>Up</Badge> : <Badge kind="danger" dot>Down</Badge>,
            },
            { h: "Failed devices", f: (d: NativeDataNode) => d.failed_devices?.length ?? 0 },
            {
              h: "Device bytes in use",
              f: (d: NativeDataNode) =>
                d.used_bytes == null ? (
                  "—"
                ) : (
                  <span className="nc-use">
                    {/* The text carries the value; the bar only compares nodes. */}
                    <span className="nc-bar" aria-hidden>
                      <span style={{ width: `${maxUsed ? Math.max(2, (d.used_bytes / maxUsed) * 100) : 0}%` }} />
                    </span>
                    {fmtBytesOpt(d.used_bytes)}
                  </span>
                ),
            },
          ]}
        />
      </div>
    </section>
  );
}

export default NativeCluster;
