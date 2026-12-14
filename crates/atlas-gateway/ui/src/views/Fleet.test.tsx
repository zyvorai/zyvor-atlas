// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen } from "@testing-library/react";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import type { FleetCluster } from "../api/hooks";
import Fleet, { attentionReasons, needsAttention } from "./Fleet";

const TiB = 1024 ** 4;
const base: FleetCluster = {
  cluster_id: "c1", backend_id: "bkd_ceph", name: "alpha", health: "ok", backend_type: "ceph", mode: "external",
  status: "active", cordoned: false, raw_capacity_bytes: 10 * TiB, used_capacity_bytes: 4 * TiB,
  discovered_at: "2026-12-14T10:00:00Z", pools: 3, osds: 6, osds_up: 6, volumes: 2, open_alerts: 0,
};
const clusters: FleetCluster[] = [
  base,
  { ...base, cluster_id: "c2", backend_id: "bkd_zfs", name: "beta", backend_type: "cloud_block", health: "warn", osds: 2, osds_up: 1, open_alerts: 2, cordoned: true },
];

describe("needsAttention", () => {
  it("is false for a healthy, active, fully-up cluster with no alerts", () => {
    expect(needsAttention(base)).toBe(false);
  });
  it.each([
    [{ health: "warn" as const }, "health warn"],
    [{ osds: 3, osds_up: 2 }, "1 OSD down"],
    [{ open_alerts: 1 }, "1 open alert"],
    [{ cordoned: true }, "cordoned"],
    [{ status: "pending" }, "status pending"],
  ])("flags %j", (patch, reason) => {
    const c = { ...base, ...patch };
    expect(needsAttention(c)).toBe(true);
    expect(attentionReasons(c)).toContain(reason);
  });
  it("does not count alerts for a tenant that has none attributed", () => {
    expect(needsAttention({ ...base, open_alerts: null })).toBe(false);
  });
});

describe("Fleet", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockImplementation(((url: string) =>
      Promise.resolve({ data: url === "/fleet" ? { clusters } : [] })) as never);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("lists every cluster and says how many need attention", async () => {
    renderView(<Fleet />);
    expect(await screen.findByText("alpha")).toBeInTheDocument();
    expect(screen.getByText("beta")).toBeInTheDocument();
    expect(screen.getByText(/2 clusters across 2 backends\. 1 needs attention\./)).toBeInTheDocument();
  });

  it("writes the backend type in words", async () => {
    renderView(<Fleet />);
    expect(await screen.findByText("cloud block")).toBeInTheDocument();
  });

  it("shows why a cluster needs attention", async () => {
    renderView(<Fleet />);
    expect(await screen.findByText("health warn · 1 OSD down · 2 open alerts · cordoned")).toBeInTheDocument();
  });

  it("narrows to the clusters that need attention", async () => {
    renderView(<Fleet />);
    await screen.findByText("alpha");
    fireEvent.click(screen.getByRole("button", { name: /Needs attention/ }));
    expect(screen.queryByText("alpha")).toBeNull();
    expect(screen.getByText("beta")).toBeInTheDocument();
  });

  it("explains an empty fleet", async () => {
    vi.spyOn(http, "get").mockResolvedValue({ data: { clusters: [] } } as never);
    renderView(<Fleet />);
    await flushQueries();
    expect(await screen.findByRole("heading", { name: "No clusters yet" })).toBeInTheDocument();
  });
});
