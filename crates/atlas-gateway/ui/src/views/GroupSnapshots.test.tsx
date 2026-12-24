// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import { useUi } from "../store/ui";
import { ROLE_ADMIN } from "../lib/auth";
import { ConfirmHost } from "../ui/confirm";
import { parseSelector } from "../lib/selector";
import GroupSnapshots from "./GroupSnapshots";

const base = { class: "zyvor-rbd-groupsnapclass", match_labels: { app: "db" }, ready: true, created_at: "2026-12-01T00:00:00Z", requested_at: null, error: null, schedule_id: null };
const groups = [
  { ...base, namespace: "shop", name: "nightly", managed_by_atlas: true },
  { ...base, namespace: "shop", name: "theirs", managed_by_atlas: false },
];
const detail = { group_snapshot: groups[0], members: [{ snapshot: "snapshot-a", pvc: "data", ready: true, restore_size: "1Gi" }] };

function serve(classes: unknown[] | Error = [{ name: "zyvor-rbd-groupsnapclass", driver: "d", deletion_policy: "Delete" }]) {
  vi.spyOn(http, "get").mockImplementation(((url: string) => {
    if (url.endsWith("-classes")) {
      return classes instanceof Error ? Promise.reject(classes) : Promise.resolve({ data: classes });
    }
    if (url === "/kubernetes/volume-group-snapshots") return Promise.resolve({ data: groups });
    if (url.endsWith("/shop/nightly")) return Promise.resolve({ data: detail });
    return Promise.resolve({ data: [] });
  }) as never);
}
const mount = () =>
  renderView(
    <>
      <GroupSnapshots />
      <ConfirmHost />
    </>,
  );

describe("GroupSnapshots", () => {
  beforeEach(() => {
    stubFetch();
    useUi.setState({ roleLevel: ROLE_ADMIN });
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("parses a label selector", () => {
    expect(parseSelector("app=db, tier = data,empty=")).toEqual({ app: "db", tier: "data", empty: "" });
  });

  it("creates a group snapshot from a label selector", async () => {
    serve();
    const request = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    mount();
    const open = await screen.findByRole("button", { name: "Group snapshot" });
    await waitFor(() => expect(open).toBeEnabled());
    fireEvent.click(open);
    const dialog = await screen.findByRole("dialog", { name: "Create group snapshot" });
    fireEvent.change(within(dialog).getByLabelText("Namespace"), { target: { value: "shop" } });
    fireEvent.change(within(dialog).getByLabelText("Name"), { target: { value: "now" } });
    fireEvent.change(within(dialog).getByLabelText("PVC label selector"), { target: { value: "app=db" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Create snapshot" }));
    await waitFor(() =>
      expect(request).toHaveBeenCalledWith({
        method: "post",
        url: "/kubernetes/volume-group-snapshots",
        data: { namespace: "shop", name: "now", match_labels: { app: "db" }, class: "zyvor-rbd-groupsnapclass" },
      }),
    );
  });

  it("lists members", async () => {
    serve();
    mount();
    fireEvent.click((await screen.findAllByRole("button", { name: "Members" }))[0]);
    expect(await screen.findByText("snapshot-a")).toBeInTheDocument();
  });

  it("deletes only Atlas's, after the name is typed", async () => {
    serve();
    const request = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    mount();
    await screen.findByText("theirs");
    const buttons = screen.getAllByRole("button", { name: "Delete" });
    expect(buttons).toHaveLength(1);
    fireEvent.click(buttons[0]);
    const dialog = await screen.findByRole("dialog", { name: "Delete nightly?" });
    const confirm = within(dialog).getByRole("button", { name: "Delete" });
    expect(confirm).toBeDisabled();
    fireEvent.change(within(dialog).getByRole("textbox"), { target: { value: "night" } });
    expect(confirm).toBeDisabled();
    fireEvent.change(within(dialog).getByRole("textbox"), { target: { value: "nightly" } });
    fireEvent.click(confirm);
    await waitFor(() =>
      expect(request).toHaveBeenCalledWith({ method: "delete", url: "/kubernetes/volume-group-snapshots/shop/nightly", data: null }),
    );
  });

  it("says when the cluster has no class", async () => {
    serve([]);
    mount();
    expect(await screen.findByRole("alert")).toHaveTextContent("no VolumeGroupSnapshotClass");
    expect(screen.getByRole("button", { name: "Group snapshot" })).toBeDisabled();
  });

  it("says when the cluster has no CRDs", async () => {
    serve(Object.assign(new Error("x"), {
      response: { status: 503, data: { error: { message: "unavailable: the VolumeGroupSnapshot CRDs (groupsnapshot.storage.k8s.io/v1) are not installed" } } },
    }));
    mount();
    expect(await screen.findByRole("alert", {}, { timeout: 4000 })).toHaveTextContent("doesn't have the VolumeGroupSnapshot CRDs");
  });
});
