// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { useState } from "react";
import { Plus } from "lucide-react";
import { apiError, submit } from "../api/client";
import { useGroupSnapshot, useGroupSnapshotClasses, useGroupSnapshotSchedules, useGroupSnapshots, useInvalidate } from "../api/hooks";
import type { GroupSnapshot, GroupSnapshotClass } from "../api/hooks";
import { Badge, Button, FormModal, Modal, SlideOver } from "../ui/kit";
import type { FormField } from "../ui/kit";
import { ListPage } from "../ui/templates/ListPage";
import { navCrumbs } from "../nav/routes";
import { del } from "../ui/confirm";
import { Table } from "../ui/Table";
import { timeAgo } from "../lib/format";
import { parseSelector } from "../lib/selector";
import { useUi } from "../store/ui";
import { ROLE_ADMIN } from "../lib/auth";
import "./GroupSnapshots.css";

const PATH = "/kubernetes/volume-group-snapshots";
const SCHEDULES = "/kubernetes/volume-group-snapshot-schedules";
const DEFAULT_CLASS = "zyvor-rbd-groupsnapclass";
const K8S_NAME = /^[a-z0-9]([a-z0-9.-]*[a-z0-9])?$/;
const SCHEDULE_NAME = /^[a-z0-9]([a-z0-9.-]{0,38}[a-z0-9])?$/;
const SELECTOR = /^\s*[^=,\s]+=[^=,\s]*(\s*,\s*[^=,\s]+=[^=,\s]*)*\s*$/;

const selectorText = (labels: Record<string, string>) =>
  Object.entries(labels).map(([k, v]) => `${k}=${v}`).join(", ") || "—";

const state = (g: { ready: boolean | null; error?: string | null }) =>
  g.error ? <Badge kind="danger" title={g.error}>error</Badge>
  : g.ready ? <Badge kind="success">ready</Badge>
  : <Badge kind="warning">pending</Badge>;

function targetFields(classes: GroupSnapshotClass[], namePattern: RegExp, nameLabel: string): FormField[] {
  const ordered = [...classes].sort((a, b) => Number(b.name === DEFAULT_CLASS) - Number(a.name === DEFAULT_CLASS));
  return [
    { name: "namespace", label: "Namespace", pattern: K8S_NAME },
    { name: "name", label: nameLabel, pattern: namePattern, hint: "Lower-case letters, digits, dot and dash." },
    { name: "selector", label: "PVC label selector", pattern: SELECTOR, placeholder: "app=db", hint: "Every PVC carrying all of these labels, 1 to 64 of them." },
    { name: "class", label: "Snapshot class", options: ordered.map((c) => ({ value: c.name, label: c.name })) },
  ];
}

/** Why group snapshots can't be taken here, if they can't. */
function unavailable(error: unknown, classes: GroupSnapshotClass[] | undefined): string | null {
  if (error) {
    const message = apiError(error);
    if (/CRDs .*not installed/i.test(message)) {
      return "This cluster doesn't have the VolumeGroupSnapshot CRDs (groupsnapshot.storage.k8s.io/v1), so group snapshots can't be taken. Install the snapshot CRDs and controller (external-snapshotter 8.7 or later); see docs/SNAPSHOTS.md.";
    }
    return message;
  }
  if (classes && !classes.length) {
    return "This cluster has no VolumeGroupSnapshotClass, so group snapshots can't be taken. Create one for your CSI driver (Atlas installs zyvor-rbd-groupsnapclass where it can); see docs/SNAPSHOTS.md.";
  }
  return null;
}

