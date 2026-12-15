// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { useMemo, useState } from "react";
import { useNavigate } from "react-router-dom";
import { apiError } from "../api/client";
import { useFleet } from "../api/hooks";
import type { FleetCluster } from "../api/hooks";
import { Badge, Button } from "../ui/kit";
import { ListPage } from "../ui/templates/ListPage";
import { navCrumbs } from "../nav/routes";
import { Table } from "../ui/Table";
import { fmtBytes, healthKind, num, timeAgo } from "../lib/format";
import { EmptyState } from "../graphics";
import { UsageCell } from "./Volumes";
import "./Fleet.css";

/** A cluster that needs a look: not healthy, cordoned, an OSD down, or an open alert names it. */
export function needsAttention(c: FleetCluster): boolean {
  return c.health !== "ok" || c.cordoned || c.osds_up < c.osds || (c.open_alerts ?? 0) > 0 || c.status !== "active";
}

/** Why a cluster needs a look, in the words a person would use. */
export function attentionReasons(c: FleetCluster): string[] {
  const out: string[] = [];
  if (c.health !== "ok") out.push(`health ${c.health}`);
  if (c.osds_up < c.osds) out.push(`${c.osds - c.osds_up} OSD${c.osds - c.osds_up === 1 ? "" : "s"} down`);
  if ((c.open_alerts ?? 0) > 0) out.push(`${c.open_alerts} open alert${c.open_alerts === 1 ? "" : "s"}`);
  if (c.cordoned) out.push("cordoned");
  if (c.status !== "active") out.push(`status ${c.status}`);
  return out;
}

/** Every cluster the gateway knows, on one page. */
export default function Fleet() {
  const { data, isError, error, refetch } = useFleet();
  const nav = useNavigate();
  const [only, setOnly] = useState(false);
  const all = data?.clusters;
  const attention = useMemo(() => (all || []).filter(needsAttention), [all]);
  const shown = only ? attention : all;
  const backends = new Set((all || []).map((c) => c.backend_id)).size;
  const n = all?.length || 0;
  return (
    <ListPage
      crumbs={navCrumbs("fleet")}
      eyebrow="Infrastructure"
      title="Fleet"
      state={
        !all
          ? isError
            ? "Couldn't load the fleet."
            : "Loading the fleet…"
          : n
            ? `${n} cluster${n === 1 ? "" : "s"} across ${backends} backend${backends === 1 ? "" : "s"}. ${
                attention.length ? `${attention.length} need${attention.length === 1 ? "s" : ""} attention.` : "All healthy."
              }`
            : "No clusters yet. Register a backend to see it here."
      }
    >
      {all && all.length > 0 && (
        <div className="at-chips">
          <button type="button" className={`at-chip${!only ? " on" : ""}`} aria-pressed={!only} onClick={() => setOnly(false)}>
            All <span className="n">{n}</span>
          </button>
          <button type="button" className={`at-chip${only ? " on" : ""}`} aria-pressed={only} onClick={() => setOnly(true)}>
            Needs attention <span className="n">{attention.length}</span>
          </button>
        </div>
      )}
      {all && !all.length ? (
        <div className="at-panel">
          <EmptyState art="pool" title="No clusters yet" description="Clusters appear here once a backend has been discovered.">
            <button type="button" className="at-btn primary" onClick={() => nav("/backends")}>
              Open backends
            </button>
          </EmptyState>
        </div>
      ) : (
        <Table
          soundings
          panelTitle={only ? "Clusters needing attention" : "All clusters"}
          rows={shown}
          error={isError}
          errorDetail={isError ? apiError(error) : undefined}
          onRetry={() => refetch()}
          empty="Nothing needs attention."
          rowKey={(c) => c.cluster_id}
          cols={[
            {
              h: "Cluster",
              f: (c) => (
                <span className="fl-name">
                  <span className="mono">{c.name}</span>
                  {needsAttention(c) && <span className="fl-why">{attentionReasons(c).join(" · ")}</span>}
                </span>
              ),
            },
            {
              h: "Backend",
              f: (c) => (
                <span className="fl-backend">
                  <Badge kind="neutral">{c.backend_type.replace(/_/g, " ")}</Badge>
                  <span className="mono fl-dim">{c.backend_id}</span>
                  {c.cordoned && <Badge kind="warning">cordoned</Badge>}
                </span>
              ),
            },
            { h: "Health", f: (c) => <Badge kind={healthKind(c.health)} dot>{c.health}</Badge> },
            {
              h: "Capacity",
              f: (c) =>
                c.raw_capacity_bytes ? (
                  <UsageCell used={c.used_capacity_bytes} size={c.raw_capacity_bytes} />
                ) : (
                  <span className="fl-dim">{c.used_capacity_bytes != null ? fmtBytes(c.used_capacity_bytes) : "—"}</span>
                ),
            },
            { h: "Pools", f: (c) => num(c.pools) },
            {
              h: "OSDs",
              f: (c) => (
                <span className="fl-nowrap" title={c.osds ? undefined : "This backend reports no OSDs"}>
                  {c.osds ? `${c.osds_up}/${c.osds} up` : "—"}
                </span>
              ),
            },
            { h: "Volumes", f: (c) => num(c.volumes) },
            {
              h: "Alerts",
              f: (c) =>
                c.open_alerts == null ? (
                  <span className="fl-dim" title="Alerts are not attributed per tenant">
                    —
                  </span>
                ) : c.open_alerts ? (
                  <Badge kind="danger">{c.open_alerts}</Badge>
                ) : (
                  "0"
                ),
            },
            { h: "Discovered", f: (c) => <span className="fl-dim">{c.discovered_at ? timeAgo(c.discovered_at) : "never"}</span> },
          ]}
          actions={(c) => (
            <>
              <Button size="sm" aria-label={`Open the cluster page (${c.name})`} onClick={() => nav(`/cluster?cluster=${encodeURIComponent(c.cluster_id)}`)}>
                Cluster
              </Button>
              <Button
                size="sm"
                aria-label={`Volumes on ${c.name}`}
                onClick={() => nav(`/volumes?backend=${encodeURIComponent(c.backend_id)}`)}
              >
                Volumes
              </Button>
            </>
          )}
        />
      )}
    </ListPage>
  );
}
