// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { Copyable } from "./kit";
import { Table } from "./Table";

describe("Copyable", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("copies with an accessible name and announces it without opening the row", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    vi.stubGlobal("navigator", { ...navigator, clipboard: { writeText } });
    const open = vi.fn();
    render(
      <Table
        cols={[{ h: "ID", f: (r: { id: string }) => <Copyable text={r.id} label={`volume ID ${r.id}`} /> }]}
        rows={[{ id: "vol_1" }]}
        onRow={open}
      />,
    );
    fireEvent.click(screen.getByRole("button", { name: "Copy volume ID vol_1" }));
    expect(writeText).toHaveBeenCalledWith("vol_1");
    await waitFor(() => expect(screen.getByRole("status")).toHaveTextContent("Copied volume ID vol_1"));
    expect(open).not.toHaveBeenCalled();
  });
});
