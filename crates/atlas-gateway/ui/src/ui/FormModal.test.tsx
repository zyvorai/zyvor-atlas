// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it } from "vitest";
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
