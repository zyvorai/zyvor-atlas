// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { describe, expect, it } from "vitest";
import { FormModal } from "./kit";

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
