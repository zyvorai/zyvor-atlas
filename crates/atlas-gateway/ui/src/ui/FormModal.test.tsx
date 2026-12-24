// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { FormModal, Modal } from "./kit";

describe("FormModal failure", () => {
  it("keeps the reason in the form and moves focus to it", async () => {
    render(
      <FormModal open onClose={() => {}} title="t" fields={[{ name: "n", label: "Name", value: "v" }]} onSubmit={() => Promise.reject(new Error("boom"))} />,
    );
    fireEvent.click(screen.getByRole("button", { name: "Create" }));
    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toBe("boom");
    await waitFor(() => expect(document.activeElement).toBe(alert));
    expect((screen.getByRole("textbox", { name: "Name" }) as HTMLInputElement).value).toBe("v");
  });
});

describe("Modal keyboard focus", () => {
  it("moves focus into the dialog and keeps Tab inside it", () => {
    render(
      <>
        <button>behind</button>
        <Modal open onClose={() => {}} title="t">
          <button>one</button>
          <button>two</button>
        </Modal>
      </>,
    );
    const dialog = screen.getByRole("dialog");
    expect(dialog.contains(document.activeElement)).toBe(true);
    screen.getByRole("button", { name: "two" }).focus();
    fireEvent.keyDown(screen.getByRole("button", { name: "two" }), { key: "Tab" });
    expect(dialog.contains(document.activeElement)).toBe(true);
    expect(document.activeElement).not.toBe(screen.getByRole("button", { name: "behind" }));
  });
});

describe("FormModal Enter key", () => {
  const open = (props: { danger?: boolean; value?: string; onSubmit: () => Promise<void> }) =>
    render(<FormModal open onClose={() => {}} title="t" fields={[{ name: "n", label: "Name", value: props.value }]} {...props} />);
  const enter = () => fireEvent.keyDown(screen.getByRole("textbox", { name: "Name" }), { key: "Enter" });

  it("submits once, even when pressed twice", async () => {
    const onSubmit = vi.fn(() => Promise.resolve());
    open({ value: "v", onSubmit });
    enter();
    enter();
    await waitFor(() => expect(onSubmit).toHaveBeenCalledTimes(1));
    expect(onSubmit).toHaveBeenCalledWith({ n: "v" });
  });

  it("does nothing while a required field is empty", () => {
    const onSubmit = vi.fn(() => Promise.resolve());
    open({ onSubmit });
    enter();
    expect(onSubmit).not.toHaveBeenCalled();
  });

  it("leaves destructive forms to the button", () => {
    const onSubmit = vi.fn(() => Promise.resolve());
    open({ value: "v", danger: true, onSubmit });
    enter();
    expect(onSubmit).not.toHaveBeenCalled();
  });
});
