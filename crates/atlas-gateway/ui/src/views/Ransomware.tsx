// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { useState } from "react";
import { apiError, http, submit, toast } from "../api/client";
import { useInvalidate, useSnapshots, useVolumes } from "../api/hooks";
import type { StorageSnapshot, StorageVolume } from "../api/types";
import { ROLE_ADMIN } from "../lib/auth";
import { navCrumbs } from "../nav/routes";
import { useUi } from "../store/ui";
import { Badge, Button, FormModal, type FormField } from "../ui/kit";
import { Table } from "../ui/Table";
import { ListPage } from "../ui/templates/ListPage";

type Assessment = {
  workload: string;
  verdict: "insufficient_data" | "normal" | "suspicious" | "likely_ransomware";
  risk_score: number;
  signals: { name: string; score: number; detail: string }[];
  recommended_actions: string[];
};

type Action =
  | { kind: "protect"; v: StorageVolume }
  | { kind: "lock" | "propose" | "confirm"; s: StorageSnapshot };

type Form = {
  title: string;
  submitLabel: string;
  fields: FormField[];
  run: (v: Record<string, string>) => Promise<void>;
};

const VERDICT = { insufficient_data: "neutral", normal: "success", suspicious: "warning", likely_ransomware: "danger" } as const;

const HOUR = 3600;
const DAY = 24 * HOUR;

/** Activity history and retention locks exist only on atlas-native. */
const isNative = (volumeId: string) => volumeId.startsWith("vol_native_");

function lockState(until?: number | null): string {
  if (!until) return "—";
  const date = new Date(until * 1000).toISOString().slice(0, 16).replace("T", " ");
  return until * 1000 > Date.now() ? `locked until ${date} UTC` : `expired ${date} UTC`;
}

