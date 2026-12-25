// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import { ROLE_ADMIN, ROLE_VIEWER } from "../lib/auth";
import { useUi } from "../store/ui";
import { ConfirmHost } from "../ui/confirm";
import { Backends, Cluster, Kubernetes, Metrics, Policies } from "./Simple";

const TiB = 1024 ** 4;

function route(url: string) {
  const data =
    url === "/clusters"
      ? [
          { id: "c1", backend_id: "bkd_ceph_lab", name: "lab", health: "ok" },
          { id: "c2", backend_id: "bkd_zfs", name: "zfs", health: "ok" },
        ]
      : url === "/backends/summary"
        ? [
            { backend_id: "bkd_ceph_lab", backend_type: "ceph", raw_capacity_bytes: 10 * TiB, used_capacity_bytes: 8 * TiB, clusters: 1, volumes: 7 },
            { backend_id: "bkd_zfs", backend_type: "zfs", raw_capacity_bytes: 0, used_capacity_bytes: 0, clusters: 1, volumes: 0 },
          ]
        : url === "/backends"
          ? [{ id: "bkd_ceph_lab", name: "lab", backend_type: "ceph", mode: "real", status: "active" }]
          : url === "/pools"
            ? [
                // Ceph reports available space in max_bytes; ZFS reports the pool's total size.
                { id: "p1", cluster_id: "c1", name: "rbd-a", kind: "rbd", used_bytes: 40 * TiB, max_bytes: 5 * TiB, health: "ok" },
                { id: "p2", cluster_id: "c2", name: "tank", kind: "zpool", used_bytes: 3 * TiB, max_bytes: 4 * TiB, health: "ok" },
              ]
            : [];
  return Promise.resolve({ data });
}

describe("Simple views", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockResolvedValue({ data: [] } as never);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it.each([
    ["Policies", Policies],
    ["Backends", Backends],
    ["Kubernetes", Kubernetes],
    ["Cluster", Cluster],
    ["Metrics", Metrics],
  ] as const)("%s renders without a live gateway", async (_name, View) => {
    const { container } = renderView(<View />);
    await flushQueries();
    expect(container).not.toBeEmptyDOMElement();
  });

  it("Kubernetes explains a failed StorageClass read and offers a retry", async () => {
    vi.spyOn(http, "get").mockRejectedValue({
      response: { data: { error: { message: "no kubernetes cluster attached" } } },
    } as never);
    renderView(<Kubernetes />);
    await screen.findByRole("button", { name: "Retry" });
    expect(screen.getByText(/could not read StorageClasses/)).toBeInTheDocument();
    expect(screen.getByText(/no kubernetes cluster attached\. Give the gateway a kubeconfig/)).toBeInTheDocument();
  });

  it("Cluster reports the worst health and every reporting cluster's capacity", async () => {
    const clusters = [
      { id: "n", backend_id: "bkd_native", name: "native", health: "ok", raw_capacity_bytes: null, used_capacity_bytes: null },
      { id: "c1", backend_id: "bkd_ceph_lab", name: "ceph-lab", health: "warn", raw_capacity_bytes: 10 * TiB, used_capacity_bytes: 4 * TiB },
      { id: "z", backend_id: "bkd_zfs", name: "zfs", health: "ok", raw_capacity_bytes: 2 * TiB, used_capacity_bytes: 1 * TiB },
    ];
    vi.spyOn(http, "get").mockImplementation(((url: string) =>
      Promise.resolve({ data: url === "/clusters" ? clusters : [] })) as never);
    const { container } = renderView(<Cluster />);
    await screen.findByText(/3 clusters · health warn \(ceph-lab\)/);
    expect(container).not.toHaveTextContent("health ok");
    expect(container).toHaveTextContent("12.0 TiB");
    expect(container).toHaveTextContent("used 5.0 TiB · 2 of 3 clusters report");
  });

  it("Cluster focuses the cluster named in ?cluster= and ignores an unknown one", async () => {
    vi.spyOn(http, "get").mockImplementation(route as never);
    const first = renderView(<Cluster />, "/cluster?cluster=c2");
    await screen.findByText(/zfs · health ok · 1 pool/);
    expect(screen.getByText("tank")).toBeInTheDocument();
    expect(screen.queryByText("rbd-a")).toBeNull();
    const row = screen.getAllByText("zfs").map((e) => e.closest("tr")).find((r) => r?.classList.contains("selected"));
    expect(row).toBeTruthy();
    expect(screen.getByRole("button", { name: "Show all clusters" })).toBeInTheDocument();
    first.unmount();

    renderView(<Cluster />, "/cluster?cluster=nope%20%00%25");
    await screen.findByText(/2 clusters · health ok/);
    expect(screen.getByText("rbd-a")).toBeInTheDocument();
    expect(screen.getByText("tank")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Show all clusters" })).toBeNull();
  });

  it("Cluster never presents Ceph's available space as a pool's maximum", async () => {
    vi.spyOn(http, "get").mockImplementation(route as never);
    renderView(<Cluster />);
    const ceph = (await screen.findByText("rbd-a")).closest("tr")!;
    const table = ceph.closest("table")!;
    const headers = within(table).getAllByRole("columnheader").map((h) => h.textContent);
    expect(headers).toEqual(["Name", "Kind", "Used", "Total", "Available", "Fill", "Health"]);
    const cells = (row: HTMLElement) => within(row).getAllByRole("cell").map((c) => c.textContent);
    await vi.waitFor(() =>
      expect(cells(ceph).slice(2, 6)).toEqual(["40.0 TiB", "—", "5.0 TiB", "—"]),
    );
    expect(cells(screen.getByText("tank").closest("tr")!).slice(2, 6)).toEqual(["3.0 TiB", "4.0 TiB", "—", "75%"]);
  });

  it("Backends draws used of total and leaves an unsurveyed backend unfilled", async () => {
    vi.spyOn(http, "get").mockImplementation(route as never);
    renderView(<Backends />);
    const list = await screen.findByRole("list", { name: "Backend capacity" });
    expect(within(list).getByText("80%")).toBeInTheDocument();
    expect(within(list).getByText("Fill unknown")).toBeInTheDocument();
    expect(await screen.findByRole("columnheader", { name: "Volumes" })).toBeInTheDocument();
    expect(screen.getByText("7")).toBeInTheDocument();
  });
});

