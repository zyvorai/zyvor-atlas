// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { useCallback, useEffect, useRef, useState } from "react";
import { Download, Plus, Upload } from "lucide-react";
import { apiError, http, submitJob, toast } from "../api/client";
import { useBackends, useBuckets, useInvalidate } from "../api/hooks";
import type { StorageBucket } from "../api/types";
import { Badge, Button, Copyable, FormModal, SlideOver, type FormField } from "../ui/kit";
import { ListPage } from "../ui/templates/ListPage";
import { navCrumbs } from "../nav/routes";
import { confirmThen, del } from "../ui/confirm";
import { Table } from "../ui/Table";
import BucketSettings from "./BucketSettings";
import KvCache from "./KvCache";
import { fmtBytes, num } from "../lib/format";
import { EmptyState } from "../graphics";
import "./Buckets.css";

const RETIRED_BACKEND_ID = "bkd_rustfs_lab";

export default function Buckets() {
  const { data, isError, error, refetch: reload } = useBuckets();
  const { data: backends } = useBackends();
  const inv = useInvalidate();
  const refetch = () => inv("buckets", "summary");
  const [create, setCreate] = useState(false);
  const [register, setRegister] = useState(false);
  const [objBucket, setObjBucket] = useState<StorageBucket | null>(null);
  const [settingsBucket, setSettingsBucket] = useState<StorageBucket | null>(null);
  const [kvBucket, setKvBucket] = useState<StorageBucket | null>(null);
  const n = data?.length || 0;
  const bound = data?.filter((b) => b.state === "bound").length || 0;

  // NB: /backends records are keyed `id` (only /backends/summary uses `backend_id`).
  // Object backends: Ceph RGW is the default. Retired `rustfs` rows stay visible as labels only.
  const objectBackends = (backends || []).filter((b) => b.backend_type === "ceph");
  const backendLabel = (t?: string) => (t === "ceph" ? "Ceph RGW" : t === "rustfs" ? "RustFS (retired)" : t || "?");
  // Legacy bucket rows (created before backend_id was recorded) are Ceph RGW.
  const bucketBackend = (b: StorageBucket) => {
    if (b.external) return "External S3";
    if (!b.backend_id) return "Ceph RGW";
    const rec = (backends || []).find((x) => x.id === b.backend_id);
    return backendLabel(rec?.backend_type) === "?" ? b.backend_id : backendLabel(rec?.backend_type);
  };

  return (
    <ListPage
      crumbs={navCrumbs("buckets")}
      eyebrow={null}
      title="Buckets"
      state={
        !data
          ? isError
            ? "Couldn't load buckets."
            : "Loading buckets…"
          : n
            ? `${n} bucket${n === 1 ? "" : "s"} · ${bound} bound`
            : "No buckets yet. Create one to store backups and objects."
      }
      actions={
        <>
          <button type="button" className="at-btn" onClick={() => setRegister(true)}>
            External backup target
          </button>
          <button type="button" className="at-btn primary" onClick={() => setCreate(true)}>
            <Plus size={14} aria-hidden /> Bucket
          </button>
        </>
      }
    >
      {data && !data.length ? (
        <div className="at-panel">
          <EmptyState art="bucket" title="No buckets yet" description="Buckets hold backups and uploaded objects.">
            <button type="button" className="at-btn primary" onClick={() => setCreate(true)}>
              <Plus size={14} aria-hidden /> Create bucket
            </button>
          </EmptyState>
        </div>
      ) : (
        <Table
          soundings
          panelTitle="All buckets"
          rows={data}
          error={isError}
          errorDetail={isError ? apiError(error) : undefined}
          onRetry={() => reload()}
          rowKey={(b) => b.id}
          cols={[
            { h: "Name", f: (b) => { const n = b.bucket_name || b.name || b.id; return <Copyable text={n} label={`bucket name ${n}`} />; }, mono: true },
            { h: "Backend", f: (b) => <Badge kind="info">{bucketBackend(b)}</Badge> },
            { h: "State", f: (b) => <Badge kind={b.state === "bound" ? "success" : "warning"} dot>{b.state}</Badge> },
            { h: "Namespace", f: (b) => b.namespace },
            { h: "Endpoint", f: (b) => <span className="mono bu-dim">{b.endpoint || "—"}</span> },
          ]}
          actions={(b) => b.external ? (
            b.state === "bound" && (<>
              <Button size="sm" onClick={() => confirmThen(
                {
                  title: `Import backups from ${b.name}?`,
                  message: "Recreates records for the backups found in this bucket. Existing records are not changed.",
                  confirmLabel: "Import",
                },
                async () => {
                  try {
                    const { data: r } = await http.post(`/backup-targets/${b.id}/import`, {}, { timeout: 600000 });
                    toast(`imported ${r.imported.length}, already present ${r.already_present.length}, skipped ${r.skipped.length}${r.truncated ? " (listing truncated)" : ""}`, "ok");
                    inv("backups", "summary");
                  } catch (e) { toast(`import: ${apiError(e)}`, "err"); }
                },
              )}>Import backups</Button>
              <Button size="sm" variant="danger" onClick={() => confirmThen(
                {
                  title: `Unregister ${b.name}?`,
                  message: "Atlas stops using this target. The external bucket and its objects are not touched. Registering it again restores access to its backups.",
                  confirmLabel: "Unregister",
                  danger: true,
                },
                () => submitJob("delete", `/buckets/${b.id}?force=true`, null, "unregister backup target", refetch),
              )}>Unregister</Button>
            </>)
          ) : (
            <>
              <Button size="sm" onClick={async () => {
                try {
                  const s = await http.get(`/buckets/${b.id}/stats`, { timeout: 14000 });
                  const d = s.data;
                  if (d?.available === false) {
                    toast(d.reason ? `Stats unavailable: ${d.reason}` : "Stats unavailable right now", "info");
                    return;
                  }
                  toast(`${d.bucket}: ${num(d.num_objects)} objs, ${fmtBytes(d.size_bytes)}`, "ok");
                } catch (e) {
                  const msg = apiError(e);
                  const soft =
                    /timeout|timed out|network|ECONNABORTED|unavailable|no bucket_name/i.test(msg)
                    || (e as { code?: string })?.code === "ECONNABORTED"
                    || (e as { response?: { status?: number } })?.response?.status === 400
                    || (e as { response?: { status?: number } })?.response?.status === 504;
                  toast(soft ? "Stats unavailable right now" : `stats: ${msg}`, soft ? "info" : "err");
                }
              }}>Stats</Button>
              <Button size="sm" onClick={() => setObjBucket(b)}>Objects</Button>
              {/* The gateway only signs for a bound bucket, and has nothing to sign with for the retired backend. */}
              {b.state === "bound" && b.backend_id !== RETIRED_BACKEND_ID && (
                <Button size="sm" onClick={() => setSettingsBucket(b)}>Settings</Button>
              )}
              {b.state === "bound" && b.backend_id !== RETIRED_BACKEND_ID && (
                <Button size="sm" onClick={() => setKvBucket(b)}>KV cache</Button>
              )}
              <Button size="sm" variant="danger" onClick={() => del(`bucket ${b.bucket_name || b.name || b.id}`, () => submitJob("delete", `/buckets/${b.id}?force=true`, null, "delete bucket", refetch))}>Delete</Button>
            </>
          )}
        />
      )}

      <FormModal open={create} onClose={() => setCreate(false)} title="Create bucket" submitLabel="Create"
        fields={(vals): FormField[] => {
          const sel = vals.backend_id || objectBackends[0]?.id;
          const selType = objectBackends.find((b) => b.id === sel)?.backend_type;
          const out: FormField[] = [
            {
              name: "backend_id", label: "Backend",
              options: objectBackends.map((b) => ({ value: b.id, label: `${backendLabel(b.backend_type)} (${b.id})` })),
              hint: "No object backend registered.",
            },
            {
              name: "name", label: "Name",
              pattern: /^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$/,
              hint: "3-63 chars: lowercase letters, digits, dots, hyphens (S3 bucket naming rules).",
            },
          ];
          // Ceph RGW buckets are provisioned via a Rook ObjectBucketClaim (namespace + optional
          // quotas).
          if (selType === "ceph") {
            out.push(
              { name: "namespace", label: "Namespace", value: "rook-ceph" },
              { name: "max_objects", label: "Max objects (optional)", type: "number", optional: true, min: 0 },
              { name: "max_size", label: "Max size (e.g. 2G, optional)", optional: true },
            );
          }
          return out;
        }}
        onSubmit={(v) => {
          const backendId = v.backend_id || objectBackends[0]?.id;
          const isCeph = objectBackends.find((b) => b.id === backendId)?.backend_type === "ceph";
          const body: Record<string, unknown> = { name: v.name, backend_id: backendId };
          if (isCeph) {
            body.namespace = v.namespace;
            if (v.max_objects) body.max_objects = +v.max_objects;
            if (v.max_size) body.max_size = v.max_size;
          }
          return submitJob("post", "/buckets", body, "bucket", refetch);
        }} />

      <FormModal open={register} onClose={() => setRegister(false)} title="Register external backup target" submitLabel="Register"
        fields={[
          { name: "name", label: "Name" },
          { name: "endpoint", label: "Endpoint", placeholder: "https://s3.example.com" },
          { name: "bucket", label: "Existing bucket", pattern: /^[a-z0-9][a-z0-9.-]{1,61}[a-z0-9]$/ },
          { name: "region", label: "Region", value: "us-east-1" },
          { name: "secret_namespace", label: "Secret namespace", value: "zyvor-system" },
          { name: "secret_name", label: "Secret name", hint: "Holds AWS_ACCESS_KEY_ID and AWS_SECRET_ACCESS_KEY." },
          { name: "tenant_id", label: "Tenant", value: "global" },
          {
            name: "allow_insecure", label: "Transport",
            options: [{ value: "no", label: "Require TLS" }, { value: "yes", label: "Allow unencrypted http" }],
          },
        ]}
        onSubmit={(v) => submitJob("post", "/backup-targets", { ...v, allow_insecure: v.allow_insecure === "yes" }, "backup target", refetch)} />

      <ObjectBrowser bucket={objBucket} onClose={() => setObjBucket(null)} />
      <BucketSettings bucket={settingsBucket} onClose={() => setSettingsBucket(null)} />
      <KvCache bucket={kvBucket} onClose={() => setKvBucket(null)} />
    </ListPage>
  );
}

