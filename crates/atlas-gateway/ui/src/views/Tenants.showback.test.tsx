// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { screen } from "@testing-library/react";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import Tenants from "./Tenants";

const tenant = { tenant_id: "acme", used_bytes: 100 * 1073741824, max_bytes: 0, volume_count: 3, max_volumes: 0 };

describe("Tenants showback errors", () => {
  beforeEach(() => stubFetch());
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("keeps the quota table and drops the cost column when /chargeback fails", async () => {
    vi.spyOn(http, "get").mockImplementation(((url: string) =>
      url === "/chargeback"
        ? Promise.reject({ response: { status: 500, data: { error: { message: "pricing backend down" } } } })
        : Promise.resolve({ data: url === "/tenants" ? [tenant] : [] })) as never);
    renderView(<Tenants />);
    expect(await screen.findByText("acme")).toBeInTheDocument();
    await flushQueries();
    expect(screen.queryByRole("columnheader", { name: "Est. cost / month" })).toBeNull();
    expect(screen.queryByText(/NaN|undefined/)).toBeNull();
    expect(screen.queryByText("Could not load tenants.")).toBeNull();
  });

  it("shows a load error, not a blank page, when /tenants fails", async () => {
    vi.spyOn(http, "get").mockImplementation(((url: string) =>
      Promise.reject({ response: { status: 500, data: { error: { message: "tenant store down" } } }, url })) as never);
    const { container } = renderView(<Tenants />);
    expect(await screen.findByText("Could not load tenants.")).toBeInTheDocument();
    expect(await screen.findByRole("alert")).toHaveTextContent("tenant store down");
    expect(container).not.toBeEmptyDOMElement();
  });
});
