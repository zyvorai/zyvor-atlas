// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { useState } from "react";
import { useNavigate } from "react-router-dom";
import { useInvalidate, useKubeUnavailable, useRefetchOnNavigate, useSnapshotsPage, useVolumes } from "../api/hooks";
import type { StorageSnapshot } from "../api/types";
import { Badge, Button, Copyable, FormModal } from "../ui/kit";
import { ListPage } from "../ui/templates/ListPage";
import { navCrumbs } from "../nav/routes";
import { confirmThen, del } from "../ui/confirm";
import { Table } from "../ui/Table";
import { Pager, useClampOffset, usePager } from "../ui/Pager";
import { stateKind, timeAgo } from "../lib/format";
import { KUBE_DOWN_REASON, apiError, submitJob } from "../api/client";
import { ROLE_ADMIN } from "../lib/auth";
import { needsKubernetes, volumeActions } from "../lib/volumeActions";
import { useUi } from "../store/ui";
import { EmptyState } from "../graphics";
import "./Snapshots.css";

// The one refusal `force` overrides: the snapshot still has clones or restores. Any other refusal
// (role, open review, lock) stands, so force is never offered for it.
function dependentsReason(e: unknown): string | null {
  const status = (e as { response?: { status?: number } })?.response?.status;
  const reason = apiError(e);
  return status === 409 && /dependent volume/i.test(reason) ? reason : null;
}

