// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen } from "@testing-library/react";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import Access from "./Access";

const users = [
  { username: "admin", role: "admin", tenant_id: "global", level: 2, disabled: false, kind: "bootstrap" },
  { username: "acme-ops", role: "operator", tenant_id: "acme", level: 1, disabled: false, kind: "user" },
];

describe("Access tenant", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockResolvedValue({ data: users } as never);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("shows a Tenant column", async () => {
    renderView(<Access />);
    await flushQueries();
    expect(screen.getByText("Tenant")).toBeTruthy();
    expect(screen.getByText("acme")).toBeTruthy();
  });

  it("sends tenant_id when set and omits it when empty", async () => {
    const post = vi.spyOn(http, "post").mockResolvedValue({ data: {} } as never);
    renderView(<Access />);
    await flushQueries();
    fireEvent.change(screen.getByLabelText("Username"), { target: { value: "bob" } });
    fireEvent.change(screen.getByLabelText("Password"), { target: { value: "throwaway-pass-1" } });
    fireEvent.click(screen.getByRole("button", { name: /create user/i }));
    await flushQueries();
    expect(post).toHaveBeenLastCalledWith("/auth/users", {
      username: "bob",
      password: "throwaway-pass-1",
      role: "operator",
    });
    fireEvent.change(screen.getByLabelText("Username"), { target: { value: "bob" } });
    fireEvent.change(screen.getByLabelText("Password"), { target: { value: "throwaway-pass-1" } });
    fireEvent.change(screen.getByLabelText(/Tenant \(optional\)/), { target: { value: " acme " } });
    fireEvent.click(screen.getByRole("button", { name: /create user/i }));
    await flushQueries();
    expect(post).toHaveBeenLastCalledWith("/auth/users", {
      username: "bob",
      password: "throwaway-pass-1",
      role: "operator",
      tenant_id: "acme",
    });
  });

  it("blocks an invalid tenant id", async () => {
    renderView(<Access />);
    await flushQueries();
    fireEvent.change(screen.getByLabelText("Username"), { target: { value: "bob" } });
    fireEvent.change(screen.getByLabelText("Password"), { target: { value: "throwaway-pass-1" } });
    fireEvent.change(screen.getByLabelText(/Tenant \(optional\)/), { target: { value: "a b" } });
    const btn = screen.getByRole("button", { name: /create user/i }) as HTMLButtonElement;
    expect(btn.disabled).toBe(true);
  });
});
