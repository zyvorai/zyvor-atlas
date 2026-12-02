// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { describe, expect, it, vi } from "vitest";
import { useUi } from "../store/ui";
import { apiError, http, isUnauthorized, jobIdOf, watchJob } from "./client";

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
