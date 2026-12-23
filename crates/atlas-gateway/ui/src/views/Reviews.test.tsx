// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import Reviews from "./Reviews";

const sub = {
  id: "sub_1",
  workspace_id: "ws_1",
  workspace_name: "agent-run",
  tenant_id: "default",
  state: "submitted",
  summary: "Fixed the report",
  submitted_by: "agent-7",
  decided_by: null,
  decision_reason: null,
  published_volume_id: null,
  created_at: "2026-12-01T00:00:00Z",
  decided_at: null,
};

describe("Reviews", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockResolvedValue({ data: [] } as never);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("renders without a live gateway", async () => {
    const { container } = renderView(<Reviews />);
    await flushQueries();
    expect(container).not.toBeEmptyDOMElement();
  });

  it("lists submissions and filters by state on the server", async () => {
    const get = vi.spyOn(http, "get").mockResolvedValue({ data: [sub] } as never);
    renderView(<Reviews />);
    expect(await screen.findByText("agent-run")).toBeInTheDocument();
    expect(screen.getByText("1 waiting for review.")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "approved" }));
    await waitFor(() => expect(get).toHaveBeenCalledWith("/submissions?state=approved"));
  });

  it("shows the gateway's error", async () => {
    vi.spyOn(http, "get").mockRejectedValue({ response: { status: 403, data: { error: { message: "operator role required" } } } });
    renderView(<Reviews />);
    expect(await screen.findByText("operator role required", { exact: false }, { timeout: 5000 })).toBeInTheDocument();
  });
});
