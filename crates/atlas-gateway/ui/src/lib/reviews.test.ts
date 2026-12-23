// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { describe, expect, it } from "vitest";
import { reviewWarnings } from "./reviews";

const list = (over: Partial<{ created: number; modified: number; deleted: number; renamed: number }>) => {
  const summary = { created: 0, modified: 0, deleted: 0, renamed: 0, ...over };
  return { summary, total: summary.created + summary.modified + summary.deleted + summary.renamed };
};

describe("reviewWarnings", () => {
  it("stays quiet on a small change", () => {
    expect(reviewWarnings(list({ created: 3, modified: 9, deleted: 9 }))).toEqual([]);
  });

  it("flags many deletions, by count or by share", () => {
    expect(reviewWarnings(list({ created: 1000, deleted: 100 }))).toEqual([expect.stringContaining("Mass deletion")]);
    expect(reviewWarnings(list({ created: 5, deleted: 10 }))).toEqual([expect.stringContaining("Mass deletion")]);
    expect(reviewWarnings(list({ created: 500, deleted: 99 }))).toEqual([]);
  });

  it("flags many rewritten files", () => {
    expect(reviewWarnings(list({ modified: 120 }))).toEqual([expect.stringContaining("Many rewritten files")]);
  });
});
