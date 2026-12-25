// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
// Guided replacement of a failed disk (docs/OSD_REPLACEMENT.md). The gateway decides whether a step
// may run; this page shows the target, the instructions and takes the typed confirmation.
import { useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { apiError, http, toast } from "../api/client";
import { Badge, Button } from "../ui/kit";
import { DashboardHero } from "../ui/templates/DashboardHero";
import { navCrumbs } from "../nav/routes";

export interface OsdPlan {
  osd_id: number;
  host: string;
  devices: string[];
  device_ids: string[];
  up: boolean;
  ok_to_stop: boolean;
  confirm_phrase: string;
}

export interface OsdReplacementRecord {
  id: string;
  osd_id: number;
  host: string;
  devices: string[];
  device_ids: string[];
  stage: string;
  active: boolean;
  next?: { step: string; kind: string; summary: string; commands: string[]; confirm_phrase: string | null };
  check?: { ready: boolean; reason?: string };
}

const get = async <T,>(path: string) => (await http.get<T>(path)).data;

function Target({ r }: { r: { osd_id: number; host: string; devices: string[]; device_ids: string[] } }) {
  return (
    <div className="at-list-row">
      <span className="mono">
        osd.{r.osd_id} · host {r.host} · device {r.devices.join(", ")}
        {r.device_ids.length ? ` · ${r.device_ids.join(", ")}` : ""}
      </span>
    </div>
  );
}

export default function OsdReplacement() {
  const qc = useQueryClient();
  const [osd, setOsd] = useState("");
  const [plan, setPlan] = useState<OsdPlan | null>(null);
  const [typed, setTyped] = useState("");
  const [abortText, setAbortText] = useState("");
  const [busy, setBusy] = useState(false);

  const list = useQuery({
    queryKey: ["osd-replacements"],
    queryFn: () => get<OsdReplacementRecord[]>("/osd-replacements"),
  });
  const running = list.data?.find((r) => r.active);
  const detail = useQuery({
    queryKey: ["osd-replacements", running?.id],
    queryFn: () => get<OsdReplacementRecord>(`/osd-replacements/${running?.id}`),
    enabled: !!running,
    refetchInterval: 8000,
  });
  const current = running ? detail.data : undefined;
  const next = current?.next;

  async function act(run: () => Promise<unknown>) {
    setBusy(true);
    try {
      await run();
      setTyped("");
    } catch (e) {
      toast(apiError(e), "err");
    } finally {
      setBusy(false);
      await qc.invalidateQueries({ queryKey: ["osd-replacements"] });
    }
  }

  return (
    <DashboardHero
      className="at-stack"
      crumbs={navCrumbs("osd-replacement")}
      eyebrow={null}
      title="Replace a disk"
      state="Guided replacement of one failed disk on a host-based Rook cluster. Atlas never wipes a device."
    >
      {list.error ? <div className="at-panel"><div className="at-list-row at-warn">{apiError(list.error)}</div></div> : null}

      {list.data && !running && (
        <div className="at-panel">
          <div className="at-panel-bar">
            <h2 className="at-caption">Start a replacement</h2>
          </div>
          <form
            className="at-list-row"
            onSubmit={(e) => {
              e.preventDefault();
              setPlan(null);
              void act(async () => setPlan(await get<OsdPlan>(`/osd-replacements/plan?osd_id=${Number(osd)}`)));
            }}
          >
            <input className="at-input" aria-label="OSD id" inputMode="numeric" placeholder="OSD id" value={osd} onChange={(e) => { setOsd(e.target.value); setPlan(null); }} />
            <Button type="submit" disabled={busy || !/^\d+$/.test(osd)}>Show target</Button>
          </form>
          {plan && (
            <>
              <Target r={plan} />
              <div className="at-list-row">
                <Badge kind={plan.up ? "success" : "warning"} dot>{plan.up ? "up" : "down"}</Badge>
                <Badge kind={plan.ok_to_stop ? "success" : "warning"} dot>{plan.ok_to_stop ? "ok to stop" : "not ok to stop"}</Badge>
              </div>
              <div className="at-list-row">
                <label>
                  Type <span className="mono">{plan.confirm_phrase}</span>
                  <input className="at-input" aria-label="Confirmation" value={typed} onChange={(e) => setTyped(e.target.value)} />
                </label>
                <Button
                  variant="danger"
                  disabled={busy || typed !== plan.confirm_phrase}
                  onClick={() => void act(async () => {
                    await http.post("/osd-replacements", { osd_id: plan.osd_id, confirm: typed });
                    setPlan(null);
                  })}
                >
                  Start replacement
                </Button>
              </div>
            </>
          )}
        </div>
      )}

      {current && next && (
        <div className="at-panel">
          <div className="at-panel-bar">
            <h2 className="at-caption">Step: {next.step.replace("_", " ")}</h2>
            <span className="grow" />
            <Badge kind={current.check?.ready ? "success" : "warning"} dot>{current.check?.ready ? "safe to continue" : "waiting"}</Badge>
          </div>
          <Target r={current} />
          <div className="at-list-row">{next.summary}</div>
          {next.commands.map((c) => (
            <div key={c} className="at-list-row"><code className="mono">{c}</code></div>
          ))}
          {current.check?.reason && <div className="at-list-row at-warn">{current.check.reason}</div>}
          <div className="at-list-row">
            {next.confirm_phrase && (
              <label>
                Type <span className="mono">{next.confirm_phrase}</span>
                <input className="at-input" aria-label="Confirmation" value={typed} onChange={(e) => setTyped(e.target.value)} />
              </label>
            )}
            <Button
              variant={next.kind === "destructive" ? "danger" : "primary"}
              disabled={busy || !current.check?.ready || (!!next.confirm_phrase && typed !== next.confirm_phrase)}
              onClick={() => void act(() => http.post(`/osd-replacements/${current.id}/advance`, { step: next.step, confirm: typed }))}
            >
              Continue
            </Button>
          </div>
          <div className="at-list-row">
            <label>
              To abort (undoes nothing) type <span className="mono">abort osd.{current.osd_id}</span>
              <input className="at-input" aria-label="Abort confirmation" value={abortText} onChange={(e) => setAbortText(e.target.value)} />
            </label>
            <Button
              variant="secondary"
              disabled={busy || abortText !== `abort osd.${current.osd_id}`}
              onClick={() => void act(async () => {
                const r = await http.post<{ left_to_do: string }>(`/osd-replacements/${current.id}/abort`, { confirm: abortText });
                setAbortText("");
                toast(r.data.left_to_do, "info");
              })}
            >
              Abort
            </Button>
          </div>
        </div>
      )}
    </DashboardHero>
  );
}