export default function Snapshots() {
  const nav = useNavigate();
  const { page, setOffset: setPageOffset, setSize: setPageSize } = usePager();
  const { data: paged, isError, error, refetch: reload } = useSnapshotsPage(page);
  useRefetchOnNavigate(reload);
  const data = paged?.items;
  useClampOffset(page.offset, page.limit, paged?.total, setPageOffset);
  const inv = useInvalidate();
  const refetch = () => inv("snapshots", "volumes");
  const [modal, setModal] = useState<{ s: StorageSnapshot; kind: string } | null>(null);
  const [creating, setCreating] = useState(false);
  const roleLevel = useUi((s) => s.roleLevel);
  const kubeDown = useKubeUnavailable();
  const { data: volumes } = useVolumes();
  // The same rule as the Volumes page's Snapshot button, so both offer the same volumes.
  const snapshottable = (volumes || []).filter(
    (v) => volumeActions(v, roleLevel).snapshot && !(kubeDown && needsKubernetes(v)),
  );
  const newSnapshot = (
    <button
      type="button"
      className="at-btn primary"
      onClick={() => setCreating(true)}
      disabled={!snapshottable.length}
      title={snapshottable.length ? undefined : kubeDown ? KUBE_DOWN_REASON : "No volume here can be snapshotted."}
    >
      New snapshot
    </button>
  );
  const [picked, setPicked] = useState<Set<string>>(new Set());
  // A selection never outlives its page: "Delete selected" must only count rows that are on screen.
  const setOffset = (n: number) => {
    setPicked(new Set());
    setPageOffset(n);
  };
  const setSize = (n: number) => {
    setPicked(new Set());
    setPageSize(n);
  };
  const toggle = (k: string) =>
    setPicked((s) => {
      const n = new Set(s);
      if (n.has(k)) n.delete(k);
      else n.add(k);
      return n;
    });
  const toggleAll = (keys: string[]) => setPicked((s) => (keys.every((k) => s.has(k)) ? new Set() : new Set(keys)));
  // Deletes without force; submitJob toasts the gateway's reason for each refusal. An admin is then
  // asked once, separately, whether to force the ones that were refused for having dependents.
  const deleteSnapshots = async (targets: { id: string; name: string }[]) => {
    const refused: { id: string; name: string; reason: string }[] = [];
    await Promise.all(
      targets.map((t) =>
        submitJob("delete", `/snapshots/${t.id}`, null, "delete snapshot", refetch).catch((e) => {
          const reason = dependentsReason(e);
          if (reason) refused.push({ ...t, reason });
        }),
      ),
    );
    if (!refused.length || roleLevel < ROLE_ADMIN) return;
    const what = refused.length === 1 ? `snapshot ${refused[0].name}` : `${refused.length} snapshots`;
    await confirmThen(
      {
        title: `Force delete ${what}?`,
        message: [
          "The gateway refused:",
          ...refused.map((r) => `${r.name}: ${r.reason}`),
          "Force deletes even though volumes were cloned or restored from it. This cannot be undone.",
        ].join("\n"),
        confirmLabel: "Force delete",
        danger: true,
      },
      () =>
        refused.forEach((r) =>
          submitJob("delete", `/snapshots/${r.id}?force=true`, null, "force delete snapshot", refetch).catch(() => {}),
        ),
    );
  };
  const bulkDelete = () =>
    del(`${picked.size} snapshot(s)`, () => {
      const targets = [...picked].map((id) => ({ id, name: data?.find((s) => s.id === id)?.name || id }));
      setPicked(new Set());
      return deleteSnapshots(targets);
    });
  const n = paged?.total ?? data?.length ?? 0;
  // Clone and restore both make a new volume, so neither asks for a typed confirmation. A namespace
  // can only be chosen when the source has no claim to take it from (and native volumes have none).
  const source = modal && volumes?.find((v) => v.id === modal.s.volume_id);
  const askNamespace = !!modal && !modal.s.volume_id.startsWith("vol_native_") && !source?.kubernetes_namespace;
  const copyFields = [
    { name: "name", label: "New volume name", hint: "A new volume is created. The source volume is not changed." },
    ...(askNamespace ? [{ name: "namespace", label: "Namespace (optional)", optional: true }] : []),
  ];
  return (
    <ListPage
      crumbs={navCrumbs("snapshots")}
      eyebrow={null}
      title="Snapshots"
      state={
        !data
          ? isError
            ? "Couldn't load snapshots."
            : "Loading snapshots…"
          : n
            ? `${n} point-in-time ${n === 1 ? "copy" : "copies"}. Clone or restore one into a new volume.`
            : "No snapshots yet."
      }
      actions={newSnapshot}
    >
      {data && !data.length ? (
        <div className="at-panel">
          <EmptyState art="snapshot" title="No snapshots yet" description="A snapshot is a point-in-time copy of a volume.">
            <button type="button" className="at-btn" onClick={() => nav("/volumes")}>
              Open Volumes
            </button>
          </EmptyState>
        </div>
      ) : (
        <Table
          soundings
          panelTitle="All snapshots"
          panelExtra={
            picked.size > 0 ? (
              <>
                <span className="at-sub sn-bar-note">{picked.size} selected</span>
                <button type="button" className="at-btn compact" onClick={bulkDelete}>
                  Delete selected
                </button>
                <button type="button" className="at-btn compact" onClick={() => setPicked(new Set())}>
                  Clear
                </button>
              </>
            ) : undefined
          }
          rows={data}
          pageTotal={paged?.total}
          footer={
            data && (
              <Pager {...page} count={data.length} total={paged?.total} noun="Snapshots" onOffset={setOffset} onLimit={setSize} />
            )
          }
          error={isError}
          errorDetail={isError ? apiError(error) : undefined}
          onRetry={() => reload()}
          rowKey={(s) => s.id}
          selectable
          selected={picked}
          onToggle={toggle}
          onToggleAll={toggleAll}
          cols={[
            { h: "ID", f: (s) => <Copyable text={s.id} label={`snapshot ID ${s.id}`} />, mono: true },
            { h: "Name", f: (s) => s.name, mono: true, sortKey: (s) => s.name },
            { h: "Volume", f: (s) => s.volume_id, mono: true, sortKey: (s) => s.volume_id },
            { h: "State", f: (s) => <Badge kind={stateKind(s.state)} dot>{s.state}</Badge>, sortKey: (s) => s.state },
            { h: "Protected", f: (s) => (s.protected ? "yes" : "no") },
            {
              h: "Created",
              f: (s) => <span className="sn-dim">{timeAgo(s.created_at)}</span>,
              sortKey: (s) => s.created_at || "",
            },
          ]}
          actions={(s) => (
            <>
              <Button size="sm" onClick={() => setModal({ s, kind: "clone" })}>
                Clone
              </Button>
              <Button size="sm" onClick={() => setModal({ s, kind: "restore" })}>
                Restore
              </Button>
              <Button
                size="sm"
                variant="danger"
                onClick={() =>
                  del(`snapshot ${s.name}`, () => deleteSnapshots([s]))
                }
              >
                Delete
              </Button>
            </>
          )}
        />
      )}
      {creating && (
        <FormModal
          open
          onClose={() => setCreating(false)}
          title="New snapshot"
          submitLabel="Snapshot"
          fields={[
            {
              name: "volume",
              label: "Volume",
              options: snapshottable.map((v) => ({ value: v.id, label: v.pvc_name ? `${v.name} (${v.pvc_name})` : v.name })),
            },
            {
              name: "name",
              label: "Snapshot name (optional)",
              optional: true,
              pattern: /^[a-zA-Z0-9_.-]+$/,
              hint: "Letters, digits, dot, dash, underscore only. Leave blank to auto-generate.",
            },
          ]}
          onSubmit={(v) =>
            submitJob("post", `/volumes/${v.volume}/snapshots`, { name: v.name || undefined }, "snapshot", refetch)
          }
        />
      )}
      {modal && (
        <FormModal
          open
          onClose={() => setModal(null)}
          title={`${modal.kind === "clone" ? "Clone" : "Restore"} ${modal.s.name}`}
          submitLabel={modal.kind === "clone" ? "Clone" : "Restore"}
          fields={copyFields}
          onSubmit={(v) =>
            submitJob(
              "post",
              `/snapshots/${modal.s.id}/${modal.kind}`,
              // No namespace means the source volume's: the gateway refuses any other for a claim.
              { name: v.name, namespace: v.namespace || undefined },
              modal.kind,
              refetch,
            )
          }
        />
      )}
    </ListPage>
  );
}
