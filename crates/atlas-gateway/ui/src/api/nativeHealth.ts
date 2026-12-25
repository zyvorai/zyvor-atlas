// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
// GET /native/health: atlas-native node, group and data-node health plus limits (docs/NATIVE_NODE.md).
import { useQuery } from "@tanstack/react-query";
import { http } from "./client";
import { useUi } from "../store/ui";

export type NativeHealthStatus = "ok" | "degraded" | "critical" | "unknown";
export type NativeNodeState = "ready" | "not_ready" | "stopped" | "unreachable" | "unknown";

export interface NativeStoppedReplica {
  group: number | null;
  reason: "no_space" | "storage_error" | string;
  error?: string | null;
  restart_wanted: boolean;
}

export interface NativeNodeHealth {
  node_id: string;
  endpoint: string;
  state: NativeNodeState;
  reachable: boolean;
  ready: boolean | null;
  ready_detail?: string | null;
  error?: string | null;
  roles: string[];
  stopped_replicas: NativeStoppedReplica[];
  restart_wanted: boolean;
}

export interface NativeGroupHealth {
  group: number;
  leader: string | null;
  term: number | null;
  leaderless: boolean;
  leader_disagreement: boolean;
  nodes_reporting: number;
  voters_reporting: number;
  applied_index_spread: number;
}

export interface NativeDataNode {
  id: string;
  up: boolean;
  failures?: number;
  failed_devices?: number[];
  draining: boolean;
  used_bytes: number | null;
}

export interface NativeProblem {
  severity: "critical" | "warning" | "info";
  code: string;
  message: string;
}

export interface NativeHealthReport {
  status: NativeHealthStatus;
  summary: string;
  layout: { extent_bytes: number; replicas: number } | null;
  nodes: NativeNodeHealth[];
  groups: NativeGroupHealth[];
  data_nodes: NativeDataNode[];
  capacity: {
    reported: boolean;
    total_bytes: number | null;
    used_device_bytes: number | null;
    reusable_free_bytes: number | null;
    note: string;
  };
  rebuild: {
    degraded_extents: number;
    at_risk_extents: number;
    unrebuildable_extents: number;
    lost_nodes: string[];
    failed_devices: string[];
  };
  limits: {
    inodes: number | null;
    filesystems: number | null;
    catalog_bytes_per_inode: number;
    catalog_estimate_bytes: number | null;
    volumes: number | null;
    snapshots: number | null;
    extents: number | null;
    filesystems_error?: string | null;
    note: string;
  };
  problems: NativeProblem[];
}

/** 404 means the gateway runs without the atlas-native backend: not a failure. */
export function isNativeDisabled(e: unknown): boolean {
  return (e as { response?: { status?: number } })?.response?.status === 404;
}

export const useNativeHealth = (enabled = true) =>
  useQuery<NativeHealthReport>({
    enabled,
    queryKey: ["native-health"],
    queryFn: async () => (await http.get<NativeHealthReport>("/native/health")).data,
    // A gateway without the backend answers 404 every time, so stop polling once that is known;
    // opening the page again asks once more.
    refetchInterval: (query) => (useUi.getState().paused || isNativeDisabled(query.state.error) ? false : 15000),
    retry: false,
  });
