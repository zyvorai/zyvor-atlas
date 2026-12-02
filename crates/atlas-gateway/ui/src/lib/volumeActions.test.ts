// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { describe, expect, it } from "vitest";
import type { StorageVolume } from "../api/types";
import { ROLE_ADMIN, ROLE_OPERATOR } from "./auth";
import { deleteNeedsAdmin, needsKubernetes, noSizeLimit, volumeActions } from "./volumeActions";

const volume = (over: Partial<StorageVolume>): StorageVolume => ({
  id: "vol_1",
  name: "v",
  kind: "block",
  size_bytes: 1,
  state: "available",
  health: "ok",
  ...over,
});
const claim = volume({ pvc_name: "data", kubernetes_namespace: "default" });
const nativeBlock = volume({ id: "vol_native_abc" });
const nativeFs = volume({ id: "vol_native_fs_abc", kind: "filesystem" });
const export_ = volume({ kind: "filesystem", backend_native_id: "nfs01:/exports" });

describe("volumeActions", () => {
  it("offers a claim everything", () => {
    expect(volumeActions(claim, ROLE_ADMIN)).toEqual({ snapshot: true, expand: true, schedule: true, remove: true });
  });

  it("offers a native block volume no schedule", () => {
    expect(volumeActions(nativeBlock, ROLE_ADMIN)).toEqual({ snapshot: true, expand: true, schedule: false, remove: true });
  });

  it("offers a native filesystem neither expand nor schedule", () => {
    expect(volumeActions(nativeFs, ROLE_ADMIN)).toEqual({ snapshot: true, expand: false, schedule: false, remove: true });
    expect(noSizeLimit(nativeFs)).toBe(true);
    expect(noSizeLimit(nativeBlock)).toBe(false);
  });

  it("offers nothing on a volume the gateway cannot write to", () => {
    expect(volumeActions(export_, ROLE_ADMIN)).toEqual({ snapshot: false, expand: false, schedule: false, remove: false });
  });

  it("keeps delete for admins", () => {
    expect(volumeActions(claim, ROLE_OPERATOR).remove).toBe(false);
    expect(volumeActions(claim, ROLE_OPERATOR).snapshot).toBe(true);
  });
});

describe("deleteNeedsAdmin", () => {
  it("flags a deletable volume for a non-admin only", () => {
    expect(deleteNeedsAdmin(claim, ROLE_OPERATOR)).toBe(true);
    expect(deleteNeedsAdmin(nativeBlock, ROLE_OPERATOR)).toBe(true);
    expect(deleteNeedsAdmin(claim, ROLE_ADMIN)).toBe(false);
  });
  it("does not offer what the gateway could not delete anyway", () => {
    expect(deleteNeedsAdmin(export_, ROLE_OPERATOR)).toBe(false);
  });
});

describe("needsKubernetes", () => {
  it("is true only for a claim that is not atlas-native", () => {
    expect(needsKubernetes(claim)).toBe(true);
    expect(needsKubernetes(nativeBlock)).toBe(false);
    expect(needsKubernetes(export_)).toBe(false);
  });
});
