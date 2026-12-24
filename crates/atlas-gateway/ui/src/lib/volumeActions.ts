// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import type { StorageVolume } from "../api/types";
import { ROLE_ADMIN } from "./auth";

const isNative = (v: StorageVolume) => v.id.startsWith("vol_native_");

/** What the gateway can do with a volume for this role. It refuses the rest, so the console does not
 *  offer it: writes need an atlas-native volume or a Kubernetes claim, schedules need a claim,
 *  native filesystems have no size to expand, and only an admin deletes. */
export function volumeActions(v: StorageVolume, roleLevel: number) {
  const claim = !!(v.pvc_name && v.kubernetes_namespace);
  // Nothing to copy or grow until the claim has bound; it can still be deleted.
  const ready = v.state !== "creating";
  return {
    snapshot: ready && (isNative(v) || claim),
    expand: ready && (isNative(v) ? v.kind === "block" : claim),
    schedule: ready && !!v.pvc_name,
    remove: roleLevel >= ROLE_ADMIN && (isNative(v) || claim),
  };
}

/** Native filesystems have no size limit: `size_bytes` is only the sum of their file sizes. */
export const noSizeLimit = (v: StorageVolume) => isNative(v) && v.kind === "filesystem";

export const ADMIN_ONLY_DELETE = "Only an admin can delete volumes. Ask an admin, or sign in as an admin.";

/** The volume could be deleted, but not by this role: the console shows the button disabled with the
 *  reason rather than leaving it out, so an operator learns why it is missing. */
export const deleteNeedsAdmin = (v: StorageVolume, roleLevel: number) =>
  roleLevel < ROLE_ADMIN && (isNative(v) || !!(v.pvc_name && v.kubernetes_namespace));

/** Volumes whose writes go through Kubernetes (a claim that is not atlas-native). */
export const needsKubernetes = (v: StorageVolume) => !isNative(v) && !!(v.pvc_name && v.kubernetes_namespace);
