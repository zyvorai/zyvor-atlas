// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { describe, expect, it } from "vitest";
import { fireEvent, render, screen, within } from "@testing-library/react";
import { FILTER_AT, PAGE, Table } from "./Table";

const rows = (n: number) => Array.from({ length: n }, (_, i) => ({ id: `r${i}`, name: `item-${i}` }));
const cols = [{ h: "Name", f: (r: { name: string }) => r.name }];

describe("Table", () => {
  it("offers no filter on a short list", () => {
    render(<Table cols={cols} rows={rows(FILTER_AT)} />);
    expect(screen.queryByRole("searchbox", { name: "Filter rows" })).not.toBeInTheDocument();
  });

  it("filters a long list and says how many match", () => {
    render(<Table soundings panelTitle="Things" cols={cols} rows={rows(30)} />);
    fireEvent.change(screen.getByRole("searchbox", { name: "Filter rows" }), { target: { value: "ITEM-2" } });
    // item-2 and item-20..29
    expect(screen.getAllByRole("row")).toHaveLength(1 + 11);
    expect(screen.getByText("11 of 30 match")).toBeInTheDocument();
    expect(screen.getByText("11 of 30 shown")).toBeInTheDocument();
  });

  it("says when nothing matches", () => {
    render(<Table cols={cols} rows={rows(20)} />);
    fireEvent.change(screen.getByRole("searchbox", { name: "Filter rows" }), { target: { value: "zzz" } });
    expect(screen.getByText(/No rows match/)).toBeInTheDocument();
  });

  it("renders a very long list a page at a time", () => {
    render(<Table cols={cols} rows={rows(PAGE + 40)} />);
    expect(screen.getAllByRole("row")).toHaveLength(1 + PAGE);
    expect(screen.getByText(`Showing ${PAGE} of ${PAGE + 40}`)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Show 40 more" }));
    expect(screen.getAllByRole("row")).toHaveLength(1 + PAGE + 40);
    expect(screen.queryByText(/Showing/)).not.toBeInTheDocument();
  });

  it("matches on a custom searchText", () => {
    render(<Table cols={cols} rows={rows(20)} searchText={(r) => r.id} />);
    fireEvent.change(screen.getByRole("searchbox", { name: "Filter rows" }), { target: { value: "r19" } });
    const table = screen.getByRole("table");
    expect(within(table).getAllByRole("row")).toHaveLength(2);
  });
});
