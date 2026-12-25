// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import React, { useEffect, useMemo, useState } from "react";
import { useSearchParams } from "react-router-dom";
import { ChevronDown, ChevronUp, Download, Plus, RefreshCw, SlidersHorizontal } from "lucide-react";
import { KUBE_DOWN_REASON, apiError, http, isUnauthorized, submit, submitJob, toast } from "../api/client";
import { useBackends, useBuckets, useInvalidate, useKubeUnavailable, useRefetchOnNavigate, useVolumesPage } from "../api/hooks";
import type { StorageVolume } from "../api/types";
import { depth, depthWidth } from "../lib/depth";
import { fmtBytes, gib, stateKind } from "../lib/format";
import { ADMIN_ONLY_DELETE, deleteNeedsAdmin, needsKubernetes, noSizeLimit, volumeActions } from "../lib/volumeActions";
import { useUi } from "../store/ui";
import { del } from "../ui/confirm";
import { Badge, Button, Copyable, FormModal, SlideOver, type FormField } from "../ui/kit";
import { ListPage } from "../ui/templates/ListPage";
import { LoadError } from "../ui/LoadError";
import { ScrollRegion } from "../ui/ScrollRegion";
import { Pager, useClampOffset, usePager } from "../ui/Pager";
import { useDismiss } from "../ui/useDismiss";
import { navCrumbs } from "../nav/routes";
import { CapacityRing, EmptyState } from "../graphics";
import "./Volumes.css";

const POLICIES = ["database", "production", "development", "shared", "ai"];
const STATES = ["bound", "available", "creating", "deleting", "failed"] as const;
const KINDS = ["block", "filesystem", "object"] as const;
const TARGETS = [
  { value: "kubernetes", label: "Kubernetes (Ceph)" },
  { value: "native", label: "Atlas Native" },
];
const NATIVE_KINDS = [
  { value: "block", label: "Block" },
  { value: "filesystem", label: "Filesystem" },
];
/** Capacity turns amber and red at the same points as lib/depth.ts. */
const FILL = { warnAt: 75, failAt: 90 };

/** Used space, with a bar when the size is known too. Draws nothing for a figure nobody reported. */
export function UsageCell({ used, size }: { used?: number | null; size?: number | null }) {
  if (used == null) return <span className="vl-used-text">—</span>;
  const pct = size != null && size > 0 ? (used / size) * 100 : null;
  const d = pct === null ? null : depth(pct);
  return (
    <div className="vl-used">
      {d ? (
        <div className={`at-mini ${d.cls}`} title={`${Math.round(pct!)}% · ${d.name}`} aria-hidden>
          <i style={{ width: depthWidth(pct) }} />
        </div>
      ) : null}
      <span className="vl-used-text">
        {fmtBytes(used)}
        {pct !== null ? ` · ${Math.round(pct)}%` : ""}
      </span>
    </div>
  );
}

