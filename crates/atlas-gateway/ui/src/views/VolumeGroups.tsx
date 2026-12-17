// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { useState } from "react";
import { Plus } from "lucide-react";
import { apiError, submit } from "../api/client";
import { useInvalidate, useVolumeGroup, useVolumeGroups, useVolumes } from "../api/hooks";
import type { VolumeGroup } from "../api/hooks";
import { Button, Copyable, FormModal, Modal, SlideOver } from "../ui/kit";
import { ListPage } from "../ui/templates/ListPage";
import { navCrumbs } from "../nav/routes";
import { confirmThen, del } from "../ui/confirm";
import { Table } from "../ui/Table";
import { timeAgo } from "../lib/format";
import { EmptyState } from "../graphics";
import { useUi } from "../store/ui";
import { ROLE_ADMIN } from "../lib/auth";
import "./VolumeGroups.css";

const NAME = /^[A-Za-z0-9_-][A-Za-z0-9._-]{0,63}$/;

/** Consistency groups: one crash-consistent snapshot across several RBD images. */
export default function VolumeGroups() {
  const { data, isError, error, refetch } = useVolumeGroups();
  const inv = useInvalidate();
  const admin = useUi((s) => s.roleLevel >= ROLE_ADMIN);
  const [create, setCreate] = useState(false);
  const [open, setOpen] = useState<VolumeGroup | null>(null);
  const n = data?.length || 0;
  const reload = () => {
    inv("volume-groups");
    inv("volume-group");
  };
  return (
    <ListPage
      crumbs={navCrumbs("volume-groups")}
      eyebrow={null}
      title="Consistency groups"
      state={
        !data
          ? isError
            ? "Couldn't load consistency groups."
            : "Loading consistency groups…"
          : n
            ? `${n} group${n === 1 ? "" : "s"}. A group snapshot captures every member image at the same moment.`
            : "No consistency groups yet. Group the images of one application to snapshot them together."
      }
      actions={
        admin ? (
          <button type="button" className="at-btn primary" onClick={() => setCreate(true)}>
            <Plus size={14} aria-hidden /> Group
          </button>
        ) : undefined
      }
    >
      {data && !data.length ? (
        <div className="at-panel">
          <EmptyState art="snapshot" title="No consistency groups yet" description="Snapshots of a group are taken together, so a database and its log volume stay in step.">
            {admin && (
              <button type="button" className="at-btn primary" onClick={() => setCreate(true)}>
                <Plus size={14} aria-hidden /> Create group
              </button>
            )}
          </EmptyState>
        </div>
      ) : (
        <Table
          soundings
          panelTitle="All groups"
          rows={data}
          error={isError}
          errorDetail={isError ? apiError(error) : undefined}
          onRetry={() => refetch()}
          rowKey={(g) => g.id}
          cols={[
            { h: "Name", f: (g) => <Copyable text={g.name} label={`group name ${g.name}`} />, mono: true },
            { h: "Pool", f: (g) => g.pool, mono: true },
            { h: "Images", f: (g) => g.members },
            { h: "Snapshots", f: (g) => g.snapshots },
            { h: "Created", f: (g) => <span className="vg-dim">{timeAgo(g.created_at)}</span> },
          ]}
          actions={(g) => (
            <>
              <Button size="sm" onClick={() => setOpen(g)}>Open</Button>
              {admin && (
                <Button size="sm" variant="danger" onClick={() => del(`group ${g.name}`, () => submit("delete", `/volume-groups/${g.id}`, null, "delete group", reload))}>Delete</Button>
              )}
            </>
          )}
        />
      )}
      {create && <CreateGroup onClose={() => setCreate(false)} onDone={reload} />}
      <GroupDrawer group={open} admin={admin} onClose={() => setOpen(null)} onChange={reload} />
    </ListPage>
  );
}

function CreateGroup({ onClose, onDone }: { onClose: () => void; onDone: () => void }) {
  const { data: vols } = useVolumes();
  const rbd = (vols || []).filter((v) => v.backend_native_id?.startsWith("rbd:"));
  const [name, setName] = useState("");
  const [picked, setPicked] = useState<string[]>([]);
  const [busy, setBusy] = useState(false);
  const ok = NAME.test(name) && picked.length > 0 && !busy;
  const toggle = (id: string) => setPicked((p) => (p.includes(id) ? p.filter((x) => x !== id) : [...p, id]));
  return (
    <Modal
      open
      onClose={onClose}
      title="Create consistency group"
      footer={
        <>
          <Button onClick={onClose}>Cancel</Button>
          <Button
            variant="primary"
            disabled={!ok}
            onClick={async () => {
              setBusy(true);
              try {
                await submit("post", "/volume-groups", { name, volume_ids: picked }, "create group", onDone);
                onClose();
              } catch {
                setBusy(false);
              }
            }}
          >
            Create
          </Button>
        </>
      }
    >
      <div className="at-stack">
        <label className="vg-field">
          <span>Name</span>
          <input className="field" value={name} placeholder="billing-db" onChange={(e) => setName(e.target.value)} />
          {name && !NAME.test(name) && <span className="vg-bad">Letters, digits, dot, dash and underscore; up to 64 characters.</span>}
        </label>
        <fieldset className="vg-pick">
          <legend>Images (RBD volumes)</legend>
          {rbd.length === 0 && <p className="vg-dim">No RBD volumes to group.</p>}
          {rbd.map((v) => (
            <label key={v.id} className="vg-row">
              <input type="checkbox" checked={picked.includes(v.id)} onChange={() => toggle(v.id)} />
              <span className="mono">{v.name || v.id}</span>
              <span className="vg-dim mono">{v.backend_native_id}</span>
            </label>
          ))}
        </fieldset>
      </div>
    </Modal>
  );
}

