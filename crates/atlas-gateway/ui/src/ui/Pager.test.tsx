// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, renderHook, act, screen } from "@testing-library/react";
import { Pager, usePager } from "./Pager";

const props = { limit: 100, noun: "Volumes", onOffset: () => {}, onLimit: () => {} };

describe("Pager", () => {
  it("renders nothing without a total or when everything fits one page", () => {
    const { container, rerender } = render(<Pager {...props} offset={0} count={100} total={undefined} />);
    expect(container).toBeEmptyDOMElement();
    rerender(<Pager {...props} offset={0} count={100} total={100} />);
    expect(container).toBeEmptyDOMElement();
  });

  it("shows the range in a live region and steps by the page size", () => {
    const onOffset = vi.fn();
    render(<Pager {...props} onOffset={onOffset} offset={100} count={100} total={1243} />);
    expect(screen.getByRole("status")).toHaveTextContent("101-200 of 1,243");
    expect(screen.getByRole("status")).toHaveAttribute("aria-live", "polite");
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    expect(onOffset).toHaveBeenLastCalledWith(200);
    fireEvent.click(screen.getByRole("button", { name: "Previous page" }));
    expect(onOffset).toHaveBeenLastCalledWith(0);
  });

  it("disables Prev on the first page and Next on the last", () => {
    const { rerender } = render(<Pager {...props} offset={0} count={100} total={250} />);
    expect(screen.getByRole("button", { name: "Previous page" })).toBeDisabled();
    expect(screen.getByRole("button", { name: "Next page" })).toBeEnabled();
    rerender(<Pager {...props} offset={200} count={50} total={250} />);
    expect(screen.getByRole("status")).toHaveTextContent("201-250 of 250");
    expect(screen.getByRole("button", { name: "Next page" })).toBeDisabled();
  });

  it("offers 50/100/250 and reports a change", () => {
    const onLimit = vi.fn();
    render(<Pager {...props} onLimit={onLimit} offset={0} count={100} total={500} />);
    const select = screen.getByRole("combobox", { name: "Rows per page" });
    expect(Array.from((select as HTMLSelectElement).options).map((o) => o.value)).toEqual(["50", "100", "250"]);
    fireEvent.change(select, { target: { value: "250" } });
    expect(onLimit).toHaveBeenCalledWith(250);
  });

  it("treats the total as a floor when approximate", () => {
    render(<Pager {...props} approx offset={0} count={100} total={100} />);
    expect(screen.getByRole("status")).toHaveTextContent("1-100 of 100+");
    expect(screen.getByRole("button", { name: "Next page" })).toBeEnabled();
  });

  it("approximate pager on a short last page has no Next and no plus", () => {
    render(<Pager {...props} approx offset={100} count={30} total={130} />);
    expect(screen.getByRole("status")).toHaveTextContent("101-130 of 130");
    expect(screen.getByRole("status")).not.toHaveTextContent("+");
    expect(screen.getByRole("button", { name: "Next page" })).toBeDisabled();
  });
});

describe("usePager", () => {
  it("changing the page size returns to the first page", () => {
    const { result } = renderHook(() => usePager());
    act(() => result.current.setOffset(200));
    expect(result.current.page).toEqual({ limit: 100, offset: 200 });
    act(() => result.current.setSize(50));
    expect(result.current.page).toEqual({ limit: 50, offset: 0 });
  });
});
