// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { describe, expect, it, vi } from "vitest";
import { act, render, screen } from "@testing-library/react";
import { QueryClientProvider, focusManager, useQuery } from "@tanstack/react-query";
import { makeQueryClient } from "./queryClient";

function List({ fetcher }: { fetcher: () => Promise<string> }) {
  const { data } = useQuery({ queryKey: ["list"], queryFn: fetcher });
  return <div>{data ?? "loading"}</div>;
}

describe("query client", () => {
  it("refetches a stale list when the window regains focus, not a fresh one", async () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    const fetcher = vi.fn().mockResolvedValue("rows");
    render(
      <QueryClientProvider client={makeQueryClient()}>
        <List fetcher={fetcher} />
      </QueryClientProvider>,
    );
    await screen.findByText("rows");
    expect(fetcher).toHaveBeenCalledTimes(1);
    // Still fresh: regaining focus right away must not hit the gateway again.
    await act(async () => focusManager.setFocused(true));
    expect(fetcher).toHaveBeenCalledTimes(1);
    vi.setSystemTime(Date.now() + 10_000);
    await act(async () => {
      focusManager.setFocused(false);
      focusManager.setFocused(true);
    });
    expect(fetcher).toHaveBeenCalledTimes(2);
    vi.useRealTimers();
  });

  it("is configured to refetch on focus", () => {
    expect(makeQueryClient().getDefaultOptions().queries?.refetchOnWindowFocus).toBe(true);
  });
});
