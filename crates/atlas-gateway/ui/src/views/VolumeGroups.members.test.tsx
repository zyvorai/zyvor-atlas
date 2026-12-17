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

const group = { id: "vg1", tenant_id: "t", name: "billing-db", pool: "nvme", members: 2, snapshots: 0, created_at: "2026-12-01T00:00:00Z" };
const volumes = [
  { id: "v1", name: "data", backend_native_id: "rbd:nvme/data" },
  { id: "v2", name: "log", backend_native_id: "rbd:nvme/log" },
  { id: "v3", name: "scratch", backend_native_id: "rbd:nvme/scratch" },
  { id: "v4", name: "share", backend_native_id: "cephfs:x" },
];
const twoMembers = [
  { volume_id: "v1", rbd: "nvme/data" },
  { volume_id: "v2", rbd: "nvme/log" },
];

function serve(members = twoMembers, snapshots: unknown[] = []) {
  vi.spyOn(http, "get").mockImplementation(((url: string) =>
    Promise.resolve({
      data:
        url === "/volume-groups"
          ? [group]
          : url === "/volume-groups/vg1"
            ? { id: "vg1", name: "billing-db", pool: "nvme", members, snapshots }
            : url.startsWith("/volumes")
              ? volumes
              : [],
    })) as never);
}
const mount = () =>
  renderView(
    <>
      <VolumeGroups />
      <ConfirmHost />
    </>,
  );
async function openDrawer() {
  fireEvent.click(await screen.findByRole("button", { name: "Open" }));
  await screen.findByText("nvme/data");
}

describe("VolumeGroups members", () => {
  beforeEach(() => {
    stubFetch();
    useUi.setState({ roleLevel: ROLE_ADMIN });
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("offers only RBD volumes that are not members and adds the picked one", async () => {
    serve();
    const request = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    mount();
    await openDrawer();
    const select = await screen.findByLabelText("Volume to add");
    await waitFor(() => expect(within(select).queryByText(/scratch/)).not.toBeNull());
    expect(within(select).queryByText(/data/)).toBeNull();
    expect(within(select).queryByText(/share/)).toBeNull();
    const add = screen.getByRole("button", { name: "Add member" });
    expect(add).toBeDisabled();
    fireEvent.change(select, { target: { value: "v3" } });
    fireEvent.click(add);
    await waitFor(() => expect(request).toHaveBeenCalledWith({ method: "post", url: "/volume-groups/vg1/members", data: { volume_id: "v3" } }));
  });

  it("keeps the pick and stays usable when the server refuses the add", async () => {
    serve();
    vi.spyOn(http, "request").mockRejectedValue({ response: { status: 409, data: { error: { message: "volume v3 is already in group x" } } } });
    mount();
    await openDrawer();
    const select = (await screen.findByLabelText("Volume to add")) as HTMLSelectElement;
    await waitFor(() => expect(within(select).queryByText(/scratch/)).not.toBeNull());
    fireEvent.change(select, { target: { value: "v3" } });
    fireEvent.click(screen.getByRole("button", { name: "Add member" }));
    await flushQueries();
    expect(select.value).toBe("v3");
    await waitFor(() => expect(screen.getByRole("button", { name: "Add member" })).toBeEnabled());
  });

  it("removes a member only after confirmation", async () => {
    serve();
    const request = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    mount();
    await openDrawer();
    const row = screen.getByText("nvme/log").closest("tr")!;
    fireEvent.click(within(row).getByRole("button", { name: "Remove" }));
    const dialog = await screen.findByRole("dialog", { name: "Remove nvme/log from billing-db?" });
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    await flushQueries();
    expect(request).not.toHaveBeenCalled();

    fireEvent.click(within(row).getByRole("button", { name: "Remove" }));
    const again = await screen.findByRole("dialog", { name: "Remove nvme/log from billing-db?" });
    fireEvent.click(within(again).getByRole("button", { name: "Remove" }));
    await waitFor(() => expect(request).toHaveBeenCalledWith({ method: "delete", url: "/volume-groups/vg1/members/v2", data: null }));
  });

  it("handles a remove failure (toast via submit) and leaves the member listed", async () => {
    serve();
    const request = vi.spyOn(http, "request").mockRejectedValue({ response: { status: 503, data: { error: { message: "rbd group image remove: busy" } } } });
    mount();
    await openDrawer();
    const row = screen.getByText("nvme/log").closest("tr")!;
    fireEvent.click(within(row).getByRole("button", { name: "Remove" }));
    const dialog = await screen.findByRole("dialog", { name: "Remove nvme/log from billing-db?" });
    fireEvent.click(within(dialog).getByRole("button", { name: "Remove" }));
    await flushQueries();
    await waitFor(() => expect(request).toHaveBeenCalledWith({ method: "delete", url: "/volume-groups/vg1/members/v2", data: null }));
    expect(screen.getByText("nvme/log")).toBeInTheDocument();
  });

  it("disables Remove for the last member", async () => {
    serve([twoMembers[0]]);
    mount();
    await openDrawer();
    const row = screen.getByText("nvme/data").closest("tr")!;
    expect(within(row).getByRole("button", { name: "Remove" })).toBeDisabled();
  });

  it("freezes membership while the group has snapshots", async () => {
    serve(twoMembers, [{ id: "s1", name: "nightly", created_at: "2026-12-02T00:00:00Z" }]);
    mount();
    await openDrawer();
    expect(screen.getByLabelText("Volume to add")).toBeDisabled();
    expect(screen.getByRole("button", { name: "Add member" })).toBeDisabled();
    const row = screen.getByText("nvme/data").closest("tr")!;
    expect(within(row).getByRole("button", { name: "Remove" })).toBeDisabled();
    expect(screen.getByText(/Members can't change while the group has snapshots/)).toBeInTheDocument();
  });

  it("shows no member controls to a non-admin", async () => {
    useUi.setState({ roleLevel: 0 });
    serve();
    mount();
    await openDrawer();
    expect(screen.queryByLabelText("Volume to add")).toBeNull();
    expect(screen.queryByRole("button", { name: "Add member" })).toBeNull();
    const row = screen.getByText("nvme/data").closest("tr")!;
    expect(within(row).queryByRole("button", { name: "Remove" })).toBeNull();
  });
});
