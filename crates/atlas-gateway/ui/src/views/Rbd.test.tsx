// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { screen } from "@testing-library/react";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import Rbd, { qosQuery } from "./Rbd";

const GiB = 1024 * 1024 * 1024;

describe("Rbd", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockResolvedValue({ data: [] } as never);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("renders without a live gateway", async () => {
    const { container } = renderView(<Rbd />);
    await flushQueries();
    expect(container).not.toBeEmptyDOMElement();
  });

  it("shows usage only for images the volume inventory measures", async () => {
    vi.spyOn(http, "get").mockImplementation(((url: string) =>
      Promise.resolve({
        data: url.startsWith("/rbd-images")
          ? { pool: "rbd-nvme-prod", images: ["tracked", "untracked"] }
          : url === "/volumes"
            ? [{ id: "v1", name: "v1", backend_native_id: "rbd:rbd-nvme-prod/tracked", size_bytes: 4 * GiB, used_bytes: GiB }]
            : [],
      })) as never);
    renderView(<Rbd />);
    expect(await screen.findByText("1.0 GiB · 25%")).toBeInTheDocument();
    const untracked = screen.getByText("untracked").closest("tr")!;
    expect(untracked.querySelector(".at-mini")).toBeNull();
  });

  it("offers to create an image in an empty pool", async () => {
    vi.spyOn(http, "get").mockImplementation(((url: string) =>
      Promise.resolve({ data: url.startsWith("/rbd-images") ? { pool: "rbd-nvme-prod", images: [] } : [] })) as never);
    renderView(<Rbd />);
    expect(await screen.findByRole("heading", { name: "No RBD images in this pool." })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Create image" })).toBeInTheDocument();
  });

  it("opens on the pool the gateway treats as default", async () => {
    const get = vi.spyOn(http, "get").mockImplementation(((url: string) =>
      Promise.resolve({ data: url.startsWith("/rbd-images") ? { pool: "replicapool", images: ["a"] } : [] })) as never);
    renderView(<Rbd />);
    expect(await screen.findByText("Images in replicapool")).toBeInTheDocument();
    expect(screen.getByRole("combobox", { name: "Pool" })).toHaveValue("replicapool");
    expect(get.mock.calls.map((c) => c[0]).filter((u) => String(u).startsWith("/rbd-images"))).toEqual(["/rbd-images"]);
  });
});

describe("qosQuery", () => {
  it("converts MiB/s to bytes and leaves empty fields out", () => {
    expect(qosQuery("500", "")).toBe("iops=500");
    expect(qosQuery("", "2")).toBe("bps=2097152");
    expect(qosQuery("100", "1")).toBe("iops=100&bps=1048576");
  });
  it("keeps 0 so a cap can be cleared", () => {
    expect(qosQuery("0", "0")).toBe("iops=0&bps=0");
  });
  it("returns null when nothing is entered", () => {
    expect(qosQuery("", " ")).toBeNull();
  });
});
