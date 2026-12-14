// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { screen } from "@testing-library/react";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import Tenants from "./Tenants";

describe("Tenants", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockResolvedValue({ data: [] } as never);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("renders without a live gateway", async () => {
    const { container } = renderView(<Tenants />);
    await flushQueries();
    expect(container).not.toBeEmptyDOMElement();
  });

  const tenant = { tenant_id: "acme", used_bytes: 100 * 1073741824, max_bytes: 0, volume_count: 3, max_volumes: 0 };
  const stub = (rate: number) =>
    vi.spyOn(http, "get").mockImplementation(((url: string) =>
      Promise.resolve({
        data:
          url === "/tenants"
            ? [tenant]
            : url === "/chargeback"
              ? { usd_per_gib_month: rate, tenants: [{ tenant_id: "acme", estimated_usd_month: 100 * rate }] }
              : [],
      })) as never);

  it("shows the estimated monthly cost when a price is configured", async () => {
    stub(0.08);
    renderView(<Tenants />);
    expect(await screen.findByRole("columnheader", { name: "Est. cost / month" })).toBeInTheDocument();
    expect(await screen.findByText("$8.00")).toBeInTheDocument();
  });

  it("hides the cost column when no price is configured", async () => {
    stub(0);
    renderView(<Tenants />);
    expect(await screen.findByText("acme")).toBeInTheDocument();
    expect(screen.queryByRole("columnheader", { name: "Est. cost / month" })).toBeNull();
  });
});
