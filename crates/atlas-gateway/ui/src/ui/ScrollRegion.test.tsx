// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { describe, expect, it } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { ScrollRegion } from "./ScrollRegion";
import { Table } from "./Table";

const size = (el: HTMLElement, scrollWidth: number, clientWidth: number) => {
  Object.defineProperty(el, "scrollWidth", { configurable: true, value: scrollWidth });
  Object.defineProperty(el, "clientWidth", { configurable: true, value: clientWidth });
};

describe("ScrollRegion", () => {
  it("is a focusable, named region", () => {
    render(
      <ScrollRegion label="Things table">
        <table />
      </ScrollRegion>,
    );
    const r = screen.getByRole("region", { name: "Things table" });
    expect(r).toHaveAttribute("tabindex", "0");
  });

  it("hints at hidden columns only while there are some, and marks the edges", () => {
    const { container } = render(
      <ScrollRegion label="Wide">
        <table />
      </ScrollRegion>,
    );
    const r = screen.getByRole("region", { name: "Wide" });
    expect(screen.queryByTestId("scroll-hint")).not.toBeInTheDocument();
    size(r, 900, 390);
    fireEvent.scroll(r);
    expect(screen.getByTestId("scroll-hint")).toBeInTheDocument();
    expect(container.firstElementChild).toHaveClass("can-right");
    expect(container.firstElementChild).not.toHaveClass("can-left");
    r.scrollLeft = 510;
    fireEvent.scroll(r);
    expect(screen.queryByTestId("scroll-hint")).not.toBeInTheDocument();
    expect(container.firstElementChild).toHaveClass("can-left");
  });

  it("wraps every Table", () => {
    render(<Table panelTitle="Volumes" cols={[{ h: "Name", f: () => "x" }]} rows={[1]} />);
    expect(screen.getByRole("region", { name: "Volumes table" })).toBeInTheDocument();
  });
});
