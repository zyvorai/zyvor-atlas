// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http, onToast } from "../api/client";
import { ROLE_ADMIN, ROLE_OPERATOR } from "../lib/auth";
import { useUi } from "../store/ui";
import { ConfirmHost } from "../ui/confirm";
import Snapshots from "./Snapshots";

describe("Snapshots", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockResolvedValue({ data: [] } as never);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("renders without a live gateway", async () => {
    const { container } = renderView(<Snapshots />);
    await flushQueries();
    expect(container).not.toBeEmptyDOMElement();
  });
});

describe("Snapshots paging", () => {
  const snap = (i: number) => ({ id: `snap_${i}`, name: `nightly-${i}`, volume_id: "vol_1", state: "available", protected: false });
  const rows = (n: number, from = 0) => Array.from({ length: n }, (_, i) => snap(from + i));
  beforeEach(() => stubFetch());
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("pages through the server list and filters only the loaded page", async () => {
    const get = vi.spyOn(http, "get").mockImplementation(((u: string) =>
      Promise.resolve(
        u.includes("offset=50")
          ? { data: rows(50, 50), headers: { "x-total-count": "120" } }
          : { data: rows(50), headers: { "x-total-count": "120" } },
      )) as never);
    renderView(<Snapshots />);
    // Page size 100 by default; switch to 50 so the 120 rows span pages.
    fireEvent.change(await screen.findByRole("combobox", { name: "Rows per page" }), { target: { value: "50" } });
    expect(await screen.findByText("1-50 of 120")).toBeInTheDocument();
    expect(get.mock.calls.some(([u]) => u === "/snapshots?limit=50&offset=0")).toBe(true);
    expect(screen.getByText("Filters this page only (50 of 120 rows)")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    expect(await screen.findByText("51-100 of 120")).toBeInTheDocument();
    expect(await screen.findByText("nightly-50")).toBeInTheDocument();
  });

  it("keeps working, with no pager, against a gateway that sends no total", async () => {
    vi.spyOn(http, "get").mockResolvedValue({ data: rows(20) } as never);
    renderView(<Snapshots />);
    expect(await screen.findByText("nightly-19")).toBeInTheDocument();
    expect(screen.queryByRole("navigation", { name: "Snapshots pages" })).not.toBeInTheDocument();
    expect(screen.queryByText(/Filters this page only/)).not.toBeInTheDocument();
  });

  it("drops the selection when the page changes, and offers a copyable id", async () => {
    vi.spyOn(http, "get").mockImplementation(((u: string) =>
      Promise.resolve({ data: u.includes("offset=50") ? rows(50, 50) : rows(50), headers: { "x-total-count": "120" } })) as never);
    renderView(<Snapshots />);
    fireEvent.change(await screen.findByRole("combobox", { name: "Rows per page" }), { target: { value: "50" } });
    expect(await screen.findByRole("button", { name: "Copy snapshot ID snap_0" })).toBeInTheDocument();
    fireEvent.click(await screen.findByRole("checkbox", { name: "Select snap_0" }));
    expect(screen.getByText("1 selected")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    await screen.findByText("51-100 of 120");
    expect(screen.queryByText("1 selected")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Delete selected" })).not.toBeInTheDocument();
  });
});

describe("Snapshots create", () => {
  beforeEach(() => stubFetch());
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });
  const volume = { id: "vol_1", name: "data", kind: "block", state: "available", pvc_name: "data-0", kubernetes_namespace: "db" };

  it("takes a snapshot of a chosen volume from this page", async () => {
    vi.spyOn(http, "get").mockImplementation(((u: string) =>
      Promise.resolve({ data: u.startsWith("/volumes") ? [volume] : [] })) as never);
    const send = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    renderView(<Snapshots />);
    const open = await screen.findByRole("button", { name: "New snapshot" });
    await waitFor(() => expect(open).toBeEnabled());
    fireEvent.click(open);
    fireEvent.click(await screen.findByRole("button", { name: "Snapshot" }));
    await waitFor(() => expect(send.mock.calls[0]?.[0]).toMatchObject({ method: "post", url: "/volumes/vol_1/snapshots" }));
  });

  it("offers nothing to snapshot when no volume qualifies", async () => {
    vi.spyOn(http, "get").mockResolvedValue({ data: [] } as never);
    renderView(<Snapshots />);
    expect(await screen.findByRole("button", { name: "New snapshot" })).toBeDisabled();
  });
});

describe("Snapshots clone and restore", () => {
  beforeEach(() => stubFetch());
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  const claim = { id: "vol_1", name: "data", kind: "block", state: "available", pvc_name: "data-0", kubernetes_namespace: "db" };

  async function open(action: "Clone" | "Restore", volumeId: string, volumes: object[]) {
    const snapshot = { id: "snap_1", name: "nightly", volume_id: volumeId, state: "available", protected: false };
    vi.spyOn(http, "get").mockImplementation(((u: string) =>
      Promise.resolve({ data: u.startsWith("/volumes") ? volumes : u.startsWith("/snapshots") ? [snapshot] : [] })) as never);
    const send = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    renderView(<Snapshots />);
    // Volumes are loaded once "New snapshot" knows whether it has anything to offer.
    if (volumes.length) await waitFor(() => expect(screen.getByRole("button", { name: "New snapshot" })).toBeEnabled());
    fireEvent.click(await screen.findByRole("button", { name: action }));
    fireEvent.change(await screen.findByRole("textbox", { name: "New volume name" }), { target: { value: "copy" } });
    return send;
  }
  // The row has a button of the same name; the dialog's submit is the last one.
  const submitDialog = (name: string) => fireEvent.click(screen.getAllByRole("button", { name }).at(-1)!);

  it.each(["Clone", "Restore"] as const)("%s leaves a claim's namespace to the gateway", async (action) => {
    const send = await open(action, "vol_1", [claim]);
    expect(screen.queryByRole("textbox", { name: /Namespace/ })).not.toBeInTheDocument();
    expect(screen.getByText(/The source volume is not changed/)).toBeInTheDocument();
    submitDialog(action);
    await waitFor(() => expect(send).toHaveBeenCalled());
    expect(send.mock.calls[0][0]).toMatchObject({ method: "post", url: `/snapshots/snap_1/${action.toLowerCase()}` });
    expect((send.mock.calls[0][0] as { data: unknown }).data).toEqual({ name: "copy" });
  });

  it("asks for a namespace only when the source has none to give", async () => {
    const send = await open("Restore", "vol_gone", []);
    fireEvent.change(screen.getByRole("textbox", { name: "Namespace (optional)" }), { target: { value: "apps" } });
    submitDialog("Restore");
    await waitFor(() => expect(send).toHaveBeenCalled());
    expect((send.mock.calls[0][0] as { data: unknown }).data).toEqual({ name: "copy", namespace: "apps" });
  });

  it("does not ask for a namespace for a native volume", async () => {
    await open("Clone", "vol_native_1", []);
    expect(screen.queryByRole("textbox", { name: /Namespace/ })).not.toBeInTheDocument();
  });
});

describe("Snapshots delete", () => {
  const toasts: string[] = [];
  let off = () => {};
  beforeEach(() => {
    stubFetch();
    toasts.length = 0;
    off = onToast((t) => toasts.push(t.msg));
  });
  afterEach(() => {
    off();
    useUi.setState({ roleLevel: 0 });
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  const snaps = [1, 2].map((i) => ({ id: `snap_${i}`, name: `nightly-${i}`, volume_id: "vol_1", state: "ready", protected: false }));
  const refusal = (status: number, message: string) => ({ response: { status, data: { error: { message } } } });
  const dependents = refusal(
    409,
    "conflict: snapshot snap_1 has 1 dependent volume(s); delete them first or pass ?force=true",
  );

  // The gateway refuses an unforced delete of snap_1 with `error`; everything else succeeds.
  function setup(roleLevel: number, error: object = dependents) {
    useUi.setState({ roleLevel });
    vi.spyOn(http, "get").mockImplementation(((u: string) =>
      Promise.resolve({ data: u.startsWith("/snapshots") ? snaps : [] })) as never);
    const send = vi.spyOn(http, "request").mockImplementation(((c: { url: string }) =>
      c.url === "/snapshots/snap_1" ? Promise.reject(error) : Promise.resolve({ data: {} })) as never);
    renderView(
      <>
        <Snapshots />
        <ConfirmHost />
      </>,
    );
    return () => send.mock.calls.map(([c]) => (c as { url: string }).url);
  }
  const confirmDelete = () => fireEvent.click(screen.getAllByRole("button", { name: "Delete" }).at(-1)!);
  const deleteFirst = async () => {
    fireEvent.click((await screen.findAllByRole("button", { name: "Delete" }))[0]);
    confirmDelete();
  };

  it("deletes without force, shows the refusal, and forces only after an admin confirms", async () => {
    const urls = setup(ROLE_ADMIN);
    await deleteFirst();
    const force = await screen.findByRole("button", { name: "Force delete" });
    expect(urls()).toEqual(["/snapshots/snap_1"]);
    expect(screen.getByText(/has 1 dependent volume\(s\); delete them first/)).toBeInTheDocument();
    expect(toasts.some((m) => /dependent volume/.test(m) && !m.includes("?force"))).toBe(true);
    fireEvent.click(force);
    await waitFor(() => expect(urls()).toEqual(["/snapshots/snap_1", "/snapshots/snap_1?force=true"]));
  });

  it("does not force when the admin cancels", async () => {
    const urls = setup(ROLE_ADMIN);
    await deleteFirst();
    await screen.findByRole("button", { name: "Force delete" });
    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    await flushQueries();
    expect(urls()).toEqual(["/snapshots/snap_1"]);
  });

  it("shows an operator the refusal and offers no force", async () => {
    const urls = setup(ROLE_OPERATOR);
    await deleteFirst();
    await waitFor(() => expect(toasts.some((m) => /dependent volume/.test(m))).toBe(true));
    await flushQueries();
    expect(screen.queryByRole("button", { name: "Force delete" })).not.toBeInTheDocument();
    expect(urls()).toEqual(["/snapshots/snap_1"]);
  });

  it("offers no force for a refusal that force does not override", async () => {
    const urls = setup(
      ROLE_ADMIN,
      refusal(409, "conflict: snapshot snap_1 is the sealed snapshot of a workspace submission that is still open"),
    );
    await deleteFirst();
    await waitFor(() => expect(toasts.some((m) => /sealed snapshot/.test(m))).toBe(true));
    await flushQueries();
    expect(screen.queryByRole("button", { name: "Force delete" })).not.toBeInTheDocument();
    expect(urls()).toEqual(["/snapshots/snap_1"]);
  });

  it("deletes a selection without force and offers force only for the refused ones", async () => {
    const urls = setup(ROLE_ADMIN);
    fireEvent.click(await screen.findByRole("checkbox", { name: "Select snap_1" }));
    fireEvent.click(screen.getByRole("checkbox", { name: "Select snap_2" }));
    fireEvent.click(screen.getByRole("button", { name: "Delete selected" }));
    confirmDelete();
    const force = await screen.findByRole("button", { name: "Force delete" });
    expect(urls()).toEqual(["/snapshots/snap_1", "/snapshots/snap_2"]);
    fireEvent.click(force);
    await waitFor(() => expect(urls()).toHaveLength(3));
    expect(urls()[2]).toBe("/snapshots/snap_1?force=true");
  });
});
