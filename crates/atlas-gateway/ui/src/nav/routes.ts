// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
// Single source for sidebar nav, spotlight, and App route paths.
import type { LucideIcon } from "lucide-react";
import type { ComponentType } from "react";
import {
  Activity,
  Aperture,
  Archive,
  BadgeCheck,
  Bell,
  BrainCircuit,
  BookOpen,
  Boxes,
  Camera,
  ClipboardCheck,
  Clock,
  Cloud,
  Combine,
  CloudCog,
  CloudUpload,
  Database,
  DatabaseZap,
  Disc,
  Replace,
  FileClock,
  Gauge,
  GitBranch,
  Globe,
  HardDrive,
  Images,
  HeartPulse,
  KeyRound,
  Layers,
  LayoutDashboard,
  Network,
  Orbit,
  Radio,
  Route as RouteIcon,
  Server,
  Settings,
  ShieldAlert,
  ShieldCheck,
  Sparkles,
  Timer,
  Users,
  Wrench,
  Zap,
} from "lucide-react";
import type { NavRole } from "../lib/auth";
import Overview from "../views/Overview";
import Volumes from "../views/Volumes";
import Rbd from "../views/Rbd";
import Snapshots from "../views/Snapshots";
import Reviews from "../views/Reviews";
import ReviewDetail from "../views/ReviewDetail";
import Schedules from "../views/Schedules";
import Backups from "../views/Backups";
import VolumeGroups from "../views/VolumeGroups";
import GroupSnapshots from "../views/GroupSnapshots";
import Buckets from "../views/Buckets";
import ProtectionStatus from "../views/ProtectionStatus";
import Alerts from "../views/Alerts";
import ActivityView from "../views/Activity";
import Observatory from "../views/Observatory";
import OpsAdvisor from "../views/OpsAdvisor";
import Ceph from "../views/Ceph";
import PoolDetail from "../views/PoolDetail";
import Jobs from "../views/Jobs";
import Audit from "../views/Audit";
import Tenants from "../views/Tenants";
import Access from "../views/Access";
import SettingsView from "../views/Settings";
import ApiDocs from "../views/ApiDocs";
import { Backends, Cluster, Kubernetes, Metrics, Policies } from "../views/Simple";
import Disks from "../views/Disks";
import Fleet from "../views/Fleet";
import FastStorage from "../views/FastStorage";
import Maintenance from "../views/Maintenance";
import DR from "../views/DR";
import Ransomware from "../views/Ransomware";
import OsdReplacement from "../views/OsdReplacement";
import Sources from "../views/databridge/Sources";
import Plans from "../views/databridge/Plans";
import PlanDetail from "../views/databridge/PlanDetail";
import EdgeClusters from "../views/databridge/EdgeClusters";
import Replication from "../views/databridge/Replication";
import Validation from "../views/databridge/Validation";
import ObjectMigrations from "../views/databridge/ObjectMigrations";

export type SectionId =
  | "STORAGE"
  | "DATA PROTECTION"
  | "DATABRIDGE"
  | "OBSERVABILITY"
  | "GOVERNANCE"
  | "INFRASTRUCTURE";

export interface NavModule {
  id: string;
  codename: string;
  label: string;
  /** Former or alternative names, so menu search still finds a renamed page. */
  aka?: string;
  path: string;
  icon: LucideIcon;
  section: SectionId;
  minRole?: NavRole;
  /** Reachable by a single-key shortcut. */
  pinned?: boolean;
  shortcut?: string;
  hiddenFromNav?: boolean;
  element?: ComponentType;
}

export const SECTIONS: SectionId[] = [
  "STORAGE",
  "DATA PROTECTION",
  "DATABRIDGE",
  "OBSERVABILITY",
  "INFRASTRUCTURE",
  "GOVERNANCE",
];

export const SECTION_META: Record<SectionId, { short: string; collapsible: boolean }> = {
  STORAGE: { short: "Storage", collapsible: false },
  "DATA PROTECTION": { short: "Protect", collapsible: true },
  DATABRIDGE: { short: "Migrate", collapsible: true },
  OBSERVABILITY: { short: "Monitor", collapsible: true },
  GOVERNANCE: { short: "Admin", collapsible: true },
  INFRASTRUCTURE: { short: "Infrastructure", collapsible: true },
};