function ObjectBrowser({ bucket, onClose }: { bucket: StorageBucket | null; onClose: () => void }) {
  const [objs, setObjs] = useState<{ key: string; size_bytes: number }[] | null>(null);
  const [listError, setListError] = useState(false);
  const [prefix, setPrefix] = useState("");
  const [busy, setBusy] = useState(false);
  const [keep, setKeep] = useState(0); // 0 = overwrite in place; >0 = keep N timestamped versions
  const fileRef = useRef<HTMLInputElement>(null);
  const load = useCallback(
    (p = "") => bucket && http.get(`/buckets/${bucket.id}/objects${p ? "?prefix=" + encodeURIComponent(p) : ""}`)
      .then((r) => { setObjs(r.data.objects || []); setListError(false); })
      .catch((e) => { setObjs([]); setListError(true); toast(`list objects: ${apiError(e)}`, "err"); }),
    [bucket],
  );
  useEffect(() => { if (bucket) load(); }, [bucket, load]);
  const close = () => { setObjs(null); setListError(false); setPrefix(""); onClose(); };
  if (!bucket) return null;

  // Upload straight to the object store (S3/RGW): gateway mints a presigned PUT, the browser PUTs the file to it —
  // the object bytes never pass through atlas-gateway, so large db files scale fine. With keep>0
  // each upload is stored as a timestamped version and old ones are pruned to keep N (db backups).
  const upload = async (files: FileList | null) => {
    if (!files || !files.length) return;
    // Snapshot first: `files` is a live FileList that the browser empties when the input's value
    // is reset, which made the success toast below report "uploaded 0 file(s)".
    const list = Array.from(files);
    setBusy(true);
    try {
      for (const file of list) {
        const key = (prefix ? prefix.replace(/\/+$/, "") + "/" : "") + file.name;
        const versioned = keep > 0;
        const r = await http.post(`/buckets/${bucket.id}/objects/upload-url`, { key, versioned });
        const put = await fetch(r.data.url, { method: "PUT", body: file });
        if (!put.ok) throw new Error(`upload ${file.name}: HTTP ${put.status}`);
        if (versioned) await http.post(`/buckets/${bucket.id}/objects/prune`, { prefix: r.data.base_key + ".", keep });
      }
      toast(`uploaded ${list.length} file(s)${keep > 0 ? `, keeping ${keep} versions` : ""}`, "ok");
      await load(prefix);
    } catch (e) { toast(String(e), "err"); }
    finally { setBusy(false); }
  };

  const download = async (key: string) => {
    try {
      const r = await http.get(`/buckets/${bucket.id}/objects/download-url?key=${encodeURIComponent(key)}`);
      window.open(r.data.url, "_blank");
    } catch (e) { toast(String(e), "err"); }
  };

  const remove = (key: string) => del(`object ${key}`, async () => {
    try { await http.delete(`/buckets/${bucket.id}/objects?key=${encodeURIComponent(key)}`); toast("deleted", "ok"); await load(prefix); }
    catch (e) { toast(String(e), "err"); }
  });

  return (
    <SlideOver open={!!bucket} onClose={close} title={<span className="mono">{bucket.bucket_name || bucket.name || bucket.id} · objects</span>} width={560}>
      <div className="bu-toolbar">
        <input className="field bu-prefix" placeholder="prefix / folder…" aria-label="Prefix" value={prefix} onChange={(e) => setPrefix(e.target.value)} />
        <Button onClick={() => load(prefix)}>List</Button>
        <input className="field bu-keep" type="number" min={0} aria-label="Versions to keep" title="Keep N timestamped versions per file (0 = overwrite in place)" placeholder="keep" value={keep} onChange={(e) => setKeep(Math.max(0, +e.target.value || 0))} />
        <Button variant="primary" icon={Upload} loading={busy} onClick={() => fileRef.current?.click()}>Upload</Button>
        <input ref={fileRef} type="file" multiple hidden onChange={(e) => { upload(e.target.files); e.currentTarget.value = ""; }} />
      </div>
      {objs && !objs.length && !listError ? (
        <EmptyState art="bucket" title="No objects" description="Upload one above." compact />
      ) : (
        <Table rows={objs ?? undefined} rowKey={(o) => o.key}
          cols={[{ h: "Key", f: (o) => o.key, mono: true }, { h: "Size", f: (o) => fmtBytes(o.size_bytes) }]}
          actions={(o) => (
            <>
              <Button size="sm" icon={Download} onClick={() => download(o.key)}>Download</Button>
              <Button size="sm" variant="danger" onClick={() => remove(o.key)}>Delete</Button>
            </>
          )}
          empty="Couldn't list objects (see toast for the error)." />
      )}
    </SlideOver>
  );
}