export default function Volumes() {
  const [state, setState] = useState("");
  const [tenant, setTenant] = useState("");
  // /volumes?backend=<id> (from the Fleet page) starts with that backend selected.
  const [urlParams] = useSearchParams();
  const [backend, setBackend] = useState(() => urlParams.get("backend") ?? "");
  const [kind, setKind] = useState("");
  const [filtersOpen, setFiltersOpen] = useState(false);
  const filtersRef = useDismiss<HTMLDivElement>(filtersOpen, () => setFiltersOpen(false));
  const secondaryCount = [kind, backend, tenant].filter(Boolean).length;
  const [picked, setPicked] = useState<Set<string>>(new Set());
  const { page, setOffset: setPageOffset, setSize: setPageSize, reset } = usePager();
  // Filters are server-side, so a changed filter starts again at the first page.
  const filterKey = [state, tenant, backend, kind].join("|");
  const [seenFilters, setSeenFilters] = useState(filterKey);
  if (seenFilters !== filterKey) {
    setSeenFilters(filterKey);
    reset();
    setPicked(new Set());
  }
  const { data: paged, isError, error, refetch: reloadVolumes } = useVolumesPage(page, {
    state: state || undefined,
    tenant: tenant || undefined,
    backend: backend || undefined,
    kind: kind || undefined,
  });
  useRefetchOnNavigate(reloadVolumes);
  const vols = paged?.items;
  const total = paged?.total;
  useClampOffset(page.offset, page.limit, total, setPageOffset);
  const { data: backends } = useBackends();
  const roleLevel = useUi((s) => s.roleLevel);
  const kubeDown = useKubeUnavailable();
  const native = (backends || []).some((b) => b.backend_type === "native" && !b.cordoned);
  const inv = useInvalidate();
  const refetch = () => inv("volumes", "summary");
  const exportCsv = async () => {
    const qs = new URLSearchParams();
    if (state) qs.set("state", state);
    if (tenant) qs.set("tenant", tenant);
    if (backend) qs.set("backend", backend);
    if (kind) qs.set("kind", kind);
    try {
      const r = await http.get(`/volumes.csv${qs.toString() ? "?" + qs : ""}`, { responseType: "blob" });
      const url = URL.createObjectURL(r.data as Blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = "atlas-volumes.csv";
      a.click();
      URL.revokeObjectURL(url);
    } catch (e) {
      if (!isUnauthorized(e)) toast(`export CSV: ${apiError(e)}`, "err");
    }
  };
  const [createOpen, setCreateOpen] = useState(false);
  const [sel, setSel] = useState<StorageVolume | null>(null);
  const [modal, setModal] = useState<{ v: StorageVolume; kind: string } | null>(null);
  const { data: buckets } = useBuckets();
  // A selection never outlives its page: "Delete selected" must only count rows that are on screen.
  const setOffset = (n: number) => {
    setPicked(new Set());
    setPageOffset(n);
  };
  const setSize = (n: number) => {
    setPicked(new Set());
    setPageSize(n);
  };
  const [sort, setSort] = useState<{ key: string; dir: 1 | -1 }>({ key: "name", dir: 1 });

  const toggle = (k: string) =>
    setPicked((s) => {
      const n = new Set(s);
      if (n.has(k)) n.delete(k);
      else n.add(k);
      return n;
    });
  const toggleAll = (keys: string[]) => setPicked((s) => (keys.every((k) => s.has(k)) ? new Set() : new Set(keys)));
  const deletable = (vols || []).filter((v) => picked.has(v.id) && volumeActions(v, roleLevel).remove);
  const bulkDelete = () =>
    del(`${deletable.length} volume(s)`, () => {
      setPicked(new Set());
      deletable.forEach((v) => submitJob("delete", `/volumes/${v.id}?force=true`, null, `delete ${v.name}`, refetch));
    });

  const [params, setParams] = useSearchParams();
  useEffect(() => {
    // Deep link from Overview's "New volume": open the create dialog, then strip the flag.
    if (params.get("new") === "1") {
      // eslint-disable-next-line react-hooks/set-state-in-effect
      setCreateOpen(true);
      setParams({}, { replace: true });
    }
  }, [params, setParams]);
  useEffect(() => {
    const f = params.get("focus");
    if (f && vols) {
      const v = vols.find((x) => x.id === f);
      if (v) {
        // Deep-link support: open the volume named by ?focus=<id>, then strip it from the URL.
        // eslint-disable-next-line react-hooks/set-state-in-effect
        setSel(v);
        setParams({}, { replace: true });
      }
    }
  }, [params, vols, setParams]);

  const counts = useMemo(() => {
    const all = vols || [];
    return {
      total: all.length,
      bound: all.filter((v) => v.state === "bound").length,
      failed: all.filter((v) => v.state === "failed").length,
      block: all.filter((v) => v.kind === "block").length,
      fs: all.filter((v) => v.kind === "filesystem").length,
    };
  }, [vols]);

  const sorted = useMemo(() => {
    if (!vols) return undefined;
    const dir = sort.dir;
    return [...vols].sort((a, b) => {
      let ka: string | number;
      let kb: string | number;
      switch (sort.key) {
        case "size":
          ka = a.size_bytes;
          kb = b.size_bytes;
          break;
        case "used":
          ka = a.used_bytes ?? -1;
          kb = b.used_bytes ?? -1;
          break;
        case "state":
          ka = a.state;
          kb = b.state;
          break;
        case "kind":
          ka = a.kind;
          kb = b.kind;
          break;
        default:
          ka = a.name;
          kb = b.name;
      }
      return (ka < kb ? -1 : ka > kb ? 1 : 0) * dir;
    });
  }, [vols, sort]);

  const keys = (sorted || []).map((v) => v.id);
  const allSelected = keys.length > 0 && keys.every((k) => picked.has(k));

  const filtered = !!(state || tenant || backend || kind);
  const stateLine = (() => {
    if (!vols) return "Loading volumes…";
    if (!vols.length) return filtered ? "No volumes match these filters." : "No volumes yet.";
    if (counts.failed) {
      return `${counts.failed} volume${counts.failed === 1 ? "" : "s"} in failed state. Check before expanding.`;
    }
    const partial = total !== undefined && total > counts.total;
    return `${partial ? total.toLocaleString("en-US") : counts.total} volume${(partial ? total : counts.total) === 1 ? "" : "s"} · ${counts.bound} bound · ${counts.block} block · ${counts.fs} filesystem${partial ? " on this page" : ""}`;
  })();

  const clickSort = (key: string) =>
    setSort((s) => (s.key === key ? { key, dir: s.dir === 1 ? -1 : 1 } : { key, dir: 1 }));

  // The button makes the header keyboard operable; its click bubbles to the cell, which sorts.
  const sortHeader = (key: string, label: string) => (
    <th
      className="sortable"
      onClick={() => clickSort(key)}
      aria-sort={sort.key === key ? (sort.dir === 1 ? "ascending" : "descending") : undefined}
    >
      <button type="button" className="at-th-sort">
        {label}
        {sort.key === key &&
          (sort.dir === 1 ? <ChevronUp size={12} aria-hidden /> : <ChevronDown size={12} aria-hidden />)}
      </button>
    </th>
  );

  return (
    <ListPage
      crumbs={navCrumbs("volumes")}
      eyebrow={null}
      title="Volumes"
      state={stateLine}
      actions={
        <>
          <button type="button" className="at-btn" onClick={refetch}>
            <RefreshCw size={14} aria-hidden /> Refresh
          </button>
          <button type="button" className="at-btn" onClick={exportCsv}>
            <Download size={14} aria-hidden /> Export CSV
          </button>
          <button type="button" className="at-btn primary" onClick={() => setCreateOpen(true)}>
            <Plus size={14} aria-hidden /> Volume
          </button>
        </>
      }
    >
      <div className="at-chips">
        <button type="button" className={`at-chip${!state ? " on" : ""}`} aria-pressed={!state} onClick={() => setState("")}>
          All <span className="n">{vols ? (total ?? counts.total) : "—"}</span>
        </button>
        {STATES.map((s) => (
          <button
            key={s}
            type="button"
            className={`at-chip vl-cap${state === s ? " on" : ""}`}
            aria-pressed={state === s}
            onClick={() => setState(state === s ? "" : s)}
          >
            {s}
          </button>
        ))}
        <span className="grow" />
        <div className="vl-filter-anchor" ref={filtersRef}>
          <button
            type="button"
            className="at-btn compact"
            aria-expanded={filtersOpen}
            aria-haspopup="dialog"
            onClick={() => setFiltersOpen((v) => !v)}
          >
            <SlidersHorizontal size={13} aria-hidden />
            Filters
            {secondaryCount > 0 && <span className="vl-filter-count">{secondaryCount}</span>}
          </button>
          {filtersOpen && (
            <div className="at-theme-menu vl-filters" role="dialog" aria-label="Filters">
              <div>
                <div className="section-label">Kind</div>
                <div className="vl-filter-kinds" role="group" aria-label="Kind">
                  {KINDS.map((k) => (
                    <button
                      key={k}
                      type="button"
                      className={`at-chip vl-cap${kind === k ? " on" : ""}`}
                      aria-pressed={kind === k}
                      onClick={() => setKind(kind === k ? "" : k)}
                    >
                      {k}
                    </button>
                  ))}
                </div>
              </div>
              <label>
                <span className="section-label">Backend</span>
                <select
                  className="at-chip-field"
                  value={backend}
                  onChange={(e) => setBackend(e.target.value)}
                  aria-label="Backend filter"
                >
                  <option value="">All backends</option>
                  {(backends || []).map((b) => (
                    <option key={b.id} value={b.id}>
                      {b.name} ({b.backend_type})
                    </option>
                  ))}
                </select>
              </label>
              <label>
                <span className="section-label">Tenant</span>
                <input
                  className="at-chip-field"
                  placeholder="Any tenant"
                  value={tenant}
                  onChange={(e) => setTenant(e.target.value)}
                />
              </label>
              {secondaryCount > 0 && (
                <button
                  type="button"
                  className="at-theme-item"
                  onClick={() => {
                    setKind("");
                    setBackend("");
                    setTenant("");
                  }}
                >
                  Clear filters
                </button>
              )}
            </div>
          )}
        </div>
      </div>

      <div className="at-panel">
        <div className="at-panel-bar">
          <span className="at-caption">{filtered ? "Matching volumes" : "All volumes"}</span>
          <span className="grow" />
          {picked.size > 0 ? (
            <>
              <span className="at-sub vl-bar-note">{picked.size} selected</span>
              {deletable.length > 0 && (
                <button type="button" className="at-btn compact" onClick={bulkDelete}>
                  Delete selected
                </button>
              )}
              <button type="button" className="at-btn compact" onClick={() => setPicked(new Set())}>
                Clear
              </button>
            </>
          ) : (
            <span className="at-sub vl-bar-note">{sorted ? `${sorted.length} shown` : "…"}</span>
          )}
        </div>

        {!sorted ? (
          isError ? (
            <LoadError message={apiError(error)} onRetry={() => void reloadVolumes()} />
          ) : (
            <div className="at-loading">Loading volumes…</div>
          )
        ) : !sorted.length ? (
          <EmptyState
            art="volume"
            title={filtered ? "No volumes match your filters" : "No volumes yet"}
            description={filtered ? undefined : "Create a block or filesystem volume to get started."}
          >
            {!filtered && (
              <button type="button" className="at-btn primary" onClick={() => setCreateOpen(true)}>
                <Plus size={14} aria-hidden /> Create volume
              </button>
            )}
          </EmptyState>
        ) : (
          <ScrollRegion label="Volumes table">
            <table className="at-tbl vl-table">
              <thead>
                <tr>
                  <th style={{ width: 36 }}>
                    <input type="checkbox" checked={allSelected} onChange={() => toggleAll(keys)} aria-label="Select all" />
                  </th>
                  {sortHeader("name", "Name")}
                  {sortHeader("kind", "Kind")}
                  {sortHeader("size", "Size")}
                  <th>Used</th>
                  {sortHeader("state", "State")}
                  <th>Class</th>
                  <th>PVC / RBD</th>
                  <th>
                    <span className="sr-only">Actions</span>
                  </th>
                </tr>
              </thead>
              <tbody>
                {sorted.map((v) => {
                  const can = volumeActions(v, roleLevel);
                  const noKube = kubeDown && needsKubernetes(v);
                  const noKubeProps = noKube ? { disabled: true, title: KUBE_DOWN_REASON } : {};
                  return (
                    <tr
                      key={v.id}
                      className={picked.has(v.id) ? "selected cursor-pointer" : "cursor-pointer"}
                      onClick={() => setSel(v)}
                    >
                      <td onClick={(e) => e.stopPropagation()}>
                        <input
                          type="checkbox"
                          checked={picked.has(v.id)}
                          onChange={() => toggle(v.id)}
                          aria-label={`Select ${v.name}`}
                        />
                      </td>
                      <td className="mono">
                        {/* Keyboard route to the details panel: the click bubbles to the row. */}
                        <button type="button" className="a-link vl-name">
                          {v.name}
                        </button>
                      </td>
                      <td>{v.kind}</td>
                      <td className="mono">{noSizeLimit(v) ? "No limit" : fmtBytes(v.size_bytes)}</td>
                      <td>
                        <UsageCell used={v.used_bytes} size={noSizeLimit(v) ? null : v.size_bytes} />
                      </td>
                      <td>
                        <Badge kind={stateKind(v.state)} dot>
                          {v.state}
                        </Badge>
                        {v.state_reason && (
                          <span className="vl-reason" title={v.state_reason}>
                            {v.state_reason}
                          </span>
                        )}
                      </td>
                      <td className="mono">{v.storage_class_name || "—"}</td>
                      <td className="mono vl-dim">
                        <span className="vl-source" title={v.pvc_name || v.backend_native_id || undefined}>
                          {v.pvc_name || v.backend_native_id || "—"}
                        </span>
                      </td>
                      <td onClick={(e) => e.stopPropagation()}>
                        <div className="at-row-actions">
                          {can.snapshot && (
                            <button type="button" className="at-act" onClick={() => setModal({ v, kind: "snapshot" })} {...noKubeProps}>
                              Snapshot
                            </button>
                          )}
                          {can.expand && (
                            <button type="button" className="at-act" onClick={() => setModal({ v, kind: "expand" })} {...noKubeProps}>
                              Expand
                            </button>
                          )}
                          {can.schedule && (
                            <button type="button" className="at-act" onClick={() => setModal({ v, kind: "schedule" })} {...noKubeProps}>
                              Schedule
                            </button>
                          )}
                          {can.remove && (
                            <button
                              type="button"
                              className="at-act danger"
                              {...noKubeProps}
                              onClick={() =>
                                del(`volume ${v.name}`, () =>
                                  submitJob("delete", `/volumes/${v.id}?force=true`, null, `delete ${v.name}`, refetch),
                                )
                              }
                            >
                              Delete
                            </button>
                          )}
                          {deleteNeedsAdmin(v, roleLevel) && (
                            <button type="button" className="at-act danger" disabled title={ADMIN_ONLY_DELETE}>
                              Delete
                            </button>
                          )}
                        </div>
                      </td>
                    </tr>
                  );
                })}
              </tbody>
            </table>
          </ScrollRegion>
        )}
        {vols && (
          <Pager {...page} count={vols.length} total={total} noun="Volumes" onOffset={setOffset} onLimit={setSize} />
        )}
      </div>

      <FormModal
        open={createOpen}
        onClose={() => setCreateOpen(false)}
        title="Create volume"
        submitLabel="Create"
        fields={(vals): FormField[] => {
          const onNative = native && vals.target === "native";
          const size: FormField = { name: "size_gib", label: "Size (GiB)", type: "number", value: "1", min: 1 };
          return [
            { name: "name", label: "Name", placeholder: "my-volume" },
            { name: "tenant_id", label: "Tenant", value: "default" },
            ...(native ? [{ name: "target", label: "Create on", options: TARGETS }] : []),
            ...(onNative
              ? [
                  { name: "kind", label: "Volume kind", options: NATIVE_KINDS },
                  // A native filesystem has no size limit, so there is nothing to ask for.
                  ...(vals.kind === "filesystem" ? [] : [size]),
                ]
              : [
                  size,
                  { name: "policy", label: "Policy (intent)", options: POLICIES.map((p) => ({ value: p, label: p })) },
                  { name: "namespace", label: "Namespace", value: "default" },
                ]),
          ];
        }}
        onSubmit={(v) => {
          const volume = { tenant_id: v.tenant_id, name: v.name };
          const body =
            native && v.target === "native"
              ? {
                  ...volume,
                  kind: v.kind,
                  // The gateway requires a size; a filesystem ignores it.
                  size_bytes: gib(v.kind === "filesystem" ? 1 : +v.size_gib),
                  kubernetes: { backend_id: "bkd_native", create_pvc: false },
                }
              : { ...volume, size_bytes: gib(+v.size_gib), policy: v.policy, kubernetes: { namespace: v.namespace } };
          return submitJob("post", "/volumes", body, `create ${v.name}`, refetch);
        }}
      />

      {modal?.kind === "snapshot" && (
        <FormModal
          open
          onClose={() => setModal(null)}
          title={`Snapshot ${modal.v.name}`}
          submitLabel="Snapshot"
          fields={[
            {
              name: "name",
              label: "Snapshot name (optional)",
              optional: true,
              pattern: /^[a-zA-Z0-9_.-]+$/,
              hint: "Letters, digits, dot, dash, underscore only. Leave blank to auto-generate.",
            },
          ]}
          onSubmit={(x) =>
            submitJob("post", `/volumes/${modal.v.id}/snapshots`, { name: x.name || undefined }, "snapshot", refetch)
          }
        />
      )}
      {modal?.kind === "expand" && (
        <FormModal
          open
          onClose={() => setModal(null)}
          title={`Expand ${modal.v.name}`}
          submitLabel="Expand"
          fields={[
            {
              name: "size_gib",
              label: "New size (GiB)",
              type: "number",
              value: String(Math.ceil(modal.v.size_bytes / 1073741824) + 1),
              min: Math.ceil(modal.v.size_bytes / 1073741824) + 1,
              hint: `Current size: ${fmtBytes(modal.v.size_bytes)}. Expand only grows.`,
            },
          ]}
          onSubmit={(x) =>
            submitJob("post", `/volumes/${modal.v.id}/expand`, { new_size_bytes: gib(+x.size_gib) }, "expand", refetch)
          }
        />
      )}
      {modal?.kind === "schedule" && (
        <FormModal
          open
          onClose={() => setModal(null)}
          title={`Schedule for ${modal.v.name}`}
          submitLabel="Create schedule"
          fields={(vals) => [
            { name: "kind", label: "Kind", options: [{ value: "snapshot", label: "snapshot" }, { value: "backup", label: "backup" }] },
            { name: "interval_secs", label: "Interval (seconds)", type: "number", value: "3600", min: 60 },
            { name: "keep", label: "Keep", type: "number", value: "24", min: 0 },
            ...(vals.kind === "backup"
              ? [
                  {
                    name: "bucket_id",
                    label: "Bucket (backup only)",
                    options: [
                      { value: "", label: "—" },
                      ...(buckets || [])
                        .filter((b) => b.state === "bound")
                        .map((b) => ({ value: b.id, label: b.bucket_name || b.id })),
                    ],
                  },
                  {
                    name: "mode",
                    label: "Mode (backup)",
                    options: [
                      { value: "data", label: "data (full copy)" },
                      { value: "incremental", label: "incremental (changes only)" },
                      { value: "manifest", label: "manifest (metadata only, no data)" },
                    ],
                  },
                ]
              : []),
          ]}
          onSubmit={(x) =>
            submit(
              "post",
              `/volumes/${modal.v.id}/schedule`,
              {
                kind: x.kind,
                interval_secs: +x.interval_secs,
                keep: +x.keep,
                bucket_id: x.bucket_id || undefined,
                mode: x.mode,
              },
              "schedule",
              () => inv("schedules"),
            )
          }
        />
      )}

      <VolumeDrawer vol={sel} onClose={() => setSel(null)} refetch={refetch} />
    </ListPage>
  );
}

function VolumeDrawer({ vol, onClose, refetch }: { vol: StorageVolume | null; onClose: () => void; refetch: () => void }) {
  const inv = useInvalidate();
  const roleLevel = useUi((s) => s.roleLevel);
  const [bindings, setBindings] = useState<any[] | null>(null);
  const [labels, setLabels] = useState<Record<string, string> | null>(null);
  const [lk, setLk] = useState("");
  const [lv, setLv] = useState("");
  if (vol && bindings === null) {
    http.get(`/volumes/${vol.id}/bindings`).then((r) => setBindings(r.data)).catch(() => setBindings([]));
    http.get(`/volumes/${vol.id}/labels`).then((r) => setLabels(r.data || {})).catch(() => setLabels({}));
  }
  const close = () => {
    setBindings(null);
    setLabels(null);
    onClose();
  };
  if (!vol) return null;
  return (
    <SlideOver open={!!vol} onClose={close} title={<span className="mono">{vol.name}</span>} width={480}>
      <div className="space-y-4 text-sm">
        <div>
          <CapacityRing
            label="Volume usage"
            usedBytes={vol.used_bytes}
            totalBytes={noSizeLimit(vol) ? null : vol.size_bytes}
            size={168}
            {...FILL}
          />
        </div>
        <div className="grid grid-cols-2 gap-2">
          <Kv k="ID" v={<Copyable text={vol.id} label={`volume ID ${vol.id}`} />} mono />
          <Kv k="Kind" v={vol.kind} />
          <Kv k="Size" v={noSizeLimit(vol) ? "No limit" : fmtBytes(vol.size_bytes)} />
          <Kv k="Used" v={vol.used_bytes != null ? fmtBytes(vol.used_bytes) : "—"} />
          <Kv k="State" v={vol.state} />
          {vol.state_reason && <Kv k="Reason" v={vol.state_reason} />}
          <Kv k="Class" v={vol.storage_class_name || "—"} mono />
          <Kv k="Namespace" v={vol.kubernetes_namespace || "—"} />
          <Kv k="PVC" v={vol.pvc_name || "—"} mono />
          <Kv k="Native ID" v={vol.backend_native_id || "—"} mono />
        </div>
        <div>
          <div className="section-label mb-1">Labels</div>
          <div className="flex flex-wrap gap-1.5 mb-2">
            {labels && Object.entries(labels).length
              ? Object.entries(labels).map(([k, v]) => (
                  <Badge key={k} kind="info" className="normal-case">
                    {k}={String(v)}
                  </Badge>
                ))
              : <span className="text-muted-foreground">none</span>}
          </div>
          <div className="flex gap-2">
            <input className="field" placeholder="key" aria-label="Label key" value={lk} onChange={(e) => setLk(e.target.value)} />
            <input className="field" placeholder="value" aria-label="Label value" value={lv} onChange={(e) => setLv(e.target.value)} />
            <Button
              variant="primary"
              size="sm"
              disabled={!lk}
              onClick={async () => {
                try {
                  const r = await http.put(`/volumes/${vol.id}/labels`, { [lk]: lv });
                  setLabels(r.data);
                  setLk("");
                  setLv("");
                  inv("volumes");
                } catch (e) {
                  if (!isUnauthorized(e)) toast(`set label: ${apiError(e)}`, "err");
                }
              }}
            >
              Set
            </Button>
          </div>
        </div>
        <div>
          <div className="section-label mb-1">Product bindings</div>
          {bindings && bindings.length ? (
            <div className="space-y-1">
              {bindings.map((b, i) => (
                <div key={i} className="mono text-xs">
                  {b.product} · {b.resource_type}/{b.resource_id} · {b.role}
                </div>
              ))}
            </div>
          ) : (
            <span className="text-muted-foreground">none</span>
          )}
        </div>
        {deleteNeedsAdmin(vol, roleLevel) && (
          <div className="flex gap-2 pt-2">
            <Button variant="danger" disabled title={ADMIN_ONLY_DELETE}>
              Delete volume
            </Button>
            <span className="text-muted-foreground text-xs self-center">{ADMIN_ONLY_DELETE}</span>
          </div>
        )}
        {volumeActions(vol, roleLevel).remove && (
          <div className="flex gap-2 pt-2">
            <Button
              variant="danger"
              onClick={() =>
                del(`volume ${vol.name}`, () => {
                  submitJob("delete", `/volumes/${vol.id}?force=true`, null, `delete ${vol.name}`, refetch);
                  close();
                })
              }
            >
              Delete volume
            </Button>
          </div>
        )}
      </div>
    </SlideOver>
  );
}

function Kv({ k, v, mono }: { k: string; v: React.ReactNode; mono?: boolean }) {
  return (
    <div>
      <div className="section-label">{k}</div>
      <div className={mono ? "mono vl-wrap" : "vl-wrap"}>{v}</div>
    </div>
  );
}