/** Kubernetes VolumeGroupSnapshots: one snapshot of every PVC a label selector matches. */
export default function GroupSnapshots() {
  const [namespace, setNamespace] = useState("");
  const filter = K8S_NAME.test(namespace) ? namespace : "";
  const classes = useGroupSnapshotClasses();
  const { data, isError, error, refetch } = useGroupSnapshots(filter);
  const schedules = useGroupSnapshotSchedules();
  const inv = useInvalidate();
  const admin = useUi((s) => s.roleLevel >= ROLE_ADMIN);
  const [create, setCreate] = useState<"snapshot" | "schedule" | null>(null);
  const [open, setOpen] = useState<GroupSnapshot | null>(null);
  const [doomed, setDoomed] = useState<GroupSnapshot | null>(null);
  const notice = unavailable(classes.error, classes.data);
  const ready = !!classes.data?.length;
  const n = data?.length || 0;
  const reload = () => inv("vgs", "vgs-one");

  return (
    <ListPage
      crumbs={navCrumbs("group-snapshots")}
      eyebrow={null}
      title="Volume group snapshots"
      className="at-stack"
      state={
        !data
          ? isError
            ? "Couldn't load group snapshots."
            : "Loading group snapshots…"
          : n
            ? `${n} group snapshot${n === 1 ? "" : "s"}. Each captures the selected volumes together, crash consistent.`
            : "No group snapshots yet. Select the PVCs of one application by label to snapshot them together."
      }
      actions={
        <>
          <button type="button" className="at-btn primary" disabled={!ready} onClick={() => setCreate("snapshot")}>
            <Plus size={14} aria-hidden /> Group snapshot
          </button>
          <button type="button" className="at-btn" disabled={!ready} onClick={() => setCreate("schedule")}>
            <Plus size={14} aria-hidden /> Schedule
          </button>
        </>
      }
    >
      {notice && <div className="gs-notice" role="alert">{notice}</div>}
      <input
        className="field gs-filter"
        aria-label="Namespace filter"
        placeholder="All namespaces"
        value={namespace}
        onChange={(e) => setNamespace(e.target.value.trim())}
      />
      <Table
        soundings
        panelTitle="Group snapshots"
        rows={data}
        error={isError}
        errorDetail={isError ? apiError(error) : undefined}
        onRetry={() => refetch()}
        rowKey={(g) => `${g.namespace}/${g.name}`}
        empty="No group snapshots."
        cols={[
          { h: "Name", f: (g) => g.name, mono: true },
          { h: "Namespace", f: (g) => g.namespace, mono: true },
          { h: "Selector", f: (g) => selectorText(g.match_labels), mono: true },
          { h: "State", f: (g) => state(g) },
          { h: "Made by", f: (g) => (g.schedule_id ? "schedule" : g.managed_by_atlas ? "Atlas" : "outside Atlas") },
          { h: "Taken", f: (g) => <span className="gs-dim">{timeAgo(g.created_at ?? g.requested_at)}</span> },
        ]}
        actions={(g) => (
          <>
            <Button size="sm" onClick={() => setOpen(g)}>Members</Button>
            {admin && g.managed_by_atlas && (
              <Button size="sm" variant="danger" onClick={() => setDoomed(g)}>Delete</Button>
            )}
          </>
        )}
      />
      <Table
        soundings
        panelTitle="Schedules"
        rows={schedules.data}
        error={schedules.isError}
        errorDetail={schedules.isError ? apiError(schedules.error) : undefined}
        onRetry={() => schedules.refetch()}
        rowKey={(s) => s.id}
        empty="No group snapshot schedules."
        cols={[
          { h: "Name", f: (s) => s.name, mono: true },
          { h: "Namespace", f: (s) => s.namespace, mono: true },
          { h: "Selector", f: (s) => selectorText(s.match_labels), mono: true },
          { h: "Every", f: (s) => `${s.interval_secs}s` },
          { h: "Keep", f: (s) => (s.keep ? s.keep : "all") },
          { h: "Next run", f: (s) => <span className="gs-dim">{timeAgo(s.next_run_at)}</span> },
        ]}
        actions={(s) => (
          <Button
            size="sm"
            variant="danger"
            onClick={() => del(`schedule ${s.name}`, () => submit("delete", `${SCHEDULES}/${s.id}`, null, "delete schedule", () => inv("vgs-schedules")))}
          >
            Delete
          </Button>
        )}
      />

      <FormModal
        open={create === "snapshot"}
        onClose={() => setCreate(null)}
        title="Create group snapshot"
        submitLabel="Create snapshot"
        fields={targetFields(classes.data || [], K8S_NAME, "Name")}
        onSubmit={(v) => submit("post", PATH, { namespace: v.namespace, name: v.name, match_labels: parseSelector(v.selector), class: v.class }, "group snapshot", reload)}
      />
      <FormModal
        open={create === "schedule"}
        onClose={() => setCreate(null)}
        title="Schedule group snapshots"
        submitLabel="Create schedule"
        fields={[
          ...targetFields(classes.data || [], SCHEDULE_NAME, "Name prefix"),
          { name: "interval_secs", label: "Interval (seconds)", type: "number", value: "86400", min: 60 },
          { name: "keep", label: "Keep", type: "number", value: "7", min: 0, hint: "Ready snapshots of this schedule to retain; 0 keeps all. Others are never deleted." },
        ]}
        onSubmit={(v) => submit("post", SCHEDULES, {
          namespace: v.namespace, name: v.name, match_labels: parseSelector(v.selector), class: v.class,
          interval_secs: +v.interval_secs, keep: +v.keep,
        }, "schedule", () => inv("vgs-schedules"))}
      />
      {open && <Members group={open} onClose={() => setOpen(null)} />}
      {doomed && <DeleteDialog group={doomed} onClose={() => setDoomed(null)} onDone={reload} />}
    </ListPage>
  );
}

