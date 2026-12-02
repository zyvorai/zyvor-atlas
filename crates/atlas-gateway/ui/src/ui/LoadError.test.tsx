// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { LoadError } from "./LoadError";
import { Table } from "./Table";

describe("LoadError", () => {
  it("shows the gateway message and retries", () => {
    const retry = vi.fn();
    render(<LoadError what="snapshots" message="503 backend down" onRetry={retry} />);
    expect(screen.getByRole("alert")).toHaveTextContent("Couldn't load snapshots.");
    expect(screen.getByText("503 backend down")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(retry).toHaveBeenCalled();
  });

  it("is what a failed Table shows", () => {
    const retry = vi.fn();
    render(<Table cols={[{ h: "Name", f: () => "x" }]} rows={undefined} error errorDetail="boom" onRetry={retry} />);
    expect(screen.getByText("boom")).toBeInTheDocument();
    expect(screen.queryByText(/Try refreshing|the request errored/)).not.toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(retry).toHaveBeenCalled();
  });
});
