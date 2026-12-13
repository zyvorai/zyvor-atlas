// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { describe, expect, it } from "vitest";
import { HardDrive } from "lucide-react";
import {
  activeModuleFromPath,
  canModuleAccess,
  modulesForRole,
  launchPadGroups,
  navSections,
  MODULES,
  shortcutTargets,
  type NavModule,
} from "./routes";
import { ROLE_ADMIN, ROLE_OPERATOR, ROLE_VIEWER } from "../lib/auth";

describe("routes", () => {
  it("activeModuleFromPath picks longest prefix", () => {
    expect(activeModuleFromPath("/")?.id).toBe("overview");
    expect(activeModuleFromPath("/volumes")?.id).toBe("volumes");
    expect(activeModuleFromPath("/pools/pool-1")?.id).toBe("pool-detail");
    expect(activeModuleFromPath("/databridge/plans")?.id).toBe("migration-plans");
    expect(activeModuleFromPath("/databridge/plans/plan-9")?.id).toBe("plan-detail");
    expect(activeModuleFromPath("/ops-advisor")?.id).toBe("ops-advisor");
  });

  it("modulesForRole hides operator and admin entries from viewers", () => {
    const viewerIds = new Set(modulesForRole(ROLE_VIEWER).map((m) => m.id));
    expect(viewerIds.has("overview")).toBe(true);
    expect(viewerIds.has("volumes")).toBe(false);
    expect(viewerIds.has("tenants")).toBe(false);
    expect(viewerIds.has("ops-advisor")).toBe(false);
    // The gateway answers a viewer with 403 on these.
    for (const id of ["protection", "activity", "audit"]) expect(viewerIds.has(id)).toBe(false);
  });

  it("navSections lists every visible page once, role-filtered", () => {
    for (const level of [ROLE_VIEWER, ROLE_OPERATOR, ROLE_ADMIN]) {
      const inNav = navSections(level).flatMap((g) => g.items.map((m) => m.id));
      const expected = modulesForRole(level).map((m) => m.id).filter((id) => id !== "overview");
      expect([...inNav].sort()).toEqual([...expected].sort());
    }
    expect(navSections(ROLE_VIEWER).some((g) => g.items.some((m) => m.id === "volumes"))).toBe(false);
  });

  it("canModuleAccess respects minRole on detail routes", () => {
    const pool: NavModule = {
      id: "pool-detail",
      codename: "pool",
      label: "Pool",
      path: "/pools/:id",
      icon: HardDrive,
      section: "STORAGE",
      minRole: "operator",
    };
    expect(canModuleAccess(pool, ROLE_VIEWER)).toBe(false);
    expect(canModuleAccess(pool, ROLE_OPERATOR)).toBe(true);
  });

  it("shortcutTargets only includes pinned shortcuts the role can reach", () => {
    const viewer = shortcutTargets(ROLE_VIEWER);
    expect(viewer.get("h")).toBe("/");
    expect(viewer.has("v")).toBe(false);
    expect(viewer.has("g")).toBe(false);

    const admin = shortcutTargets(ROLE_ADMIN);
    expect(admin.get("g")).toBe("/settings");
    expect(admin.get("v")).toBe("/volumes");
  });

  it("every page shown in the navigation has its own icon", () => {
    const seen = new Map<unknown, string>();
    const repeats: string[] = [];
    for (const m of MODULES.filter((x) => !x.hiddenFromNav)) {
      const first = seen.get(m.icon);
      if (first) repeats.push(`${m.id} repeats the icon of ${first}`);
      else seen.set(m.icon, m.id);
    }
    expect(repeats).toEqual([]);
  });

  it("the launch pad lists Overview under Home, not under Storage", () => {
    const groups = launchPadGroups(modulesForRole(ROLE_ADMIN));
    expect(groups[0].label).toBe("Home");
    expect(groups[0].items.map((m) => m.id)).toEqual(["overview"]);
    const storage = groups.find((g) => g.label === "Storage");
    expect(storage?.items.some((m) => m.id === "overview")).toBe(false);
    expect(storage?.items.some((m) => m.id === "volumes")).toBe(true);
  });
});
