// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
// Reviewer hints for a submission. They block nothing (docs/AGENT_SANDBOX.md, "Rules").
import type { ChangeList, SubmissionState } from "../api/types";

/** A count is "many" at MANY entries, or at FEW when it is also half of everything listed. */
const MANY = 100;
const FEW = 10;

const isMany = (n: number, total: number) => n >= MANY || (n >= FEW && n * 2 >= total);

export function reviewWarnings({ total, summary }: Pick<ChangeList, "total" | "summary">): string[] {
  const out: string[] = [];
  if (isMany(summary.deleted, total)) out.push(`Mass deletion: ${summary.deleted} of ${total} changes delete a path.`);
  if (isMany(summary.modified, total)) out.push(`Many rewritten files: ${summary.modified} of ${total} changes modify an existing path.`);
  return out;
}

export function submissionKind(s: SubmissionState): "success" | "warning" | "danger" | "info" | "neutral" {
  return s === "published" ? "success" : s === "approved" ? "info" : s === "rejected" ? "danger" : s === "submitted" ? "warning" : "neutral";
}
