// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
// axios client for the Atlas REST API + SSE job watcher + toast/job glue.
import axios from "axios";
import { useUi } from "../store/ui";
import type { JobRecord } from "../api/types";

export const API_BASE = "/api/atlas/v1";

export const http = axios.create({ baseURL: API_BASE });

// Toast bus (declared early so the 401 interceptor can clear toasts without TDZ issues).
export type Toast = { id: number; kind: "info" | "ok" | "err"; msg: string; action?: { label: string; to: string } };
let toastId = 1;
const toastSubs = new Set<(t: Toast) => void>();
const clearToastSubs = new Set<() => void>();
export function toast(msg: string, kind: Toast["kind"] = "info", action?: Toast["action"]) {
  const t: Toast = { id: toastId++, kind, msg, action };
  toastSubs.forEach((f) => f(t));
}
export function clearToasts() {
  clearToastSubs.forEach((f) => f());
}
export function onToast(fn: (t: Toast) => void): () => void {
  toastSubs.add(fn);
  return () => {
    toastSubs.delete(fn);
  };
}
export function onClearToasts(fn: () => void): () => void {
  clearToastSubs.add(fn);
  return () => {
    clearToastSubs.delete(fn);
  };
}

http.interceptors.request.use((cfg) => {
  const token = useUi.getState().token;
  if (token) cfg.headers.Authorization = `Bearer ${token}`;
  return cfg;
});

// A 401 means the gateway has ATLAS_AUTH_REQUIRED=1 and our stored token is missing, expired, or
// revoked. Bounce back to the login gate silently — a toast on the sign-in page feels like a bug
// (especially after deploy / first visit with a stale remembered session). Login shows a soft hint.
let unauthorizedHandled = false;
http.interceptors.response.use(
  (res) => res,
  (err) => {
    if (err?.response?.status === 401 && !unauthorizedHandled) {
      unauthorizedHandled = true;
      const { entered, token } = useUi.getState();
      // Only bounce when we were already inside the shell — login probes use raw fetch and stay put.
      if (entered) {
        useUi.getState().signOut(
          token
            ? "Your previous session ended. Sign in again to continue."
            : "This gateway requires you to sign in.",
        );
        clearToasts();
      }
      setTimeout(() => {
        unauthorizedHandled = false;
      }, 3000);
    }
    return Promise.reject(err);
  },
);

// Normalize the gateway's `{error:{message}}` envelope into a readable Error.
export function apiError(e: unknown): string {
  const anyE = e as {
    response?: { status?: number; data?: { error?: { message?: string; code?: string } } };
    message?: string;
    code?: string;
  };
  const env = anyE?.response?.data?.error;
  const raw = env?.message || anyE?.message || "request failed";
  // No response at all: the gateway itself was unreachable (axios says "Network Error").
  if (anyE && !anyE.response && (anyE.code === "ERR_NETWORK" || /^network error$/i.test(raw))) {
    return "Can't reach the gateway. Check your connection or that the gateway is running, then try again.";
  }
  return explainError(raw);
}

