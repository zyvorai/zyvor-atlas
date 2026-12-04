// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { describe, expect, it, vi } from "vitest";
import { useUi } from "../store/ui";
import { apiError, explainError, http, isUnauthorized, jobIdOf, kubeUnavailable, noteWriteError, onToast, watchJob, type Toast } from "./client";

describe("apiError", () => {
  it("prefers gateway error envelope", () => {
    expect(apiError({ response: { data: { error: { message: "quota exceeded" } } } })).toBe(
      "quota exceeded",
    );
  });
  it("falls back to Error.message then generic", () => {
    expect(apiError(new Error("network down"))).toBe("network down");
    expect(apiError({})).toBe("request failed");
  });
});

describe("explainError", () => {
  it("says what to do when no Kubernetes cluster is attached", () => {
    const msg = apiError({ response: { data: { error: { message: "no kubernetes cluster attached; cannot manage Rook resources" } } } });
    expect(msg).toMatch(/^no kubernetes cluster attached; cannot manage Rook resources\. Give the gateway a kubeconfig/);
  });
  it("leaves other messages and already-guided ones alone", () => {
    expect(explainError("quota exceeded")).toBe("quota exceeded");
    const guided = "no Kubernetes cluster is attached (set KUBECONFIG)";
    expect(explainError(guided)).toBe(guided);
  });
});

describe("actionable native errors", () => {
  const err = (message: string, status?: number) => ({ response: { status, data: { error: { message } } } });
  it("explains a full cluster", () => {
    expect(apiError(err("cluster_full: no space left", 507))).toMatch(/out of space: delete unused volumes/);
    expect(explainError("replica stopped: no_space")).toMatch(/add capacity/);
  });
  it("explains EIO and says the outcome is unknown", () => {
    expect(explainError("write failed: EIO")).toMatch(/may not have completed/);
  });
  it("explains a 503 with a retry hint", () => {
    expect(apiError(err("native node unreachable", 503))).toMatch(/Wait a moment and retry/);
  });
  it("explains Kubernetes unavailable and a network error", () => {
    expect(apiError(err("Kubernetes unavailable", 503))).toMatch(/no Kubernetes cluster attached/);
    expect(apiError({ code: "ERR_NETWORK", message: "Network Error" })).toMatch(/Can't reach the gateway/);
  });
  it("reads the gateway's own `unavailable:` prefix", () => {
    expect(apiError(err("unavailable: Kubernetes unavailable", 503))).toMatch(/no Kubernetes cluster attached/);
  });
  it("does not blame a node for a 503 that waiting cannot fix", () => {
    expect(apiError(err("unavailable: backend bkd_native is cordoned for maintenance", 503))).toMatch(/Uncordon it on the Maintenance page/);
    expect(apiError(err("unavailable: OIDC login is not configured", 503))).toBe("unavailable: OIDC login is not configured");
  });
  it("warns that a change may have applied when no native endpoint answered", () => {
    expect(apiError(err("unavailable: no atlas-native endpoint accepted POST /v1/volumes", 503))).toMatch(/may still have been applied/);
  });
  it("remembers that Kubernetes is missing", () => {
    expect(kubeUnavailable()).toBe(false);
    noteWriteError(err("quota exceeded"));
    expect(kubeUnavailable()).toBe(false);
    noteWriteError(err("Kubernetes unavailable", 503));
    expect(kubeUnavailable()).toBe(true);
  });
});

describe("failed job", () => {
  it("remembers that Kubernetes is missing and says what to do", async () => {
    vi.resetModules();
    vi.useFakeTimers();
    const client = await import("./client");
    const { useUi: ui } = await import("../store/ui");
    ui.setState({ token: "a.b.c" });
    vi.spyOn(client.http, "get").mockResolvedValue({
      data: { state: "failed", error: "no Kubernetes cluster is attached; cannot run the write path" },
    } as never);
    const seen: Toast[] = [];
    const off = client.onToast((t) => seen.push(t));
    expect(client.kubeUnavailable()).toBe(false);
    client.watchJob("job_k", "expand");
    await vi.advanceTimersByTimeAsync(2000);
    expect(client.kubeUnavailable()).toBe(true);
    expect(seen.at(-1)?.msg).toMatch(/KUBECONFIG/);
    off();
    ui.setState({ token: "" });
    await vi.runAllTimersAsync();
    vi.useRealTimers();
    vi.restoreAllMocks();
  });
});

describe("watchJob toast", () => {
  it("links the queued toast to the Jobs page", () => {
    vi.useFakeTimers();
    const seen: Toast[] = [];
    const off = onToast((t) => seen.push(t));
    vi.spyOn(http, "get").mockResolvedValue({ data: { state: "running" } } as never);
    watchJob("job_9", "expand", undefined);
    off();
    expect(seen[0]).toMatchObject({ msg: "expand queued…", action: { label: "View in Jobs", to: "/jobs" } });
    vi.useRealTimers();
    vi.restoreAllMocks();
  });
});

describe("isUnauthorized", () => {
  it("detects HTTP 401", () => {
    expect(isUnauthorized({ response: { status: 401 } })).toBe(true);
    expect(isUnauthorized({ response: { status: 403 } })).toBe(false);
    expect(isUnauthorized({})).toBe(false);
  });
});

describe("jobIdOf", () => {
  it("reads job id from enqueue responses", () => {
    expect(jobIdOf({ job_id: "job_1" })).toBe("job_1");
    expect(jobIdOf({ resource: { job_id: "job_2" } })).toBe("job_2");
    expect(jobIdOf({})).toBeUndefined();
  });
});

describe("watchJob", () => {
  it("polls instead of opening an EventSource when the console holds a token", async () => {
    vi.useFakeTimers();
    const opened = vi.fn();
    vi.stubGlobal("EventSource", opened);
    const get = vi.spyOn(http, "get").mockResolvedValue({ data: { state: "succeeded", progress_percent: 100 } } as never);
    useUi.setState({ token: "a.b.c" });
    const done = vi.fn();
    watchJob("job_1", "snapshot", done);
    await vi.advanceTimersByTimeAsync(2000);
    expect(opened).not.toHaveBeenCalled();
    expect(get).toHaveBeenCalledWith("/jobs/job_1");
    expect(done).toHaveBeenCalled();
    await vi.runAllTimersAsync();
    useUi.setState({ token: "" });
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("polls after a sign-in that is not remembered (token held in sessionStorage)", async () => {
    vi.useFakeTimers();
    const opened = vi.fn();
    vi.stubGlobal("EventSource", opened);
    vi.spyOn(http, "get").mockResolvedValue({ data: { state: "succeeded", progress_percent: 100 } } as never);
    useUi.getState().setToken("a.b.c", false);
    watchJob("job_2", "bucket", vi.fn());
    await vi.advanceTimersByTimeAsync(2000);
    expect(opened).not.toHaveBeenCalled();
    await vi.runAllTimersAsync();
    useUi.setState({ token: "" });
    sessionStorage.clear();
    vi.useRealTimers();
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });
});

describe("the hint after a refused session", () => {
  // The sign-in page takes a username and password: it has nowhere to paste a token.
  it("asks to sign in again, not to paste a token", async () => {
    useUi.getState().setToken("a.b.c", false);
    useUi.getState().enter(false);
    await expect(
      http.get("/jobs", { adapter: () => Promise.reject({ response: { status: 401 } }) }),
    ).rejects.toBeTruthy();
    expect(useUi.getState().entered).toBe(false);
    expect(useUi.getState().sessionHint).toBe("Your previous session ended. Sign in again to continue.");
  });
});
