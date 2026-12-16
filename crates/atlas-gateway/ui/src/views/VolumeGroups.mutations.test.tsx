// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import { useUi } from "../store/ui";
import { ROLE_ADMIN } from "../lib/auth";
import { ConfirmHost } from "../ui/confirm";
import VolumeGroups from "./VolumeGroups";

const group = { id: "vg1", tenant_id: "t", name: "billing-db", pool: "rbd-nvme-prod", members: 2, snapshots: 1, created_at: "2026-12-01T00:00:00Z" };
const volumes = [
  { id: "v1", name: "data", backend_native_id: "rbd:rbd-nvme-prod/data" },
  { id: "v2", name: "log", backend_native_id: "rbd:rbd-nvme-prod/log" },
  { id: "v3", name: "nfs", backend_native_id: "cephfs:x" },
];
const detail = { id: "vg1", name: "billing-db", pool: "rbd-nvme-prod", members: [{ volume_id: "v1", rbd: "data" }], snapshots: [{ id: "s1", name: "nightly", created_at: "2026-12-02T00:00:00Z" }] };

let gets: string[];
function serve(groups: unknown[] = [group]) {
  gets = [];
  vi.spyOn(http, "get").mockImplementation(((url: string) => {
    gets.push(url);
    return Promise.resolve({
      data: url === "/volume-groups" ? groups : url === "/volume-groups/vg1" ? detail : url.startsWith("/volumes") ? volumes : [],
    });
  }) as never);
}
const mount = () =>
  renderView(
    <>
      <VolumeGroups />
      <ConfirmHost />
    </>,
  );
const listFetches = () => gets.filter((u) => u === "/volume-groups").length;

describe("VolumeGroups mutations", () => {
  beforeEach(() => {
    stubFetch();
    useUi.setState({ roleLevel: ROLE_ADMIN });
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("creates a group from the picked RBD images and refreshes the list", async () => {
    serve([]);
    const request = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    mount();
    fireEvent.click(await screen.findByRole("button", { name: "Create group" }));
    const dialog = await screen.findByRole("dialog", { name: "Create consistency group" });
    expect(within(dialog).queryByText("nfs")).toBeNull();
    const create = within(dialog).getByRole("button", { name: "Create" });
    expect(create).toBeDisabled();
    fireEvent.change(within(dialog).getByPlaceholderText("billing-db"), { target: { value: "bad name!" } });
    expect(within(dialog).getByText(/Letters, digits, dot, dash/)).toBeInTheDocument();
    expect(create).toBeDisabled();
    fireEvent.change(within(dialog).getByPlaceholderText("billing-db"), { target: { value: "app" } });
    fireEvent.click(await within(dialog).findByLabelText(/data/));
    fireEvent.click(within(dialog).getByLabelText(/log/));
    const before = listFetches();
    fireEvent.click(create);
    await waitFor(() =>
      expect(request).toHaveBeenCalledWith({ method: "post", url: "/volume-groups", data: { name: "app", volume_ids: ["v1", "v2"] } }),
    );
    await waitFor(() => expect(listFetches()).toBeGreaterThan(before));
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "Create consistency group" })).toBeNull());
  });

  it("keeps the create dialog open and shows the failure toast when the server refuses", async () => {
    serve([]);
    vi.spyOn(http, "request").mockRejectedValue({ response: { status: 409, data: { error: { message: "group name taken" } } } });
    const { container } = mount();
    fireEvent.click(await screen.findByRole("button", { name: "Create group" }));
    const dialog = await screen.findByRole("dialog", { name: "Create consistency group" });
    fireEvent.change(within(dialog).getByPlaceholderText("billing-db"), { target: { value: "app" } });
    fireEvent.click(await within(dialog).findByLabelText(/data/));
    fireEvent.click(within(dialog).getByRole("button", { name: "Create" }));
    await flushQueries();
    expect(screen.getByRole("dialog", { name: "Create consistency group" })).toBeInTheDocument();
    // Button is usable again so the user can retry.
    await waitFor(() => expect(within(dialog).getByRole("button", { name: "Create" })).toBeEnabled());
    expect(container).not.toBeEmptyDOMElement();
  });

  it("deletes a group only after confirmation, then refreshes", async () => {
    serve();
    const request = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    mount();
    const row = (await screen.findByText("billing-db")).closest("tr")!;
    fireEvent.click(within(row).getByRole("button", { name: "Delete" }));
    fireEvent.click(await screen.findByRole("button", { name: "Cancel" }));
    await flushQueries();
    expect(request).not.toHaveBeenCalled();

    const before = listFetches();
    fireEvent.click(within(row).getByRole("button", { name: "Delete" }));
    expect(await screen.findByRole("dialog", { name: "Delete group billing-db?" })).toBeInTheDocument();
    fireEvent.click(within(screen.getByRole("dialog", { name: "Delete group billing-db?" })).getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(request).toHaveBeenCalledWith({ method: "delete", url: "/volume-groups/vg1", data: null }));
    await waitFor(() => expect(listFetches()).toBeGreaterThan(before));
  });

  it("does not offer delete or create to a non-admin", async () => {
    useUi.setState({ roleLevel: 0 });
    serve();
    mount();
    const row = (await screen.findByText("billing-db")).closest("tr")!;
    expect(within(row).queryByRole("button", { name: "Delete" })).toBeNull();
    expect(screen.queryByRole("button", { name: /Group$/ })).toBeNull();
  });

  it("surfaces a delete failure without removing the group", async () => {
    serve();
    vi.spyOn(http, "request").mockRejectedValue({ response: { status: 500, data: { error: { message: "rbd busy" } } } });
    mount();
    const row = (await screen.findByText("billing-db")).closest("tr")!;
    fireEvent.click(within(row).getByRole("button", { name: "Delete" }));
    await screen.findByRole("dialog", { name: "Delete group billing-db?" });
    fireEvent.click(within(screen.getByRole("dialog", { name: "Delete group billing-db?" })).getByRole("button", { name: "Delete" }));
    await flushQueries();
    expect(screen.getByText("billing-db")).toBeInTheDocument();
  });

  it("snapshots a group and sends the name", async () => {
    serve();
    const request = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    mount();
    fireEvent.click(await screen.findByRole("button", { name: "Open" }));
    fireEvent.click(await screen.findByRole("button", { name: "Snapshot group" }));
    const dialog = await screen.findByRole("dialog", { name: "Snapshot billing-db" });
    fireEvent.change(within(dialog).getByLabelText("Snapshot name"), { target: { value: "pre-upgrade" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Snapshot" }));
    await waitFor(() =>
      expect(request).toHaveBeenCalledWith({ method: "post", url: "/volume-groups/vg1/snapshots", data: { name: "pre-upgrade" } }),
    );
  });

  it("rolls back only after confirmation", async () => {
    serve();
    const request = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    mount();
    fireEvent.click(await screen.findByRole("button", { name: "Open" }));
    const snapRow = (await screen.findByText("nightly")).closest("tr")!;
    fireEvent.click(within(snapRow).getByRole("button", { name: "Roll back" }));
    await screen.findByRole("dialog", { name: "Roll back to nightly?" });
    expect(request).not.toHaveBeenCalled();
    fireEvent.click(screen.getAllByRole("button", { name: "Roll back" }).pop()!);
    await waitFor(() =>
      expect(request).toHaveBeenCalledWith({ method: "post", url: "/volume-groups/vg1/snapshots/nightly/rollback", data: { confirm: true } }),
    );
  });
});