/** Append what to do next to gateway messages that are accurate but give no way forward. */
export function explainError(msg: string): string {
  const end = (s: string) => s.replace(/[.\s]+$/, "");
  if (/no kubernetes cluster (is )?attached/i.test(msg) && !/KUBECONFIG/.test(msg)) {
    return `${end(msg)}. Give the gateway a kubeconfig (KUBECONFIG, or run it in-cluster) to manage Kubernetes and Rook resources; atlas-native volumes need none.`;
  }
  if (/^(unavailable: )?kubernetes unavailable$/i.test(end(msg))) {
    return "This gateway has no Kubernetes cluster attached, so it can't change volumes that are Kubernetes claims. Give it a kubeconfig (KUBECONFIG, or run it in-cluster); atlas-native volumes need none.";
  }
  if (/no[_ ]space|cluster[_ ]full|ENOSPC|out of space/i.test(msg)) {
    return `${end(msg)}. The native cluster is out of space: delete unused volumes or snapshots, or add capacity. Check the list before retrying.`;
  }
  if (/\bEIO\b|input\/output error/i.test(msg)) {
    return `${end(msg)}. A storage device or replica failed the write. Check the Native cluster panel for stopped replicas or failing disks before retrying; the operation may not have completed.`;
  }
  // The query parameter is for API callers; the console offers force as its own step.
  if (/snapshot .* dependent volume/i.test(msg)) {
    return msg.replace(/ or pass \?force=true/, "");
  }
  if (/cordoned for maintenance/i.test(msg)) {
    return `${end(msg)}. Uncordon it on the Maintenance page, then retry.`;
  }
  // Only for messages that are about a native node. The gateway also answers 503 for settings that
  // waiting cannot fix (a backend that is not enabled, OIDC or AI not configured).
  if (/no atlas-native endpoint accepted|native node unreachable|no (metadata )?leader|replica stopped|status code 503/i.test(msg)) {
    return `${end(msg)}. The service is temporarily unavailable (a node is restarting or has lost its leader). Wait a moment and retry; if it persists, see the Native cluster panel. A change may still have been applied: check the list before repeating it.`;
  }
  return msg;
}

// Set once a write is refused because the gateway has no Kubernetes cluster (fake stack, or no
// kubeconfig): the console then shows Kubernetes-claim actions disabled with the reason instead of
// letting every click fail the same way. It is a hint for this tab only; a reload re-learns it.
let kubeDown = false;
const kubeSubs = new Set<() => void>();
export const kubeUnavailable = () => kubeDown;
export function onKubeUnavailable(fn: () => void): () => void {
  kubeSubs.add(fn);
  return () => {
    kubeSubs.delete(fn);
  };
}
export function noteWriteError(e: unknown) {
  noteWriteMessage((e as { response?: { data?: { error?: { message?: string } } } })?.response?.data?.error?.message || "");
}
/** The same, for the error text of a failed job: with no cluster, claim writes are accepted and then
 *  fail as jobs. */
function noteWriteMessage(raw: string) {
  if (!kubeDown && (/^(unavailable: )?kubernetes unavailable/i.test(raw) || /no kubernetes cluster (is )?attached/i.test(raw))) {
    kubeDown = true;
    kubeSubs.forEach((f) => f());
  }
}
export const KUBE_DOWN_REASON =
  "This gateway has no Kubernetes cluster attached, so it can't change Kubernetes-claim volumes. Give it a kubeconfig, or use an atlas-native volume.";

export function isUnauthorized(e: unknown): boolean {
  return (e as { response?: { status?: number } })?.response?.status === 401;
}

/**
 * Track a job to completion via the SSE endpoint, updating the global job store
 * and toasting on terminal state. Falls back to polling if EventSource fails.
 */
export function watchJob(jobId: string, label: string, onDone?: () => void) {
  const ui = useUi.getState();
  ui.trackJob(jobId, label);
  toast(`${label} queued…`, "info", { label: "View in Jobs", to: "/jobs" });

  let settled = false;
  const finish = (state: string, error?: string | null) => {
    if (settled) return;
    settled = true;
    useUi.getState().updateJob(jobId, { state, progress: state === "succeeded" ? 100 : undefined, error });
    if (state !== "succeeded") noteWriteMessage(error || "");
    toast(state === "succeeded" ? `${label} ✓` : `${label} ✗ ${explainError(error || "failed")}`, state === "succeeded" ? "ok" : "err");
    onDone?.();
    setTimeout(() => useUi.getState().clearDoneJobs(), 4000);
  };

  // EventSource cannot send the Authorization header, so a console that holds a token polls.
  if (useUi.getState().token) {
    void pollJob(jobId, label, finish);
    return;
  }

  try {
    const es = new EventSource(`${API_BASE}/jobs/${jobId}/watch`);
    es.addEventListener("job", (ev) => {
      try {
        const j = JSON.parse((ev as MessageEvent).data) as JobRecord;
        useUi.getState().updateJob(jobId, { state: j.state, progress: j.progress_percent, error: j.error });
        if (j.state === "succeeded" || j.state === "failed") {
          es.close();
          finish(j.state, j.error);
        }
      } catch {
        /* ignore */
      }
    });
    es.addEventListener("error", () => {
      es.close();
      // SSE dropped — poll a few times as a fallback.
      pollJob(jobId, label, finish);
    });
  } catch {
    pollJob(jobId, label, finish);
  }
}

