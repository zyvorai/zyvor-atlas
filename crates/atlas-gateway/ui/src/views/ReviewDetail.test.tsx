// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { Route, Routes } from "react-router-dom";
import { renderView, stubFetch } from "../test/renderView";
import { http } from "../api/client";
import { useUi } from "../store/ui";
import { ROLE_OPERATOR, ROLE_VIEWER } from "../lib/auth";
import ReviewDetail from "./ReviewDetail";

const sub = (over: object = {}) => ({
  id: "sub_1",
  workspace_id: "ws_1",
  workspace_name: "agent-run",
  tenant_id: "default",
  state: "submitted",
  summary: "Fixed the report",
  submitted_by: "agent-7",
  decided_by: null,
  decision_reason: null,
  published_volume_id: null,
  created_at: "2026-12-01T00:00:00Z",
  decided_at: null,
  ...over,
});

const changes = (over: object = {}) => ({
  total: 1,
  summary: { created: 1, modified: 0, deleted: 0, renamed: 0 },
  changes: [{ path: "/out/report.md", change: "created", type: "file", ino: 41, size: 5120 }],
  next_cursor: null,
  ...over,
});

function mount(submission: object, list: (url: string) => object = () => changes()) {
  const get = vi.spyOn(http, "get").mockImplementation(((url: string) =>
    Promise.resolve({ data: url.includes("/changes") ? list(url) : submission })) as never);
  renderView(
    <Routes>
      <Route path="/reviews/:id" element={<ReviewDetail />} />
    </Routes>,
    "/reviews/sub_1",
  );
  return get;
}

describe("ReviewDetail", () => {
  beforeEach(() => {
    stubFetch();
    useUi.setState({ roleLevel: ROLE_OPERATOR });
  });
  afterEach(() => {
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    useUi.setState({ roleLevel: ROLE_VIEWER });
  });

  it("shows the summary and the changed paths", async () => {
    mount(sub());
    expect(await screen.findByText("Fixed the report")).toBeInTheDocument();
    expect(await screen.findByText("/out/report.md")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Approve" })).toBeEnabled();
    expect(screen.queryByRole("button", { name: "Publish" })).not.toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("warns about mass deletion", async () => {
    mount(sub(), () => changes({ total: 200, summary: { created: 0, modified: 0, deleted: 200, renamed: 0 } }));
    expect(await screen.findByText("Mass deletion", { exact: false })).toBeInTheDocument();
  });

  it("offers no decision to a viewer", async () => {
    useUi.setState({ roleLevel: ROLE_VIEWER });
    mount(sub());
    expect(await screen.findByText("need the operator role", { exact: false })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Approve" })).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Reject" })).not.toBeInTheDocument();
  });

  it("offers Publish only once approved", async () => {
    mount(sub({ state: "approved", decided_by: "alex" }));
    expect(await screen.findByRole("button", { name: "Publish" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Approve" })).not.toBeInTheDocument();
  });

  it("shows the server's refusal to approve", async () => {
    mount(sub());
    const req = vi.spyOn(http, "request").mockRejectedValue({
      response: { status: 403, data: { error: { message: "the submitter cannot approve" } } },
    });
    await screen.findByText("/out/report.md");
    fireEvent.click(screen.getByRole("button", { name: "Approve" }));
    const dialog = screen.getByRole("dialog");
    fireEvent.click(within(dialog).getByRole("button", { name: "Approve submission" }));
    expect(await within(dialog).findByRole("alert")).toHaveTextContent("the submitter cannot approve");
    expect(req).toHaveBeenCalledWith({ method: "post", url: "/submissions/sub_1/approve", data: { reason: "" } });
  });

  it("follows the cursor to the next page", async () => {
    const get = mount(sub(), (url) =>
      url.includes("cursor=c2")
        ? changes({ total: 101, changes: [{ path: "/last", change: "created", type: "file", ino: 2 }] })
        : changes({ total: 101, next_cursor: "c2" }),
    );
    await screen.findByText("/out/report.md");
    fireEvent.click(screen.getByRole("button", { name: "Next page" }));
    expect(await screen.findByText("/last")).toBeInTheDocument();
    await waitFor(() => expect(get).toHaveBeenCalledWith("/submissions/sub_1/changes?limit=100&cursor=c2"));
  });
});
