// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen } from "@testing-library/react";
import { useLocation } from "react-router-dom";
import { flushQueries, renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import { useUi } from "../store/ui";
import { ROLE_ADMIN } from "../lib/auth";
import Overview from "./Overview";
import Volumes from "./Volumes";

function Where() {
  const l = useLocation();
  return <output data-testid="where">{l.pathname + l.search}</output>;
}

describe("Overview New volume", () => {
  beforeEach(() => {
    stubFetch();
    vi.spyOn(http, "get").mockResolvedValue({ data: [] } as never);
    useUi.setState({ roleLevel: ROLE_ADMIN });
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
  });

  it("navigates to the volumes page with the create flag", async () => {
    renderView(
      <>
        <Overview />
        <Where />
      </>,
    );
    fireEvent.click(await screen.findByRole("button", { name: "New volume" }));
    expect(screen.getByTestId("where")).toHaveTextContent("/volumes?new=1");
  });

  it("is honoured by Volumes: the create dialog opens and the flag is stripped", async () => {
    renderView(
      <>
        <Volumes />
        <Where />
      </>,
      "/volumes?new=1",
    );
    expect(await screen.findByRole("dialog", { name: "Create volume" })).toBeInTheDocument();
    await flushQueries();
    expect(screen.getByTestId("where")).toHaveTextContent(/^\/volumes$/);
  });
});