async function pollJob(jobId: string, label: string, finish: (s: string, e?: string | null) => void) {
  // Poll for as long as the job's own reported state is still non-terminal — some jobs (e.g.
  // claiming a raw disk as a Ceph OSD via Rook) legitimately run for many minutes. A fixed
  // iteration cap here would fabricate a "failed" state for a job that's still genuinely in
  // progress server-side, which is actively misleading (an operator could see "failed" and retry
  // while the first attempt is still claiming the disk). Only give up on repeated *request*
  // failures (the status endpoint itself unreachable), never on elapsed time.
  let consecutiveFailures = 0;
  const MAX_CONSECUTIVE_FAILURES = 20; // ~30s of the status request itself failing outright
  for (;;) {
    await new Promise((r) => setTimeout(r, 1500));
    try {
      const { data } = await http.get<JobRecord>(`/jobs/${jobId}`);
      consecutiveFailures = 0;
      useUi.getState().updateJob(jobId, { state: data.state, progress: data.progress_percent, error: data.error });
      if (data.state === "succeeded" || data.state === "failed") return finish(data.state, data.error);
    } catch {
      consecutiveFailures++;
      if (consecutiveFailures >= MAX_CONSECUTIVE_FAILURES) {
        // Lost the ability to even ask about this job — a different situation from the job
        // itself failing, so this must never read like a job failure: no "✗", and the tracked
        // job's state is left alone rather than forced to "failed" (which would misleadingly
        // badge it as a terminal failure in the header's Running-jobs flyout).
        toast(`lost connection tracking "${label}" — check Jobs for its real status`, "info");
        return;
      }
    }
  }
}

// Extract the job id from a 202 response body (varies by endpoint).
export function jobIdOf(resp: unknown): string | undefined {
  const r = resp as { job_id?: string; resource?: { job_id?: string } };
  return r?.job_id || r?.resource?.job_id;
}

/** Fire a write request; if it returns a job id, watch it to completion. Toasts + invalidates. */
export async function submitJob(
  method: "post" | "put" | "delete",
  path: string,
  body: unknown,
  label: string,
  after?: () => void,
) {
  try {
    const { data } = await http.request({ method, url: path, data: body });
    const jid = jobIdOf(data);
    if (jid) watchJob(jid, label, after);
    else {
      toast(`${label} ✓`, "ok");
      after?.();
    }
    return data;
  } catch (e) {
    // A 401 already gets its own explanation + login redirect from the response interceptor above;
    // piling on a second, request-specific toast ("create: invalid token: InvalidToken") just as the
    // screen is about to change is confusing rather than helpful.
    noteWriteError(e);
    if (!isUnauthorized(e)) toast(`${label}: ${apiError(e)}`, "err");
    throw e;
  }
}

/** A plain write (no job), with toast + invalidate. */
export async function submit(method: "post" | "put" | "delete", path: string, body: unknown, label: string, after?: () => void) {
  try {
    const { data } = await http.request({ method, url: path, data: body });
    toast(`${label} ✓`, "ok");
    after?.();
    return data;
  } catch (e) {
    noteWriteError(e);
    if (!isUnauthorized(e)) toast(`${label}: ${apiError(e)}`, "err");
    throw e;
  }
}
