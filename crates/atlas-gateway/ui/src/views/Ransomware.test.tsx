// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import { ROLE_ADMIN, ROLE_OPERATOR } from "../lib/auth";
import { useUi } from "../store/ui";
import Ransomware from "./Ransomware";

const volume = { id: "vol_native_1", name: "share", kind: "filesystem", state: "available" };
const snap = { id: "snap_1", name: "nightly", volume_id: "vol_native_1", state: "ready", protected: false };
const assessment = {
  workload: "vol_native_1",
  verdict: "likely_ransomware",
  risk_score: 0.9,
  signals: [{ name: "mass_rename", score: 1, detail: "900 files renamed" }],
  recommended_actions: [],
};

describe("Ransomware", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockImplementation(((u: string) =>
      Promise.resolve({
        data: u.endsWith("/ransomware") ? assessment : u.startsWith("/volumes") ? [volume] : u === "/snapshots" ? [snap] : [],
      })) as never);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    useUi.setState({ roleLevel: 0 });
  });

  it("assesses a volume and hides locking from an operator", async () => {
    useUi.setState({ roleLevel: ROLE_OPERATOR });
    renderView(<Ransomware />);
    fireEvent.click(await screen.findByRole("button", { name: "Assess share" }));
    expect(await screen.findByText("likely ransomware")).toBeInTheDocument();
    expect(screen.getByText("900 files renamed")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Protect share" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Lock nightly" })).not.toBeInTheDocument();
  });

  it("protects and locks only after the dialog is submitted", async () => {
    useUi.setState({ roleLevel: ROLE_ADMIN });
    const send = vi.spyOn(http, "request").mockResolvedValue({ data: {} } as never);
    renderView(<Ransomware />);
    fireEvent.click(await screen.findByRole("button", { name: "Protect share" }));
    expect(send).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Take locked snapshot" }));
    await waitFor(() =>
      expect(send).toHaveBeenCalledWith({ method: "post", url: "/volumes/vol_native_1/ransomware/protect", data: { retain_secs: 86400 } }),
    );
    await waitFor(() => expect(screen.queryByRole("button", { name: "Take locked snapshot" })).not.toBeInTheDocument());
    fireEvent.click(await screen.findByRole("button", { name: "Lock nightly" }));
    fireEvent.click(screen.getByRole("button", { name: "Lock snapshot" }));
    await waitFor(() =>
      expect(send).toHaveBeenCalledWith({ method: "post", url: "/snapshots/snap_1/lock", data: { retain_secs: 604800 } }),
    );
  });

  it("shows the proposal id a second admin needs, then confirms with it", async () => {
    useUi.setState({ roleLevel: ROLE_ADMIN });
    const send = vi.spyOn(http, "request").mockResolvedValue({ data: { proposal_id: "prop_9" } } as never);
    renderView(<Ransomware />);
    fireEvent.click(await screen.findByRole("button", { name: "Request unlock of nightly" }));
    fireEvent.change(screen.getByLabelText("Reason"), { target: { value: "false positive" } });
    fireEvent.click(screen.getByRole("button", { name: "Request unlock" }));
    expect(await screen.findByText("prop_9")).toBeInTheDocument();
    expect(send).toHaveBeenCalledWith({ method: "post", url: "/snapshots/snap_1/unlock/propose", data: { reason: "false positive" } });
    await waitFor(() => expect(screen.queryByRole("button", { name: "Request unlock" })).not.toBeInTheDocument());
    fireEvent.click(screen.getByRole("button", { name: "Confirm unlock of nightly" }));
    fireEvent.click(screen.getByRole("button", { name: "Unlock snapshot" }));
    await waitFor(() =>
      expect(send).toHaveBeenCalledWith({ method: "post", url: "/snapshots/snap_1/unlock/confirm", data: { proposal_id: "prop_9" } }),
    );
  });
});
