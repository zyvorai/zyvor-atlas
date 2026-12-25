// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import { ConfirmHost } from "../ui/confirm";
import Access from "./Access";

describe("Access", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockResolvedValue({ data: [] } as never);
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("renders without a live gateway", async () => {
    const { container } = renderView(<Access />);
    await flushQueries();
    expect(container).not.toBeEmptyDOMElement();
  });
});

describe("Access token revocation", () => {
  beforeEach(() => stubFetch());
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("lists revoked tokens and revokes by id after confirmation", async () => {
    vi.spyOn(http, "get").mockImplementation(((u: string) =>
      Promise.resolve({
        data: u === "/auth/tokens/revoked" ? [{ jti: "jti_old", revoked_by: "admin", revoked_at: "2026-01-01T00:00:00Z" }] : [],
      })) as never);
    const post = vi.spyOn(http, "post").mockResolvedValue({ data: {} } as never);
    renderView(
      <>
        <Access />
        <ConfirmHost />
      </>,
    );
    expect(await screen.findByText("jti_old")).toBeInTheDocument();
    fireEvent.change(screen.getByLabelText("Token ID (jti)"), { target: { value: "jti_new" } });
    fireEvent.click(screen.getByRole("button", { name: "Revoke token" }));
    expect(post).not.toHaveBeenCalled();
    // The dialog's button has the same name and comes last.
    fireEvent.click(screen.getAllByRole("button", { name: "Revoke token" }).pop()!);
    await waitFor(() => expect(post).toHaveBeenCalledWith("/auth/tokens/jti_new/revoke"));
  });
});