export const MODULES: NavModule[] = [
  {
    id: "overview",
    codename: "olympus",
    label: "Overview",
    path: "/",
    icon: LayoutDashboard,
    section: "STORAGE",
    pinned: true,
    shortcut: "H",
    element: Overview,
  },
  { id: "volumes", codename: "atlas", label: "Volumes", path: "/volumes", icon: HardDrive, section: "STORAGE", minRole: "operator", pinned: true, shortcut: "V", element: Volumes },
  { id: "rbd", codename: "hephaestus", label: "Block images", aka: "RBD images", path: "/rbd", icon: Layers, section: "STORAGE", minRole: "operator", element: Rbd },
  { id: "buckets", codename: "poseidon", label: "Buckets", path: "/buckets", icon: Cloud, section: "STORAGE", minRole: "operator", element: Buckets },
  { id: "snapshots", codename: "mnemosyne", label: "Snapshots", path: "/snapshots", icon: Camera, section: "STORAGE", minRole: "operator", element: Snapshots },
  { id: "reviews", codename: "minos", label: "Reviews", aka: "Agent workspace submissions", path: "/reviews", icon: ClipboardCheck, section: "STORAGE", element: Reviews },

  { id: "protection", codename: "asclepius", label: "Protection overview", aka: "Protection status", path: "/protection", icon: HeartPulse, section: "DATA PROTECTION", minRole: "operator", element: ProtectionStatus },
  { id: "backups", codename: "hades", label: "Backups", path: "/backups", icon: Archive, section: "DATA PROTECTION", minRole: "operator", element: Backups },
  { id: "schedules", codename: "chronos", label: "Schedules", path: "/schedules", icon: Timer, section: "DATA PROTECTION", minRole: "operator", element: Schedules },
  { id: "volume-groups", codename: "moirai", label: "Consistency groups", path: "/volume-groups", icon: Combine, section: "DATA PROTECTION", minRole: "operator", element: VolumeGroups },
  { id: "group-snapshots", codename: "pleiades", label: "Volume group snapshots", aka: "VolumeGroupSnapshot", path: "/group-snapshots", icon: Images, section: "DATA PROTECTION", minRole: "operator", element: GroupSnapshots },
  { id: "ransomware", codename: "argus", label: "Ransomware protection", aka: "WORM snapshot lock", path: "/ransomware", icon: ShieldAlert, section: "DATA PROTECTION", minRole: "operator", element: Ransomware },
  { id: "dr", codename: "styx", label: "Disaster recovery", path: "/dr", icon: GitBranch, section: "DATA PROTECTION", minRole: "admin", element: DR },

  { id: "cloud-databases", codename: "prometheus", label: "Source databases", aka: "DataBridge cloud databases", path: "/databridge/sources", icon: CloudCog, section: "DATABRIDGE", minRole: "operator", element: Sources },
  { id: "migration-plans", codename: "iris", label: "Migration plans", path: "/databridge/plans", icon: RouteIcon, section: "DATABRIDGE", minRole: "operator", element: Plans },
  { id: "edge-clusters", codename: "epimetheus", label: "Target databases", aka: "Edge DB clusters", path: "/databridge/edge-clusters", icon: DatabaseZap, section: "DATABRIDGE", minRole: "operator", element: EdgeClusters },
  { id: "replication", codename: "echo", label: "Replication", path: "/databridge/replication", icon: Radio, section: "DATABRIDGE", minRole: "operator", element: Replication },
  { id: "validation", codename: "astraea", label: "Validation", path: "/databridge/validation", icon: BadgeCheck, section: "DATABRIDGE", minRole: "operator", element: Validation },
  { id: "object-migrations", codename: "hyperion", label: "Object migrations", path: "/databridge/object", icon: CloudUpload, section: "DATABRIDGE", minRole: "operator", element: ObjectMigrations },

  { id: "alerts", codename: "hermes", label: "Alerts", path: "/alerts", icon: Bell, section: "OBSERVABILITY", minRole: "operator", pinned: true, shortcut: "A", element: Alerts },
  { id: "observatory", codename: "orrery", label: "Live performance", aka: "Observatory", path: "/observatory", icon: Orbit, section: "OBSERVABILITY", pinned: true, shortcut: "O", element: Observatory },
  { id: "metrics", codename: "helios", label: "Ceph metrics", aka: "Metrics", path: "/metrics-dashboard", icon: Gauge, section: "OBSERVABILITY", element: Metrics },
  { id: "ops-advisor", codename: "metis", label: "Advisor", aka: "Ops Advisor", path: "/ops-advisor", icon: BrainCircuit, section: "OBSERVABILITY", minRole: "operator", element: OpsAdvisor },
  { id: "activity", codename: "kairos", label: "Activity", path: "/activity", icon: Activity, section: "OBSERVABILITY", minRole: "operator", element: ActivityView },
  { id: "jobs", codename: "nike", label: "Jobs", path: "/jobs", icon: Clock, section: "OBSERVABILITY", minRole: "operator", pinned: true, shortcut: "J", element: Jobs },

  { id: "ceph", codename: "kraken", label: "Ceph", path: "/ceph", icon: Aperture, section: "INFRASTRUCTURE", minRole: "operator", pinned: true, shortcut: "C", element: Ceph },
  { id: "cluster", codename: "oracle", label: "Cluster topology", aka: "Cluster hosts OSDs", path: "/cluster", icon: Network, section: "INFRASTRUCTURE", minRole: "operator", element: Cluster },
  { id: "disks", codename: "vulcan", label: "Disk setup", aka: "Disks", path: "/disks", icon: Disc, section: "INFRASTRUCTURE", minRole: "admin", element: Disks },
  { id: "osd-replacement", codename: "asklepios", label: "Replace a disk", aka: "OSD replacement failed disk", path: "/osd-replacement", icon: Replace, section: "INFRASTRUCTURE", minRole: "admin", element: OsdReplacement },
  { id: "fast-storage", codename: "boreas", label: "Fast storage", path: "/fast-storage", icon: Zap, section: "INFRASTRUCTURE", minRole: "operator", element: FastStorage },
  { id: "backends", codename: "gaia", label: "Storage backends", aka: "Backends", path: "/backends", icon: Server, section: "INFRASTRUCTURE", minRole: "admin", element: Backends },
  { id: "kubernetes", codename: "talos", label: "Kubernetes", path: "/kubernetes", icon: Boxes, section: "INFRASTRUCTURE", minRole: "operator", element: Kubernetes },
  { id: "fleet", codename: "ananke", label: "All clusters", aka: "Fleet", path: "/fleet", icon: Globe, section: "INFRASTRUCTURE", minRole: "operator", element: Fleet },
  { id: "maintenance", codename: "hestia", label: "Maintenance", path: "/maintenance", icon: Wrench, section: "INFRASTRUCTURE", minRole: "operator", element: Maintenance },

  { id: "access", codename: "aegis", label: "Users and tokens", aka: "Access", path: "/access", icon: KeyRound, section: "GOVERNANCE", minRole: "admin", element: Access },
  { id: "tenants", codename: "athena", label: "Tenants", path: "/tenants", icon: Users, section: "GOVERNANCE", minRole: "admin", element: Tenants },
  { id: "policies", codename: "dike", label: "Policies", path: "/policies", icon: ShieldCheck, section: "GOVERNANCE", minRole: "admin", element: Policies },
  { id: "audit", codename: "themis", label: "Audit log", aka: "Audit", path: "/audit", icon: FileClock, section: "GOVERNANCE", minRole: "operator", element: Audit },
  { id: "settings", codename: "hestia-ui", label: "Settings", path: "/settings", icon: Settings, section: "GOVERNANCE", minRole: "admin", pinned: true, shortcut: "G", element: SettingsView },
  { id: "api-docs", codename: "hermes-docs", label: "API reference", aka: "API docs", path: "/api-docs", icon: BookOpen, section: "GOVERNANCE", element: ApiDocs },

  { id: "pool-detail", codename: "pool", label: "Pool", path: "/pools/:id", icon: Database, section: "STORAGE", minRole: "operator", hiddenFromNav: true, element: PoolDetail },
  { id: "review-detail", codename: "review", label: "Review", path: "/reviews/:id", icon: ClipboardCheck, section: "STORAGE", hiddenFromNav: true, element: ReviewDetail },
  { id: "plan-detail", codename: "plan", label: "Plan", path: "/databridge/plans/:id", icon: RouteIcon, section: "DATABRIDGE", minRole: "operator", hiddenFromNav: true, element: PlanDetail },
];

