// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, within } from "@testing-library/react";
import { renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import type { NativeHealthReport } from "../api/nativeHealth";
import { NativeCluster } from "./NativeCluster";

const report = (over: Partial<NativeHealthReport> = {}): NativeHealthReport => ({
  status: "critical",
  summary: "2 of 3 node(s) ready, 1 metadata group(s), 2 data node(s), 2 problem(s)",
  layout: { extent_bytes: 4096, replicas: 3 },
  nodes: [
    { node_id: "m1", endpoint: "http://m1:7480", state: "ready", reachable: true, ready: true, roles: ["metadata"], stopped_replicas: [], restart_wanted: false },
    { node_id: "m2", endpoint: "http://m2:7480", state: "ready", reachable: true, ready: true, roles: ["metadata"], stopped_replicas: [], restart_wanted: false },
    {
      node_id: "m3",
      endpoint: "http://m3:7480",
      state: "stopped",
      reachable: true,
      ready: false,
      roles: ["metadata"],
      stopped_replicas: [{ group: 0, reason: "no_space", error: "disk full", restart_wanted: false }],
      restart_wanted: false,
    },
  ],
  groups: [{ group: 0, leader: "m1", term: 4, leaderless: false, leader_disagreement: false, nodes_reporting: 3, voters_reporting: 3, applied_index_spread: 0 }],
  data_nodes: [
    { id: "d1", up: true, draining: false, failed_devices: [], used_bytes: 2048 },
    { id: "d2", up: false, draining: false, failed_devices: [0], used_bytes: 1024 },
  ],
  capacity: { reported: false, total_bytes: null, used_device_bytes: 3072, reusable_free_bytes: 0, note: "No disk capacity is reported." },
  rebuild: { degraded_extents: 7, at_risk_extents: 2, unrebuildable_extents: 0, lost_nodes: [], failed_devices: [] },
  limits: { inodes: 1000, filesystems: 1, catalog_bytes_per_inode: 6144, catalog_estimate_bytes: 6144000, volumes: 2, snapshots: 0, extents: 40, note: "" },
  problems: [
    { severity: "critical", code: "replica_stopped", message: "m3: metadata replica stopped (group 0), its disk is full; no restart is wanted" },
    { severity: "warning", code: "data_node_down", message: "data node d2 is down or backed off" },
  ],
  ...over,
});

describe("NativeCluster", () => {
  beforeEach(() => stubFetch());
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("states health, stopped replica cause and restart state in words", async () => {
    vi.spyOn(http, "get").mockResolvedValue({ data: report() } as never);
    renderView(<NativeCluster />);
    await screen.findByText("Replica stopped");
    const panel = screen.getByRole("region", { name: "Native cluster" });
    // In the header and again beside the critical problem.
    expect(within(panel).getAllByText("Critical").length).toBe(2);
    expect(within(panel).getByText("group 0: disk full, no restart wanted")).toBeInTheDocument();
    expect(within(panel).getByText("Down")).toBeInTheDocument();
    expect(within(panel).getByText(/no restart is wanted/)).toBeInTheDocument();
    expect(within(panel).getByText("1,000")).toBeInTheDocument();
    expect(within(panel).getByText("No disk capacity is reported.")).toBeInTheDocument();
    expect(within(panel).getByRole("list", { name: "Problems" })).toBeInTheDocument();
  });

  it("says so, quietly, when the native backend is not enabled", async () => {
    vi.spyOn(http, "get").mockRejectedValue({ response: { status: 404 }, message: "not found" });
    renderView(<NativeCluster />);
    expect(await screen.findByText("The atlas-native backend is not enabled on this gateway.")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Retry" })).not.toBeInTheDocument();
  });

  it("makes no request when the gateway does not run the native backend", () => {
    const get = vi.spyOn(http, "get");
    renderView(<NativeCluster enabled={false} />);
    expect(screen.getByText("The atlas-native backend is not enabled on this gateway.")).toBeInTheDocument();
    expect(get).not.toHaveBeenCalled();
  });

  it("shows an error with Retry that refetches", async () => {
    const get = vi.spyOn(http, "get").mockRejectedValue({ response: { status: 502, data: { error: { message: "no atlas-native endpoint accepted" } } } });
    renderView(<NativeCluster />);
    expect(await screen.findByRole("alert")).toHaveTextContent("no atlas-native endpoint accepted");
    const before = get.mock.calls.length;
    get.mockResolvedValue({ data: report({ status: "ok", problems: [] }) } as never);
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByText("Healthy")).toBeInTheDocument();
    expect(get.mock.calls.length).toBeGreaterThan(before);
  });

  it("claims nothing while loading", () => {
    vi.spyOn(http, "get").mockReturnValue(new Promise(() => {}) as never);
    renderView(<NativeCluster />);
    expect(screen.getByText("Loading native cluster health…")).toBeInTheDocument();
    expect(screen.queryByText("Healthy")).not.toBeInTheDocument();
  });

  it("tolerates an unknown cluster with no nodes", async () => {
    vi.spyOn(http, "get").mockResolvedValue({ data: report({ status: "unknown", nodes: [], groups: [], data_nodes: [], problems: [], limits: { ...report().limits, inodes: null, catalog_estimate_bytes: null } }) } as never);
    renderView(<NativeCluster />);
    expect(await screen.findByText("Unknown")).toBeInTheDocument();
    expect(screen.getByText("No native nodes answered.")).toBeInTheDocument();
  });
});
