// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import Rbd from "./Rbd";

const POOL = "rbd-nvme-prod";

async function openQos() {
  renderView(<Rbd />);
  const row = (await screen.findByText("img1")).closest("tr")!;
  fireEvent.click(within(row).getByRole("button", { name: "QoS" }));
  return screen.getByRole("dialog", { name: "QoS for img1" });
}

describe("RBD QoS dialog submit", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockImplementation(((url: string) =>
      Promise.resolve({ data: url.startsWith("/rbd-images") ? { pool: POOL, images: ["img1"] } : [] })) as never);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("posts the caps as a query string with MiB/s converted to bytes", async () => {
    const request = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    const dialog = await openQos();
    fireEvent.change(within(dialog).getByLabelText("IOPS limit"), { target: { value: "500" } });
    fireEvent.change(within(dialog).getByLabelText("Bandwidth limit (MiB/s)"), { target: { value: "2" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Apply" }));
    await waitFor(() =>
      expect(request).toHaveBeenCalledWith({
        method: "post",
        url: `/rbd-images/${POOL}/img1/qos?iops=500&bps=2097152`,
        data: null,
      }),
    );
    await waitFor(() => expect(screen.queryByRole("dialog", { name: "QoS for img1" })).toBeNull());
  });

  it("sends only the field that was filled in, and 0 to clear a cap", async () => {
    const request = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    const dialog = await openQos();
    fireEvent.change(within(dialog).getByLabelText("IOPS limit"), { target: { value: "0" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Apply" }));
    await waitFor(() => expect(request).toHaveBeenCalledTimes(1));
    expect(request.mock.calls[0][0]).toMatchObject({ url: `/rbd-images/${POOL}/img1/qos?iops=0` });
  });

  it("shows the server error in the dialog and keeps it open", async () => {
    vi.spyOn(http, "request").mockRejectedValue({ response: { status: 500, data: { error: { message: "rbd: qos not supported" } } } });
    const dialog = await openQos();
    fireEvent.change(within(dialog).getByLabelText("IOPS limit"), { target: { value: "100" } });
    fireEvent.click(within(dialog).getByRole("button", { name: "Apply" }));
    expect(await within(dialog).findByRole("alert")).toHaveTextContent("rbd: qos not supported");
    expect(screen.getByRole("dialog", { name: "QoS for img1" })).toBeInTheDocument();
  });

  it("refuses to submit with nothing entered", async () => {
    const request = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    const dialog = await openQos();
    fireEvent.click(within(dialog).getByRole("button", { name: "Apply" }));
    expect(await within(dialog).findByRole("alert")).toHaveTextContent("Enter an IOPS or bandwidth limit.");
    expect(request).not.toHaveBeenCalled();
    expect(screen.getByRole("dialog", { name: "QoS for img1" })).toBeInTheDocument();
  });

  it("disables Apply for a negative limit and sends nothing", async () => {
    const request = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    const dialog = await openQos();
    fireEvent.change(within(dialog).getByLabelText("IOPS limit"), { target: { value: "-5" } });
    const apply = within(dialog).getByRole("button", { name: "Apply" });
    expect(apply).toBeDisabled();
    fireEvent.click(apply);
    await flushQueries();
    expect(request).not.toHaveBeenCalled();
  });
});