export const SPARK = Sparkles;

/** Nav-visible modules filtered by role. */
export function modulesForRole(actorLevel: number): NavModule[] {
  return MODULES.filter((m) => !m.hiddenFromNav && canModuleAccess(m, actorLevel));
}

export function canModuleAccess(m: NavModule, actorLevel: number): boolean {
  const min = m.minRole ?? "viewer";
  const need = min === "admin" ? 2 : min === "operator" ? 1 : 0;
  return actorLevel >= need;
}

export function pinnedModules(actorLevel: number): NavModule[] {
  return modulesForRole(actorLevel).filter((m) => m.pinned);
}

/** Role-filtered sections for the global nav flyouts and local nav. Overview is its own nav item. */
/** Launch pad groups: the home page stands alone ("Home"), then one group per section. */
export function launchPadGroups(modules: NavModule[]): { key: string; label: string; items: NavModule[] }[] {
  const home = modules.filter((m) => m.id === "overview");
  const groups = [
    { key: "HOME", label: "Home", items: home },
    ...SECTIONS.map((sec) => ({
      key: sec,
      label: SECTION_META[sec].short,
      items: modules.filter((m) => m.section === sec && m.id !== "overview"),
    })),
  ];
  return groups.filter((g) => g.items.length > 0);
}

export function navSections(actorLevel: number): { sec: SectionId; short: string; items: NavModule[] }[] {
  return SECTIONS.map((sec) => ({
    sec,
    short: SECTION_META[sec].short,
    items: modulesForRole(actorLevel).filter((m) => m.section === sec && m.id !== "overview"),
  })).filter((g) => g.items.length > 0);
}