describe("Backends actions", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockImplementation(route as never);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    useUi.setState({ roleLevel: 0 });
  });

  it("discovers the chosen backend and removes it after confirmation", async () => {
    useUi.setState({ roleLevel: ROLE_ADMIN });
    const send = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    renderView(
      <>
        <Backends />
        <ConfirmHost />
      </>,
    );
    fireEvent.click(await screen.findByRole("button", { name: "Discover bkd_ceph_lab" }));
    await waitFor(() =>
      expect(send).toHaveBeenCalledWith({ method: "post", url: "/backends/bkd_ceph_lab/discover", data: null }),
    );
    // The summary lists 7 volumes, so removal has to purge their inventory rows.
    await screen.findByText("7");
    fireEvent.click(screen.getByRole("button", { name: "Remove backend bkd_ceph_lab" }));
    fireEvent.click(screen.getByRole("button", { name: "Remove" }));
    await waitFor(() =>
      expect(send).toHaveBeenCalledWith({ method: "delete", url: "/backends/bkd_ceph_lab?purge=true", data: null }),
    );
  });

  it("adds a backend", async () => {
    useUi.setState({ roleLevel: ROLE_ADMIN });
    const send = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    renderView(<Backends />);
    fireEvent.click(await screen.findByRole("button", { name: "Add backend" }));
    fireEvent.change(screen.getByLabelText("Name"), { target: { value: "lab2" } });
    fireEvent.click(screen.getByRole("button", { name: "Add" }));
    await waitFor(() =>
      expect(send).toHaveBeenCalledWith({
        method: "post",
        url: "/backends",
        data: { name: "lab2", backend_type: "ceph", mode: "external" },
      }),
    );
  });

  it("offers a viewer no actions", async () => {
    useUi.setState({ roleLevel: ROLE_VIEWER });
    renderView(<Backends />);
    await screen.findByRole("columnheader", { name: "Volumes" });
    expect(screen.queryByRole("button", { name: "Add backend" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Discover bkd_ceph_lab" })).not.toBeInTheDocument();
  });
});
