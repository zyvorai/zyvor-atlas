// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, within } from "@testing-library/react";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import { useUi } from "../store/ui";
import { ROLE_ADMIN, ROLE_OPERATOR } from "../lib/auth";
import Volumes from "./Volumes";

const MiB = 1024 * 1024;
const GiB = 1024 * MiB;

const volumes = [
  { id: "v1", name: "bravo", kind: "block", size_bytes: 2 * GiB, used_bytes: null, state: "bound", health: "ok", pvc_name: "bravo", kubernetes_namespace: "default" },
  { id: "v2", name: "alpha", kind: "block", size_bytes: 3 * GiB, used_bytes: 1.5 * GiB, state: "bound", health: "ok", pvc_name: "alpha", kubernetes_namespace: "default" },
];

function stubVolumes() {
  vi.spyOn(http, "get").mockImplementation(((url: string) =>
    Promise.resolve({ data: url.startsWith("/volumes?") ? volumes : [] })) as never);
}

/** Volume names in table order. */
const names = () =>
  screen
    .getAllByRole("row")
    .slice(1)
    .map((r) => within(r).getAllByRole("cell")[1].textContent);

describe("Volumes", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockResolvedValue({ data: [] } as never);
    useUi.setState({ roleLevel: ROLE_ADMIN });
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("renders without a live gateway", async () => {
    const { container } = renderView(<Volumes />);
    await flushQueries();
    expect(container).not.toBeEmptyDOMElement();
  });

  it("offers to create a volume when there are none", async () => {
    renderView(<Volumes />);
    expect(await screen.findByRole("heading", { name: "No volumes yet" })).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Create volume" }));
    expect(screen.getByRole("dialog", { name: "Create volume" })).toBeInTheDocument();
  });

  it("sends the typed namespace where the gateway reads it", async () => {
    const request = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    renderView(<Volumes />);
    fireEvent.click(await screen.findByRole("button", { name: "Create volume" }));
    const dialog = screen.getByRole("dialog", { name: "Create volume" });
    expect(within(dialog).getByLabelText("Namespace")).toHaveValue("default");
    fireEvent.change(within(dialog).getByLabelText("Name"), { target: { value: "data" } });
    fireEvent.change(within(dialog).getByLabelText("Namespace"), { target: { value: "team-a" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Create" }));
    await flushQueries();
    expect(request).toHaveBeenCalledWith({
      method: "post",
      url: "/volumes",
      data: expect.objectContaining({ name: "data", kubernetes: { namespace: "team-a" } }),
    });
    expect(request.mock.calls[0][0].data).not.toHaveProperty("namespaces");
  });

  it("sorts from real header buttons and says which way", async () => {
    stubVolumes();
    renderView(<Volumes />);
    await screen.findByRole("button", { name: "alpha" });
    expect(names()).toEqual(["alpha", "bravo"]);
    expect(screen.getByRole("columnheader", { name: "Name" })).toHaveAttribute("aria-sort", "ascending");

    // A native button is focusable and fires click on Enter and Space.
    const size = screen.getByRole("button", { name: "Size" });
    expect(size.tagName).toBe("BUTTON");
    fireEvent.click(size);
    expect(names()).toEqual(["bravo", "alpha"]);
    expect(screen.getByRole("columnheader", { name: "Size" })).toHaveAttribute("aria-sort", "ascending");
    expect(screen.getByRole("columnheader", { name: "Name" })).not.toHaveAttribute("aria-sort");
    fireEvent.click(size);
    expect(names()).toEqual(["alpha", "bravo"]);
    expect(screen.getByRole("columnheader", { name: "Size" })).toHaveAttribute("aria-sort", "descending");
    for (const label of ["Name", "Kind", "State"]) {
      expect(screen.getByRole("button", { name: label })).toBeInTheDocument();
    }
  });

  it("closes the filter popover on Escape and hands focus back", async () => {
    renderView(<Volumes />);
    await flushQueries();
    const trigger = screen.getByRole("button", { name: /^Filters/ });
    expect(trigger).toHaveAttribute("aria-expanded", "false");
    fireEvent.click(trigger);
    const panel = screen.getByRole("dialog", { name: "Filters" });
    const tenant = within(panel).getByPlaceholderText("Any tenant");
    tenant.focus();
    fireEvent.keyDown(tenant, { key: "Escape" });
    expect(screen.queryByRole("dialog", { name: "Filters" })).not.toBeInTheDocument();
    expect(trigger).toHaveAttribute("aria-expanded", "false");
    expect(trigger).toHaveFocus();
  });

  it("keeps the filter popover open for presses inside it and closes it for presses outside", async () => {
    renderView(<Volumes />);
    await flushQueries();
    fireEvent.click(screen.getByRole("button", { name: /^Filters/ }));
    const panel = screen.getByRole("dialog", { name: "Filters" });
    const block = within(panel).getByRole("button", { name: "block" });
    fireEvent.pointerDown(block);
    fireEvent.click(block);
    expect(block).toHaveAttribute("aria-pressed", "true");
    expect(screen.getByRole("button", { name: /^Filters/ })).toHaveTextContent("1");
    fireEvent.pointerDown(document.body);
    expect(screen.queryByRole("dialog", { name: "Filters" })).not.toBeInTheDocument();
  });

  it("draws a usage bar only for usage that was reported", async () => {
    stubVolumes();
    renderView(<Volumes />);
    const alpha = (await screen.findByRole("button", { name: "alpha" })).closest("tr")!;
    const bravo = screen.getByRole("button", { name: "bravo" }).closest("tr")!;
    expect(alpha).toHaveTextContent("1.5 GiB · 50%");
    expect(alpha.querySelector(".at-mini")).not.toBeNull();
    expect(bravo.querySelector(".at-mini")).toBeNull();
    expect(bravo).toHaveTextContent("—");
  });

  it("opens the details panel from the volume name", async () => {
    stubVolumes();
    renderView(<Volumes />);
    fireEvent.click(await screen.findByRole("button", { name: "bravo" }));
    const drawer = screen.getByRole("dialog", { name: "bravo" });
    expect(
      within(drawer).getByRole("img", { name: /Volume usage: 2 GiB total · usage not reported/ }),
    ).toBeInTheDocument();
  });

  it("shows an operator a disabled delete that says an admin is needed", async () => {
    stubVolumes();
    useUi.setState({ roleLevel: ROLE_OPERATOR });
    renderView(<Volumes />);
    const alpha = (await screen.findByRole("button", { name: "alpha" })).closest("tr")!;
    const del = within(alpha).getByRole("button", { name: "Delete" });
    expect(del).toBeDisabled();
    expect(del).toHaveAttribute("title", expect.stringContaining("Only an admin"));
    expect(within(alpha).getByRole("button", { name: "Expand" })).toBeInTheDocument();
    fireEvent.click(within(alpha).getByRole("checkbox"));
    expect(screen.queryByRole("button", { name: "Delete selected" })).not.toBeInTheDocument();
  });

  it("shows a native filesystem as unlimited, without actions that would fail", async () => {
    vi.spyOn(http, "get").mockImplementation(((url: string) =>
      Promise.resolve({
        data:
          url.startsWith("/volumes?")
            ? [{ id: "vol_native_fs_1", name: "share", kind: "filesystem", size_bytes: 0, used_bytes: 0, state: "available", health: "ok" }]
            : [],
      })) as never);
    renderView(<Volumes />);
    const row = (await screen.findByRole("button", { name: "share" })).closest("tr")!;
    expect(within(row).getByText("No limit")).toBeInTheDocument();
    expect(within(row).getByRole("button", { name: "Snapshot" })).toBeInTheDocument();
    expect(within(row).queryByRole("button", { name: "Expand" })).not.toBeInTheDocument();
    expect(within(row).queryByRole("button", { name: "Schedule" })).not.toBeInTheDocument();
  });

  it("creates a native filesystem on the native backend without asking for a size", async () => {
    vi.spyOn(http, "get").mockImplementation(((url: string) =>
      Promise.resolve({ data: url === "/backends" ? [{ id: "bkd_native", backend_type: "native" }] : [] })) as never);
    const request = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    renderView(<Volumes />);
    await flushQueries();
    fireEvent.click(await screen.findByRole("button", { name: "Create volume" }));
    const dialog = screen.getByRole("dialog", { name: "Create volume" });
    fireEvent.change(within(dialog).getByLabelText("Name"), { target: { value: "share" } });
    fireEvent.click(within(dialog).getByRole("radio", { name: "Atlas Native" }));
    fireEvent.click(within(dialog).getByRole("radio", { name: "Filesystem" }));
    expect(within(dialog).queryByLabelText("Size (GiB)")).not.toBeInTheDocument();
    expect(within(dialog).queryByLabelText("Namespace")).not.toBeInTheDocument();
    fireEvent.click(within(dialog).getByRole("button", { name: "Create" }));
    await flushQueries();
    expect(request).toHaveBeenCalledWith({
      method: "post",
      url: "/volumes",
      data: {
        tenant_id: "default",
        name: "share",
        kind: "filesystem",
        size_bytes: GiB,
        kubernetes: { backend_id: "bkd_native", create_pvc: false },
      },
    });
  });

  it("asks before deleting and leaves the row alone until then", async () => {
    stubVolumes();
    const confirmSpy = vi.spyOn(window, "confirm").mockReturnValue(false);
    const request = vi.spyOn(http, "request");
    const remove = vi.spyOn(http, "delete");
    renderView(<Volumes />);
    const alpha = (await screen.findByRole("button", { name: "alpha" })).closest("tr")!;
    fireEvent.click(within(alpha).getByRole("button", { name: "Delete" }));
    await flushQueries();
    expect(confirmSpy).toHaveBeenCalledWith("This action cannot be undone.");
    expect(request).not.toHaveBeenCalled();
    expect(remove).not.toHaveBeenCalled();
    expect(screen.queryByRole("dialog", { name: "alpha" })).not.toBeInTheDocument();
  });
});

describe("Volumes paging", () => {
  const vol = (i: number) => ({ id: `v${i}`, name: `vol-${i}`, kind: "block", size_bytes: GiB, used_bytes: null, state: "bound", health: "ok" });
  const rows = (n: number, from = 0) => Array.from({ length: n }, (_, i) => vol(from + i));
  beforeEach(() => {
    stubFetch();
    useUi.setState({ roleLevel: ROLE_ADMIN });
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });
  const serve = () =>
    vi.spyOn(http, "get").mockImplementation(((u: string) =>
      Promise.resolve(
        u.startsWith("/volumes?")
          ? { data: u.includes("offset=100") ? rows(20, 100) : rows(100), headers: { "x-total-count": "120" } }
          : { data: [] },
      )) as never);

  it("shows the range, pages on Next and keeps the page across a refresh", async () => {
    const get = serve();
    renderView(<Volumes />);
    expect(await screen.findByText("1-100 of 120")).toBeInTheDocument();
    expect(screen.getByText(/120 volumes · .* on this page/)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    expect(await screen.findByText("101-120 of 120")).toBeInTheDocument();
    // Refresh refetches the volume queries; the reader stays on page 2.
    fireEvent.click(screen.getByRole("button", { name: /Refresh/ }));
    await flushQueries();
    const last = get.mock.calls.filter(([u]) => String(u).startsWith("/volumes?")).at(-1)![0];
    expect(last).toBe("/volumes?limit=100&offset=100");
    expect(screen.getByText("101-120 of 120")).toBeInTheDocument();
  });

  it("returns to the first page when a filter changes and sends the filter", async () => {
    const get = serve();
    renderView(<Volumes />);
    fireEvent.click(await screen.findByRole("button", { name: "Next page" }));
    await screen.findByText("101-120 of 120");
    fireEvent.click(screen.getByRole("button", { name: /^bound/i }));
    await flushQueries();
    expect(get.mock.calls.some(([u]) => u === "/volumes?state=bound&limit=100&offset=0")).toBe(true);
  });

  it("shows no pager without a total (older gateway)", async () => {
    vi.spyOn(http, "get").mockResolvedValue({ data: rows(3) } as never);
    renderView(<Volumes />);
    expect(await screen.findByText("vol-2")).toBeInTheDocument();
    expect(screen.queryByRole("navigation", { name: "Volumes pages" })).not.toBeInTheDocument();
  });

  it("drops the selection when the page changes", async () => {
    serve();
    renderView(<Volumes />);
    await screen.findByText("1-100 of 120");
    fireEvent.click(screen.getByRole("checkbox", { name: "Select vol-0" }));
    expect(screen.getByText("1 selected")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    await screen.findByText("101-120 of 120");
    expect(screen.queryByText("1 selected")).not.toBeInTheDocument();
  });

  it("says why the list did not load, with a Retry", async () => {
    const get = vi.spyOn(http, "get").mockImplementation(((u: string) =>
      u.startsWith("/volumes?") ? Promise.reject(new Error("gateway down")) : Promise.resolve({ data: [] })) as never);
    renderView(<Volumes />);
    expect(await screen.findByText("gateway down")).toBeInTheDocument();
    const before = get.mock.calls.length;
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await flushQueries();
    expect(get.mock.calls.length).toBeGreaterThan(before);
  });
});

describe("Volumes deep link", () => {
  beforeEach(() => {
    stubFetch();
    stubVolumes();
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });
  it("opens the create dialog for /volumes?new=1", async () => {
    renderView(<Volumes />, "/volumes?new=1");
    await flushQueries();
    expect(await screen.findByRole("dialog", { name: /create volume/i })).toBeInTheDocument();
  });
  it("does not open it on a plain visit", async () => {
    renderView(<Volumes />, "/volumes");
    await flushQueries();
    expect(screen.queryByRole("dialog")).toBeNull();
  });
  it("starts filtered to the backend named in /volumes?backend=", async () => {
    const get = vi.spyOn(http, "get");
    renderView(<Volumes />, "/volumes?backend=bkd_zfs");
    await flushQueries();
    expect(get.mock.calls.some(([url]) => String(url).includes("backend=bkd_zfs"))).toBe(true);
  });

  it("lists a volume whose claim is pending as creating, with the Kubernetes reason", async () => {
    const reason = "ProvisioningFailed: pool is full";
    vi.spyOn(http, "get").mockImplementation(((url: string) =>
      Promise.resolve({
        data: url.startsWith("/volumes?")
          ? [{ id: "v9", name: "waiting", kind: "block", size_bytes: GiB, state: "creating", state_reason: reason, health: "unknown", pvc_name: "waiting", kubernetes_namespace: "default" }]
          : [],
      })) as never);
    renderView(<Volumes />);
    const row = (await screen.findByRole("button", { name: "waiting" })).closest("tr")!;
    expect(within(row).getByText("creating")).toBeInTheDocument();
    expect(within(row).getByText(reason)).toHaveAttribute("title", reason);
    expect(within(row).queryByRole("button", { name: "Snapshot" })).not.toBeInTheDocument();
    expect(within(row).queryByRole("button", { name: "Expand" })).not.toBeInTheDocument();
    expect(within(row).getByRole("button", { name: "Delete" })).toBeEnabled();
  });
});
