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
  return {
    snapshot: isNative(v) || claim,
    expand: isNative(v) ? v.kind === "block" : claim,
    schedule: !!v.pvc_name,
    remove: roleLevel >= ROLE_ADMIN && (isNative(v) || claim),
  };
}

/** Native filesystems have no size limit: `size_bytes` is only the sum of their file sizes. */
export const noSizeLimit = (v: StorageVolume) => isNative(v) && v.kind === "filesystem";
