// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
// KV-cache locations of one bucket: usage, the engine's hit rate, and cleanup (previewed first).
import { useCallback, useEffect, useState } from "react";
import { apiError, http, toast } from "../api/client";
import type { StorageBucket } from "../api/types";
import { confirmThen, del } from "../ui/confirm";
import { Button, FormModal, SlideOver } from "../ui/kit";
import { fmtBytes, num } from "../lib/format";

export interface KvLocation {
  id: string;
  name: string;
  bucket_id: string;
  prefix: string;
  max_bytes: number;
  max_age_secs: number;
}

interface Usage {
  objects: number;
  bytes: number;
  over_quota: boolean;
  evictable_objects: number;
  evictable_bytes: number;
  truncated: boolean;
}

interface HitRate {
  available: boolean;
  hit_rate?: number | null;
  reason?: string;
  note?: string;
}

const GIB = 1024 ** 3;

function limits(l: KvLocation): string {
  const size = l.max_bytes ? `up to ${fmtBytes(l.max_bytes)}` : "no size limit";
  const age = l.max_age_secs ? `${num(l.max_age_secs / 3600)} h retention` : "no age limit";
  return `${size}, ${age}`;
}

function Location({ loc, onChange }: { loc: KvLocation; onChange: () => void }) {
  const [usage, setUsage] = useState<Usage | null>(null);
  const [rate, setRate] = useState<HitRate | null>(null);
  const [busy, setBusy] = useState(false);

  const measure = async () => {
    setBusy(true);
    try {
      const [u, h] = await Promise.all([
        http.get(`/kv-cache/${loc.id}/usage`),
        http.get(`/kv-cache/${loc.id}/hit-rate`),
      ]);
      setUsage(u.data);
      setRate(h.data);
    } catch (e) {
      toast(`KV cache usage: ${apiError(e)}`, "err");
    } finally {
      setBusy(false);
    }
  };

  // Always a dry run first; deleting takes a second, explicit confirmation.
  const cleanup = async () => {
    setBusy(true);
    try {
      const url = `/kv-cache/${loc.id}/cleanup`;
      const { data: plan } = await http.post(url, { apply: false });
      if (!plan.planned_objects) {
        toast("Nothing to clean up", "info");
        return;
      }
      await confirmThen(
        {
          title: `Delete cached data under ${loc.prefix}?`,
          message: `${num(plan.planned_objects)} objects (${fmtBytes(plan.planned_bytes)}) would be deleted, at most 1000 per run. This cannot be undone.`,
          confirmLabel: "Delete",
          danger: true,
        },
        async () => {
          try {
            const { data } = await http.post(url, { apply: true });
            toast(
              data.error ? `Cleanup stopped: ${data.error}` : `Deleted ${num(data.deleted_objects)} objects (${fmtBytes(data.deleted_bytes)})`,
              data.error ? "err" : "ok",
            );
            await measure();
          } catch (e) {
            toast(`cleanup: ${apiError(e)}`, "err");
          }
        },
      );
    } catch (e) {
      toast(`cleanup: ${apiError(e)}`, "err");
    } finally {
      setBusy(false);
    }
  };

  const unregister = () =>
    del(`KV cache location ${loc.name} (its objects are kept)`, async () => {
      try {
        await http.delete(`/kv-cache/${loc.id}`);
        onChange();
      } catch (e) {
        toast(`remove: ${apiError(e)}`, "err");
      }
    });

  return (
    <section className="at-panel" aria-label={loc.name}>
      <h3>{loc.name}</h3>
      <p className="mono bu-dim">{loc.prefix}</p>
      <p>{limits(loc)}</p>
      {usage && (
        <p>
          {num(usage.objects)} objects, {fmtBytes(usage.bytes)}
          {usage.truncated && " (partial listing)"}
          {usage.over_quota && " · over quota"} · {num(usage.evictable_objects)} evictable ({fmtBytes(usage.evictable_bytes)})
        </p>
      )}
      {rate && (
        <p className="bu-dim">
          {rate.available
            ? typeof rate.hit_rate === "number"
              ? `Engine KV hit rate ${(rate.hit_rate * 100).toFixed(1)}%. ${rate.note ?? ""}`
              : "Engine reports no KV lookups yet."
            : `Hit rate unavailable: ${rate.reason}`}
        </p>
      )}
      <div className="bu-toolbar">
        <Button size="sm" loading={busy} onClick={measure}>Usage</Button>
        <Button size="sm" disabled={busy} onClick={cleanup}>Clean up…</Button>
        <Button size="sm" variant="danger" onClick={unregister}>Remove</Button>
      </div>
    </section>
  );
}

export default function KvCache({ bucket, onClose }: { bucket: StorageBucket | null; onClose: () => void }) {
  const [locations, setLocations] = useState<KvLocation[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [create, setCreate] = useState(false);
  const load = useCallback(() => {
    if (!bucket) return;
    http
      .get("/kv-cache")
      .then((r) => {
        setLocations((Array.isArray(r.data) ? r.data : []).filter((l: KvLocation) => l.bucket_id === bucket.id));
        setError(null);
      })
      .catch((e) => setError(apiError(e)));
  }, [bucket]);
  useEffect(() => {
    load();
  }, [load]);
  if (!bucket) return null;
  const close = () => {
    setLocations(null);
    setError(null);
    onClose();
  };

  return (
    <SlideOver open onClose={close} title={<span className="mono">{bucket.bucket_name || bucket.name || bucket.id} · KV cache</span>} width={560}>
      <div className="bu-toolbar">
        <Button variant="primary" onClick={() => setCreate(true)}>Register prefix</Button>
      </div>
      {error && <p role="alert">Couldn&apos;t load KV cache locations: {error}</p>}
      {locations && !locations.length && !error && <p>No KV cache location in this bucket.</p>}
      {locations?.map((l) => <Location key={l.id} loc={l} onChange={load} />)}
      <FormModal open={create} onClose={() => setCreate(false)} title="Register KV cache prefix" submitLabel="Register"
        fields={[
          { name: "name", label: "Name" },
          { name: "prefix", label: "Key prefix", pattern: /^[^/].*\/$/, hint: "Ends with '/', e.g. lmcache/" },
          { name: "max_gib", label: "Size limit (GiB, optional)", type: "number", optional: true, min: 0 },
          { name: "max_hours", label: "Retention (hours, optional)", type: "number", optional: true, min: 0 },
        ]}
        onSubmit={async (v) => {
          try {
            await http.post("/kv-cache", {
              name: v.name,
              bucket_id: bucket.id,
              prefix: v.prefix,
              max_bytes: Math.round(Number(v.max_gib || 0) * GIB),
              max_age_secs: Math.round(Number(v.max_hours || 0) * 3600),
            });
          } catch (e) {
            toast(`register: ${apiError(e)}`, "err");
            throw e;
          }
          setCreate(false);
          load();
        }} />
    </SlideOver>
  );
}
