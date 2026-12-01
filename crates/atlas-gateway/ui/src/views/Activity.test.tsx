// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { screen } from "@testing-library/react";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import Activity from "./Activity";

describe("Activity", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockResolvedValue({ data: [] } as never);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("renders without a live gateway", async () => {
    const { container } = renderView(<Activity />);
    await flushQueries();
    expect(container).not.toBeEmptyDOMElement();
  });

  it("says why it has nothing to show when the gateway refuses", async () => {
    vi.spyOn(http, "get").mockRejectedValue({ response: { status: 403, data: { error: { message: "operator role required" } } } });
    renderView(<Activity />);
    expect(await screen.findByText("Couldn't load activity.", { exact: false }, { timeout: 5000 })).toBeInTheDocument();
    expect(screen.getByText("operator role required", { exact: false })).toBeInTheDocument();
  });
});
