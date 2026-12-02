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

  it("holds a toast while hovered and resumes with the time that was left", () => {
    vi.useFakeTimers();
    mount();
    act(() => toast("read me", "ok"));
    const item = screen.getByText("read me").parentElement!;
    act(() => {
      vi.advanceTimersByTime(toastMs("ok") - 1000);
    });
    fireEvent.mouseEnter(item);
    act(() => {
      vi.advanceTimersByTime(60_000);
    });
    expect(screen.getByText("read me")).toBeInTheDocument();
    fireEvent.mouseLeave(item);
    act(() => {
      vi.advanceTimersByTime(900);
    });
    expect(screen.getByText("read me")).toBeInTheDocument();
    act(() => {
      vi.advanceTimersByTime(200);
    });
    expect(screen.queryByText("read me")).not.toBeInTheDocument();
  });

  it("holds a toast while something inside it has keyboard focus", () => {
    vi.useFakeTimers();
    mount();
    act(() => toast("focus me", "ok"));
    const close = screen.getByRole("button", { name: "Dismiss notification" });
    fireEvent.focus(close);
    act(() => {
      vi.advanceTimersByTime(60_000);
    });
    expect(screen.getByText("focus me")).toBeInTheDocument();
    fireEvent.blur(close);
    act(() => {
      vi.advanceTimersByTime(toastMs("ok") + 10);
    });
    expect(screen.queryByText("focus me")).not.toBeInTheDocument();
  });
});
