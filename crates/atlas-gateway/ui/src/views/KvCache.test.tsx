// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { afterEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { renderView } from "../test/renderView";
import { http } from "../api/client";
import type { StorageBucket } from "../api/types";
import { ConfirmHost } from "../ui/confirm";
import KvCache from "./KvCache";

const bucket: StorageBucket = { id: "bkt_1", tenant_id: "global", name: "kv", state: "bound" };
const location = { id: "kvc_1", name: "llama", bucket_id: "bkt_1", prefix: "lmcache/", max_bytes: 0, max_age_secs: 3600 };

describe("KvCache", () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it("previews a cleanup and deletes only after confirmation", async () => {
    vi.spyOn(http, "get").mockResolvedValue({ data: [location] } as never);
    const post = vi
      .spyOn(http, "post")
      .mockResolvedValue({ data: { planned_objects: 2, planned_bytes: 10 } } as never);
    renderView(
      <>
        <KvCache bucket={bucket} onClose={() => {}} />
        <ConfirmHost />
      </>,
    );
    fireEvent.click(await screen.findByRole("button", { name: "Clean up…" }));
    await screen.findByText(/would be deleted/);
    expect(post).toHaveBeenCalledTimes(1);
    expect(post).toHaveBeenLastCalledWith("/kv-cache/kvc_1/cleanup", { apply: false });
    fireEvent.click(screen.getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(post).toHaveBeenLastCalledWith("/kv-cache/kvc_1/cleanup", { apply: true }));
  });
});