export default function Ransomware() {
  const { data: volumes, isError: volumesErr, refetch: reloadVolumes } = useVolumes();
  const { data: snapshots, isError: snapshotsErr, refetch: reloadSnapshots } = useSnapshots();
  // Assessing needs an operator (the route's minimum); locking and unlocking need an admin.
  const isAdmin = useUi((s) => s.roleLevel >= ROLE_ADMIN);
  const inv = useInvalidate();
  const refresh = () => inv("snapshots");
  const [result, setResult] = useState<Assessment | null>(null);
  const [assessing, setAssessing] = useState<string | null>(null);
  const [action, setAction] = useState<Action | null>(null);
  const [proposal, setProposal] = useState<{ snapshot: string; id: string } | null>(null);
  const fsVolumes = volumes?.filter((v) => v.kind === "filesystem" && isNative(v.id));
  const nativeSnapshots = snapshots?.filter((s) => isNative(s.volume_id));

  const assess = async (id: string) => {
    setAssessing(id);
    setResult(null);
    try {
      const r = await http.get<Assessment>(`/volumes/${encodeURIComponent(id)}/ransomware`);
      setResult(r.data);
    } catch (e) {
      toast(apiError(e), "err");
    } finally {
      setAssessing(null);
    }
  };

  const form = (a: Action): Form => {
    if (a.kind === "protect")
      return {
        title: `Protect ${a.v.name}`,
        submitLabel: "Take locked snapshot",
        fields: [
          {
            name: "secs",
            label: "Keep locked for (it cannot be deleted before this ends)",
            value: String(DAY),
            options: [
              { value: String(HOUR), label: "1 hour" },
              { value: String(DAY), label: "24 hours" },
              { value: String(3 * DAY), label: "3 days" },
              { value: String(7 * DAY), label: "7 days" },
            ],
          },
        ],
        run: async (v) => {
          await submit("post", `/volumes/${encodeURIComponent(a.v.id)}/ransomware/protect`, { retain_secs: Number(v.secs) }, "protect", refresh);
        },
      };
    const path = `/snapshots/${encodeURIComponent(a.s.id)}`;
    if (a.kind === "lock")
      return {
        title: `Lock ${a.s.name}`,
        submitLabel: "Lock snapshot",
        fields: [
          {
            name: "secs",
            label: "Keep locked for (it cannot be deleted before this ends)",
            value: String(7 * DAY),
            options: [1, 7, 30, 90, 365].map((d) => ({ value: String(d * DAY), label: d === 1 ? "1 day" : `${d} days` })),
          },
        ],
        run: async (v) => {
          await submit("post", `${path}/lock`, { retain_secs: Number(v.secs) }, "lock snapshot", refresh);
        },
      };
    if (a.kind === "propose")
      return {
        title: `Request unlock of ${a.s.name}`,
        submitLabel: "Request unlock",
        fields: [{ name: "reason", label: "Reason", hint: "A different admin must confirm before anything is unlocked." }],
        run: async (v) => {
          const data = await submit("post", `${path}/unlock/propose`, { reason: v.reason.trim() }, "unlock request", refresh);
          setProposal({ snapshot: a.s.id, id: (data as { proposal_id: string }).proposal_id });
        },
      };
    return {
      title: `Confirm unlock of ${a.s.name}`,
      submitLabel: "Unlock snapshot",
      fields: [
        {
          name: "proposal_id",
          label: "Proposal ID",
          value: proposal?.snapshot === a.s.id ? proposal.id : "",
          hint: "From the admin who requested the unlock. You cannot confirm your own request. Once unlocked, the snapshot can be deleted.",
        },
      ],
      run: async (v) => {
        await submit("post", `${path}/unlock/confirm`, { proposal_id: v.proposal_id.trim() }, "unlock snapshot", refresh);
        setProposal(null);
      },
    };
  };
  const open = action ? form(action) : null;

  return (
    <ListPage
      className="at-stack"
      crumbs={navCrumbs("ransomware")}
      eyebrow={null}
      title="Ransomware protection"
      state="Assess native filesystem activity and retention-lock (WORM) snapshots."
    >
      <Table
        soundings
        panelTitle="Filesystem volumes"
        rows={fsVolumes}
        error={volumesErr}
        onRetry={() => void reloadVolumes()}
        rowKey={(v) => v.id}
        empty="No atlas-native filesystem volumes."
        cols={[
          { h: "Name", f: (v) => v.name, mono: true },
          { h: "ID", f: (v) => v.id, mono: true },
        ]}
        actions={(v) => (
          <>
            <Button size="sm" loading={assessing === v.id} aria-label={`Assess ${v.name}`} onClick={() => void assess(v.id)}>
              Assess
            </Button>
            {isAdmin && (
              <Button size="sm" aria-label={`Protect ${v.name}`} onClick={() => setAction({ kind: "protect", v })}>
                Protect
              </Button>
            )}
          </>
        )}
      />

      {result && (
        <div className="at-panel">
          <div className="at-panel-bar">
            <h2 className="at-caption">Assessment of {result.workload}</h2>
          </div>
          <div className="at-list-row">
            <Badge kind={VERDICT[result.verdict] ?? "neutral"}>{result.verdict.replace(/_/g, " ")}</Badge>
            <span className="mono">risk {result.risk_score.toFixed(2)}</span>
          </div>
          {result.signals.map((s) => (
            <div key={s.name} className="at-list-row">
              {s.detail}
            </div>
          ))}
          {result.recommended_actions.map((a) => (
            <div key={a} className="at-list-row">
              {a}
            </div>
          ))}
        </div>
      )}

      {proposal && (
        <div className="at-panel">
          <div className="at-list-row" role="status">
            Unlock of {proposal.snapshot} requested. Give another admin this proposal ID:{" "}
            <code className="mono">{proposal.id}</code>
          </div>
        </div>
      )}

      <Table
        soundings
        panelTitle="Snapshot locks"
        rows={nativeSnapshots}
        error={snapshotsErr}
        onRetry={() => void reloadSnapshots()}
        rowKey={(s) => s.id}
        empty="No atlas-native snapshots."
        cols={[
          { h: "Name", f: (s) => s.name, mono: true },
          { h: "Volume", f: (s) => s.volume_id, mono: true },
          { h: "Lock", f: (s) => lockState(s.locked_until) },
        ]}
        actions={
          isAdmin
            ? (s) => (
                <>
                  <Button size="sm" aria-label={`Lock ${s.name}`} onClick={() => setAction({ kind: "lock", s })}>
                    Lock
                  </Button>
                  <Button size="sm" aria-label={`Request unlock of ${s.name}`} onClick={() => setAction({ kind: "propose", s })}>
                    Request unlock
                  </Button>
                  <Button size="sm" variant="danger" aria-label={`Confirm unlock of ${s.name}`} onClick={() => setAction({ kind: "confirm", s })}>
                    Confirm unlock
                  </Button>
                </>
              )
            : undefined
        }
      />

      {open && (
        <FormModal
          open
          danger={action?.kind !== "propose"}
          onClose={() => setAction(null)}
          title={open.title}
          submitLabel={open.submitLabel}
          fields={open.fields}
          onSubmit={open.run}
        />
      )}
    </ListPage>
  );
}
