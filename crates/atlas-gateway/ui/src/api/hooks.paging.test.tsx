// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { renderHook, waitFor } from "@testing-library/react";
import { QueryClientProvider } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { http } from "./client";
import { totalFromHeaders, useJobsPage, useSnapshotsPage, useVolumesPage } from "./hooks";
import { newTestQueryClient } from "../test/renderView";

const wrap = ({ children }: { children: ReactNode }) => (
  <QueryClientProvider client={newTestQueryClient()}>{children}</QueryClientProvider>
);

afterEach(() => vi.restoreAllMocks());

describe("totalFromHeaders", () => {
  it("reads plain objects and AxiosHeaders-style getters", () => {
    expect(totalFromHeaders({ "x-total-count": "1243" })).toBe(1243);
    expect(totalFromHeaders({ get: (k: string) => (k === "x-total-count" ? "7" : undefined) })).toBe(7);
  });
  it("treats a missing or malformed header as absent", () => {
    expect(totalFromHeaders(undefined)).toBeUndefined();
    expect(totalFromHeaders({})).toBeUndefined();
    expect(totalFromHeaders({ "x-total-count": "" })).toBeUndefined();
    expect(totalFromHeaders({ "x-total-count": "abc" })).toBeUndefined();
    expect(totalFromHeaders({ "x-total-count": "-3" })).toBeUndefined();
    expect(totalFromHeaders({ "x-total-count": "1.5" })).toBeUndefined();
  });
});

describe("paged hooks", () => {
  it("send limit/offset plus filters and return the items with the total", async () => {
    const get = vi.spyOn(http, "get").mockResolvedValue({ data: [{ id: "v1" }], headers: { "x-total-count": "250" } } as never);
    const { result } = renderHook(() => useVolumesPage({ limit: 50, offset: 100 }, { state: "bound", kind: "block" }), { wrapper: wrap });
    await waitFor(() => expect(result.current.data).toBeDefined());
    expect(result.current.data).toEqual({ items: [{ id: "v1" }], total: 250 });
    const url = new URL(get.mock.calls[0][0] as string, "http://x");
    expect(url.pathname).toBe("/volumes");
    expect(Object.fromEntries(url.searchParams)).toEqual({ state: "bound", kind: "block", limit: "50", offset: "100" });
  });

  it("leave total undefined when an older gateway sends no header", async () => {
    vi.spyOn(http, "get").mockResolvedValue({ data: [{ id: "s1" }, { id: "s2" }], headers: {} } as never);
    const { result } = renderHook(() => useSnapshotsPage({ limit: 100, offset: 0 }), { wrapper: wrap });
    await waitFor(() => expect(result.current.data).toBeDefined());
    expect(result.current.data?.items).toHaveLength(2);
    expect(result.current.data?.total).toBeUndefined();
  });

  it("request the jobs path and tolerate a response without headers at all", async () => {
    const get = vi.spyOn(http, "get").mockResolvedValue({ data: [] } as never);
    const { result } = renderHook(() => useJobsPage({ limit: 250, offset: 0 }), { wrapper: wrap });
    await waitFor(() => expect(result.current.data).toBeDefined());
    expect(get).toHaveBeenCalledWith("/jobs?limit=250&offset=0");
    expect(result.current.data?.total).toBeUndefined();
  });
});
