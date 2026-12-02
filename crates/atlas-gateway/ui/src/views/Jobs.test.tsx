// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { fireEvent, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import Jobs from "./Jobs";

const job = (id: string, state: string, progress_percent: number) => ({
  id,
  state,
  progress_percent,
  job_type: "volume.create",
  requested_by: "admin",
  tenant_id: "t",
});

describe("Jobs", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockResolvedValue({ data: [] } as never);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("renders without a live gateway", async () => {
    const { container } = renderView(<Jobs />);
    await flushQueries();
    expect(container).not.toBeEmptyDOMElement();
  });

  it("colours progress by state from the theme, with the value exposed", async () => {
    vi.spyOn(http, "get").mockResolvedValue({
      data: [job("job_a", "failed", 60), job("job_b", "succeeded", 100)],
    } as never);
    renderView(<Jobs />);
    const bar = await screen.findByRole("progressbar", { name: "job_a progress" });
    expect(bar).toHaveAttribute("aria-valuenow", "60");
    expect(bar).toHaveAttribute("data-state", "failed");
    expect(screen.getByRole("progressbar", { name: "job_b progress" })).toHaveAttribute("data-state", "succeeded");
    // Only the width is inline; every colour comes from the stylesheet.
    expect((bar.firstElementChild as HTMLElement).getAttribute("style")).toBe("width: 60%;");
  });
});

describe("Jobs paging", () => {
  const rows = (n: number, from = 0) => Array.from({ length: n }, (_, i) => job(`job_${from + i}`, "succeeded", 100));
  beforeEach(() => stubFetch());
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("asks for the first page and treats the gateway total as a floor", async () => {
    const get = vi.spyOn(http, "get").mockResolvedValue({ data: rows(100), headers: { "x-total-count": "100" } } as never);
    renderView(<Jobs />);
    expect(await screen.findByText("1-100 of 100+")).toBeInTheDocument();
    expect(get.mock.calls.some(([u]) => u === "/jobs?limit=100&offset=0")).toBe(true);
    expect(screen.getByRole("button", { name: "Next page" })).toBeEnabled();
  });

  it("loads the next page on Next", async () => {
    const get = vi.spyOn(http, "get").mockImplementation(((u: string) =>
      Promise.resolve(
        u.includes("offset=100")
          ? { data: rows(20, 100), headers: { "x-total-count": "120" } }
          : { data: rows(100), headers: { "x-total-count": "100" } },
      )) as never);
    renderView(<Jobs />);
    fireEvent.click(await screen.findByRole("button", { name: "Next page" }));
    expect(await screen.findByText("101-120 of 120")).toBeInTheDocument();
    expect(get.mock.calls.some(([u]) => u === "/jobs?limit=100&offset=100")).toBe(true);
    expect(screen.getByRole("button", { name: "Next page" })).toBeDisabled();
  });

  it("shows no pager when the gateway sends no total", async () => {
    vi.spyOn(http, "get").mockResolvedValue({ data: rows(5) } as never);
    renderView(<Jobs />);
    await screen.findByText("job_0");
    expect(screen.queryByRole("navigation", { name: "Jobs pages" })).not.toBeInTheDocument();
  });
});