function GroupDrawer({ group, admin, onClose, onChange }: { group: VolumeGroup | null; admin: boolean; onClose: () => void; onChange: () => void }) {
  const id = group?.id || "";
  const { data } = useVolumeGroup(id);
  const { data: vols } = useVolumes();
  const [snap, setSnap] = useState(false);
  const [pick, setPick] = useState("");
  const [adding, setAdding] = useState(false);
  if (!group) return null;
  const memberIds = new Set((data?.members || []).map((m) => m.volume_id));
  // Offer direct-RBD volumes not already here; the server still refuses ones that sit in another group.
  const eligible = (vols || []).filter((v) => v.backend_native_id?.startsWith("rbd:") && !memberIds.has(v.id));
  const hasSnaps = (data?.snapshots.length || 0) > 0;
  const lastMember = (data?.members.length || 0) <= 1;
  const addMember = async () => {
    if (!pick) return;
    setAdding(true);
    try {
      await submit("post", `/volume-groups/${id}/members`, { volume_id: pick }, "add member", onChange);
      setPick("");
    } catch {
      /* submit already toasted the server's reason; keep the pick so the user can retry */
    } finally {
      setAdding(false);
    }
  };
  return (
    <SlideOver open onClose={onClose} title={<span className="mono">{group.name}</span>} width={560}>
      <div className="at-stack">
        <Table
          soundings
          panelTitle="Member images"
          rows={data?.members}
          rowKey={(m) => m.volume_id}
          empty="No members."
          cols={[
            { h: "Image", f: (m) => m.rbd, mono: true },
            { h: "Volume", f: (m) => m.volume_id, mono: true },
          ]}
          actions={(m) =>
            admin ? (
              <Button
                size="sm"
                variant="danger"
                disabled={hasSnaps || lastMember}
                title={hasSnaps ? "Delete the group's snapshots first" : lastMember ? "A group keeps at least one member; delete the group instead" : undefined}
                onClick={() =>
                  confirmThen(
                    { title: `Remove ${m.rbd} from ${group.name}?`, message: "The image leaves the group and is no longer in its snapshots. The volume itself is kept.", confirmLabel: "Remove", danger: true },
                    () => submit("delete", `/volume-groups/${id}/members/${m.volume_id}`, null, "remove member", onChange),
                  )
                }
              >
                Remove
              </Button>
            ) : undefined
          }
        />
        {admin && (
          <div className="vg-row">
            <select className="field" aria-label="Volume to add" value={pick} disabled={hasSnaps} onChange={(e) => setPick(e.target.value)}>
              <option value="">Add an image…</option>
              {eligible.map((v) => (
                <option key={v.id} value={v.id}>
                  {v.name || v.id} ({v.backend_native_id})
                </option>
              ))}
            </select>
            <Button disabled={!pick || adding || hasSnaps} onClick={addMember}>Add member</Button>
          </div>
        )}
        {admin && hasSnaps && <p className="vg-dim">Members can't change while the group has snapshots. Delete them first.</p>}
        <Table
          soundings
          panelTitle="Group snapshots"
          rows={data?.snapshots}
          rowKey={(s) => s.id}
          empty="No group snapshots yet."
          cols={[
            { h: "Name", f: (s) => s.name, mono: true },
            { h: "Taken", f: (s) => <span className="vg-dim">{timeAgo(s.created_at)}</span> },
          ]}
          actions={(s) =>
            admin ? (
              <>
                <Button
                  size="sm"
                  variant="danger"
                  onClick={() =>
                    confirmThen(
                      { title: `Roll back to ${s.name}?`, message: "Destructive: every member image goes back to this snapshot. The volumes must not be in use.", confirmLabel: "Roll back", danger: true },
                      () => submit("post", `/volume-groups/${id}/snapshots/${s.name}/rollback`, { confirm: true }, `rollback to ${s.name}`, onChange),
                    )
                  }
                >
                  Roll back
                </Button>
                <Button size="sm" variant="danger" onClick={() => del(`snapshot ${s.name}`, () => submit("delete", `/volume-groups/${id}/snapshots/${s.name}`, null, "delete group snapshot", onChange))}>Delete</Button>
              </>
            ) : undefined
          }
        />
        {admin && (
          <div>
            <Button variant="primary" onClick={() => setSnap(true)}>Snapshot group</Button>
          </div>
        )}
      </div>
      {snap && (
        <FormModal open onClose={() => setSnap(false)} title={`Snapshot ${group.name}`} submitLabel="Snapshot"
          fields={[{ name: "name", label: "Snapshot name", pattern: /^[A-Za-z0-9_.-]+$/, hint: "Letters, digits, dot, dash and underscore." }]}
          onSubmit={(v) => submit("post", `/volume-groups/${id}/snapshots`, { name: v.name }, "group snapshot", onChange)} />
      )}
    </SlideOver>
  );
}
