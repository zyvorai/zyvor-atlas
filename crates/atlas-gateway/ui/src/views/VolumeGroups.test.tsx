// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { screen } from "@testing-library/react";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import VolumeGroups from "./VolumeGroups";

describe("VolumeGroups", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockResolvedValue({ data: [] } as never);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("renders without a live gateway", async () => {
    const { container } = renderView(<VolumeGroups />);
    await flushQueries();
    expect(container).not.toBeEmptyDOMElement();
  });

  it("lists groups with their image and snapshot counts", async () => {
    vi.spyOn(http, "get").mockImplementation(((url: string) =>
      Promise.resolve({
        data: url === "/volume-groups"
          ? [{ id: "vg1", tenant_id: "t", name: "billing-db", pool: "rbd-nvme-prod", members: 2, snapshots: 3, created_at: "2026-12-01T00:00:00Z" }]
          : [],
      })) as never);
    renderView(<VolumeGroups />);
    const row = (await screen.findByText("billing-db")).closest("tr")!;
    expect(row).toHaveTextContent("rbd-nvme-prod");
    expect(row).toHaveTextContent("2");
    expect(row).toHaveTextContent("3");
  });

  it("explains an empty list", async () => {
    renderView(<VolumeGroups />);
    expect(await screen.findByRole("heading", { name: "No consistency groups yet" })).toBeInTheDocument();
  });
});