function Members({ group, onClose }: { group: GroupSnapshot; onClose: () => void }) {
  const { data, isError, error, refetch } = useGroupSnapshot(group.namespace, group.name);
  return (
    <SlideOver open onClose={onClose} title={<span className="mono">{group.namespace}/{group.name}</span>} width={560}>
      <div className="at-stack">
        {data?.group_snapshot.error && <p className="gs-bad">{data.group_snapshot.error}</p>}
        <Table
          soundings
          panelTitle="Member snapshots"
          rows={data?.members}
          error={isError}
          errorDetail={isError ? apiError(error) : undefined}
          onRetry={() => refetch()}
          rowKey={(m) => m.snapshot}
          empty="No member snapshots yet."
          cols={[
            { h: "VolumeSnapshot", f: (m) => m.snapshot, mono: true },
            { h: "PVC", f: (m) => m.pvc, mono: true },
            { h: "Size", f: (m) => m.restore_size },
            { h: "State", f: (m) => state(m) },
          ]}
        />
        <p className="gs-dim">Restore a member like any VolumeSnapshot: create a PVC whose dataSource names it.</p>
      </div>
    </SlideOver>
  );
}

function DeleteDialog({ group, onClose, onDone }: { group: GroupSnapshot; onClose: () => void; onDone: () => void }) {
  const [typed, setTyped] = useState("");
  const [busy, setBusy] = useState(false);
  return (
    <Modal
      open
      onClose={onClose}
      title={`Delete ${group.name}?`}
      footer={
        <>
          <Button onClick={onClose}>Cancel</Button>
          <Button
            variant="danger"
            disabled={typed !== group.name || busy}
            onClick={async () => {
              setBusy(true);
              try {
                await submit("delete", `${PATH}/${group.namespace}/${group.name}`, null, "delete group snapshot", onDone);
                onClose();
              } catch {
                setBusy(false);
              }
            }}
          >
            Delete
          </Button>
        </>
      }
    >
      <div className="at-stack">
        <p>This removes the group snapshot and, under a Delete deletion policy, its member snapshots. It cannot be undone.</p>
        <label>
          <span>Type "{group.name}" to confirm</span>
          <input className="field" value={typed} onChange={(e) => setTyped(e.target.value)} />
        </label>
      </div>
    </Modal>
  );
}
