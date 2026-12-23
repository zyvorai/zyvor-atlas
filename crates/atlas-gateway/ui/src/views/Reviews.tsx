// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { useState } from "react";
import { useNavigate } from "react-router-dom";
import { apiError } from "../api/client";
import { useSubmissions } from "../api/hooks";
import type { SubmissionState } from "../api/types";
import { Badge } from "../ui/kit";
import { ListPage } from "../ui/templates/ListPage";
import { navCrumbs } from "../nav/routes";
import { Table } from "../ui/Table";
import { timeAgo } from "../lib/format";
import { submissionKind } from "../lib/reviews";
import "./Reviews.css";

const FILTERS: ("" | SubmissionState)[] = ["", "submitted", "approved", "rejected", "published"];

export default function Reviews() {
  const [filter, setFilter] = useState<"" | SubmissionState>("");
  const { data, isError, error, refetch } = useSubmissions(filter || undefined);
  const nav = useNavigate();
  const n = data?.length || 0;
  const waiting = (data || []).filter((s) => s.state === "submitted").length;
  return (
    <ListPage
      crumbs={navCrumbs("reviews")}
      eyebrow={null}
      title="Reviews"
      state={
        !data
          ? isError
            ? "Couldn't load submissions."
            : "Loading submissions…"
          : waiting
            ? `${waiting} waiting for review.`
            : n
              ? `${n} submission${n === 1 ? "" : "s"}, none waiting for review.`
              : filter
                ? `No ${filter} submissions.`
                : "Nothing to review. A submission appears when an agent submits its workspace."
      }
    >
      <div className="at-chips" role="group" aria-label="Filter by state">
        {FILTERS.map((f) => (
          <button
            key={f}
            type="button"
            className={filter === f ? "at-chip on" : "at-chip"}
            aria-pressed={filter === f}
            onClick={() => setFilter(f)}
          >
            {f || "all"}
          </button>
        ))}
      </div>
      <Table
        soundings
        panelTitle="Submissions"
        rows={data}
        error={isError}
        errorDetail={isError ? apiError(error) : undefined}
        onRetry={() => refetch()}
        rowKey={(s) => s.id}
        onRow={(s) => nav(`/reviews/${encodeURIComponent(s.id)}`)}
        empty="No submissions."
        cols={[
          { h: "Workspace", f: (s) => s.workspace_name || s.workspace_id, sortKey: (s) => s.workspace_name },
          { h: "State", f: (s) => <Badge kind={submissionKind(s.state)} dot>{s.state}</Badge>, sortKey: (s) => s.state },
          { h: "Summary", f: (s) => <span className="rv-clip">{s.summary || "—"}</span> },
          { h: "Submitted by", f: (s) => s.submitted_by, mono: true },
          { h: "Tenant", f: (s) => s.tenant_id, mono: true },
          { h: "When", f: (s) => <span className="rv-dim">{timeAgo(s.created_at)}</span>, sortKey: (s) => s.created_at },
        ]}
      />
    </ListPage>
  );
}
