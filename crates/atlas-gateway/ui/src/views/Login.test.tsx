// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, describe, expect, it, vi } from "vitest";
import { screen } from "@testing-library/react";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { Login } from "./Login";

describe("Login", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it("renders the sign-in form without a live gateway", async () => {
    stubFetch();
    renderView(<Login />);
    await flushQueries();
    expect(screen.getByLabelText("Account")).toBeInTheDocument();
    expect(screen.getByLabelText("Username")).toBeInTheDocument();
  });

  it("tells the operator how to find or set the credentials without showing any", async () => {
    stubFetch();
    renderView(<Login />);
    await flushQueries();
    const help = screen.getByText("Where do I find the username and password?").closest("details")!;
    expect(help).toHaveTextContent("The administrator username is admin");
    expect(help).toHaveTextContent(
      "kubectl -n zyvor-system get secret atlas-gateway-auth -o jsonpath='{.data.admin-password}' | base64 -d",
    );
    expect(help).toHaveTextContent("ATLAS_ADMIN_PASSWORD");
    expect(help).toHaveTextContent("rollout restart deploy/atlas-gateway");
    expect(help.textContent).not.toContain("Admin@321");
    expect(help.textContent?.toLowerCase()).not.toContain("default password");
  });
});
