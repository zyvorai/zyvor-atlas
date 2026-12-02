// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { toast } from "../api/client";
import { Toaster, toastMs } from "./Toaster";

const mount = () =>
  render(
    <MemoryRouter>
      <Toaster />
    </MemoryRouter>,
  );

describe("Toaster", () => {
  afterEach(() => vi.useRealTimers());

  it("keeps a failure on screen longer than a confirmation", () => {
    expect(toastMs("err")).toBeGreaterThan(toastMs("ok"));
  });

  it("can be dismissed", () => {
    mount();
    act(() => toast("saved", "ok"));
    expect(screen.getByText("saved")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Dismiss notification" }));
    expect(screen.queryByText("saved")).not.toBeInTheDocument();
  });

  it("links to where the work can be followed", () => {
    mount();
    act(() => toast("snap queued…", "info", { label: "View in Jobs", to: "/jobs" }));
    expect(screen.getByRole("link", { name: "View in Jobs" })).toHaveAttribute("href", "/jobs");
  });

  it("expires after its time", () => {
    vi.useFakeTimers();
    mount();
    act(() => toast("gone soon", "ok"));
    act(() => {
      vi.advanceTimersByTime(toastMs("ok") + 10);
    });
    expect(screen.queryByText("gone soon")).not.toBeInTheDocument();
  });
});
