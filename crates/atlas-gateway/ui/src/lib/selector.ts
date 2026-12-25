// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0

/** `app=db, tier=data` as a label map; the gateway validates each label. */
export function parseSelector(text: string): Record<string, string> {
  return Object.fromEntries(
    text.split(",").map((pair) => {
      const [k, v = ""] = pair.split("=");
      return [k.trim(), v.trim()];
    }),
  );
}
