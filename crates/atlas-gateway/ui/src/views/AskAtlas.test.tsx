// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { renderView } from "../test/renderView";
import { http } from "../api/client";
import AskAtlas from "./AskAtlas";

function submit(question: string) {
  fireEvent.change(screen.getByLabelText("Data question"), { target: { value: question } });
  fireEvent.click(screen.getByRole("button", { name: "Ask" }));
}

describe("AskAtlas", () => {
  afterEach(() => vi.restoreAllMocks());

  it("posts the question and shows the answer with what was sent", async () => {
    const post = vi.spyOn(http, "post").mockResolvedValue({
      data: {
        answer: "Two volumes.", model: "mock-model", generated_at: "now", scope: "platform",
        sent: { volumes: 2, volumes_total: 2, clusters: 1, pools: 1, osds: 3, alerts: 0, gpus: 0 },
        can_execute: false,
      },
    } as never);
    renderView(<AskAtlas />);
    submit("how many volumes?");
    await waitFor(() => expect(screen.getByText("Two volumes.")).toBeInTheDocument());
    expect(post).toHaveBeenCalledWith("/ai/ask", { question: "how many volumes?" });
    expect(screen.getByText(/2 of 2 volumes sent/)).toBeInTheDocument();
  });

  it("shows the gateway error when the assistant is off", async () => {
    vi.spyOn(http, "post").mockRejectedValue(new Error("the data assistant is off"));
    renderView(<AskAtlas />);
    submit("how many volumes?");
    await waitFor(() => expect(screen.getByRole("alert")).toHaveTextContent("the data assistant is off"));
  });
});