/** Longest-prefix / param-route match for active nav item (h2kvm pattern). */
function pathMatchesModule(pathname: string, pattern: string): boolean {
  if (pattern === "/") return pathname === "/";
  if (!pattern.includes(":")) {
    return pathname === pattern || pathname.startsWith(`${pattern}/`);
  }
  const re = new RegExp(`^${pattern.replace(/:[^/]+/g, "[^/]+")}(?:/|$)`);
  return re.test(pathname);
}

function patternRank(pattern: string): number {
  const parts = pattern.split("/").filter(Boolean);
  const staticCount = parts.filter((p) => !p.startsWith(":")).length;
  return staticCount * 100 + parts.length;
}

export function activeModuleFromPath(pathname: string): NavModule | undefined {
  if (pathname === "/") return MODULES.find((m) => m.path === "/");
  let best: { m: NavModule; rank: number } | undefined;
  for (const m of MODULES) {
    if (m.path === "/") continue;
    if (pathMatchesModule(pathname, m.path)) {
      const rank = patternRank(m.path);
      if (!best || rank > best.rank) best = { m, rank };
    }
  }
  return best?.m;
}

export function navLabelForPath(pathname: string): string | undefined {
  return activeModuleFromPath(pathname)?.label;
}

export function moduleById(id: string): NavModule | undefined {
  return MODULES.find((m) => m.id === id);
}

/** Section → page crumbs for list views (detail pages add a third crumb). */
export function navCrumbs(moduleId: string): { label: string; to?: string }[] {
  const m = moduleById(moduleId);
  if (!m) return [];
  const sectionHome = MODULES.find((x) => x.section === m.section && !x.hiddenFromNav);
  const short = SECTION_META[m.section].short;
  if (!sectionHome || sectionHome.id === m.id) {
    return [{ label: short }, { label: m.label }];
  }
  return [
    { label: short, to: sectionHome.path },
    { label: m.label },
  ];
}

export function sectionForPath(pathname: string): SectionId | undefined {
  return activeModuleFromPath(pathname)?.section;
}

export const APP_ROUTES = MODULES.filter((m) => m.element);

/** Single-letter shortcuts for pinned modules visible at the current role. */
export function shortcutTargets(actorLevel: number): Map<string, string> {
  const out = new Map<string, string>();
  for (const m of pinnedModules(actorLevel)) {
    if (m.shortcut) out.set(m.shortcut.toLowerCase(), m.path);
  }
  return out;
}
