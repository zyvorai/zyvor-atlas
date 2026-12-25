// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen } from "@testing-library/react";
import { renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import OsdReplacement from "./OsdReplacement";

const running = { id: "osdr_1", osd_id: 3, host: "node02", devices: ["nvme1n1"], device_ids: [], stage: "purge", active: true };
const next = { step: "purge", kind: "destructive", summary: "Atlas purges it.", commands: [], confirm_phrase: "purge osd.3" };

function serve(ready: boolean) {
  vi.spyOn(http, "get").mockImplementation(((url: string) =>
    Promise.resolve({
      data: url === "/osd-replacements" ? [running] : { ...running, next, check: { ready, reason: ready ? undefined : "not safe to destroy" } },
    })) as never);
}

describe("OsdReplacement", () => {
  beforeEach(() => {
    stubFetch();
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("keeps the step disabled while Ceph refuses, even with the phrase typed", async () => {
    serve(false);
    renderView(<OsdReplacement />);
    fireEvent.change(await screen.findByLabelText("Confirmation"), { target: { value: "purge osd.3" } });
    expect(screen.getByRole("button", { name: "Continue" })).toBeDisabled();
    expect(screen.getByText("not safe to destroy")).toBeInTheDocument();
  });

  it("needs the exact typed phrase", async () => {
    serve(true);
    const post = vi.spyOn(http, "post").mockResolvedValue({ data: {} } as never);
    renderView(<OsdReplacement />);
    const input = await screen.findByLabelText("Confirmation");
    const go = screen.getByRole("button", { name: "Continue" });
    fireEvent.change(input, { target: { value: "purge" } });
    expect(go).toBeDisabled();
    fireEvent.change(input, { target: { value: "purge osd.3" } });
    fireEvent.click(go);
    expect(post).toHaveBeenCalledWith("/osd-replacements/osdr_1/advance", { step: "purge", confirm: "purge osd.3" });
  });
});
