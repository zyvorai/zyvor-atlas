// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { act, render } from "@testing-library/react";
import { MemoryRouter, useNavigate } from "react-router-dom";
import { describe, expect, it, vi } from "vitest";
import { useRefetchOnNavigate } from "./hooks";

describe("useRefetchOnNavigate", () => {
  it("refetches on a repeat navigation to the same path, not on mount", () => {
    const refetch = vi.fn();
    let go: () => void = () => {};
    function Page() {
      useRefetchOnNavigate(refetch);
      const nav = useNavigate();
      go = () => nav("/volumes");
      return null;
    }
    render(
      <MemoryRouter initialEntries={["/volumes"]}>
        <Page />
      </MemoryRouter>,
    );
    expect(refetch).not.toHaveBeenCalled();
    act(() => go());
    expect(refetch).toHaveBeenCalledTimes(1);
  });
});
