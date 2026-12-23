// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
// One submission: what the agent says it did, what actually changed, and the decision.
import { useState, type ReactNode } from "react";
import { Link, useParams } from "react-router-dom";
import { useQueryClient } from "@tanstack/react-query";
import { AlertTriangle } from "lucide-react";
import { apiError, submit, submitJob } from "../api/client";
import { useInvalidate, useSubmission, useSubmissionChanges } from "../api/hooks";
import type { PathChange, Submission } from "../api/types";
import { useUi } from "../store/ui";
import { ROLE_OPERATOR } from "../lib/auth";
import { fmtBytes, timeAgo } from "../lib/format";
import { reviewWarnings, submissionKind } from "../lib/reviews";
import { Badge, Button, FormModal } from "../ui/kit";
import { LoadError } from "../ui/LoadError";
import { Pager } from "../ui/Pager";
import { Table } from "../ui/Table";
import { DetailPage, type DetailStat } from "../ui/templates/DetailPage";
import "./Reviews.css";

const CRUMBS = [
  { label: "Storage", to: "/" },
  { label: "Reviews", to: "/reviews" },
];

type Action = "approve" | "reject" | "publish";

export default function ReviewDetail() {
  const { id = "" } = useParams();
  // Keyed so a cursor or an open dialog never carries over to another submission.
  return <Review key={id} id={id} />;
}

function Review({ id }: { id: string }) {
  const { data: sub, isError, error, refetch } = useSubmission(id);
  const [limit, setLimit] = useState(100);
  // One cursor per page walked, so Prev can go back.
  const [cursors, setCursors] = useState<(string | undefined)[]>([undefined]);
  const changes = useSubmissionChanges(id, limit, cursors[cursors.length - 1]);
  const list = changes.data;
  const canDecide = useUi((s) => s.roleLevel) >= ROLE_OPERATOR;
  const [action, setAction] = useState<Action | null>(null);
  const qc = useQueryClient();
  const inv = useInvalidate();

  if (!sub) {
    return (
      <DetailPage crumbs={[...CRUMBS, { label: id }]} eyebrow={null} title="Review" state={isError ? "Couldn't load this submission." : "Loading submission…"}>
        {isError ? (
          <div className="at-panel">
            <LoadError what="the submission" message={apiError(error)} onRetry={() => refetch()} />
          </div>
        ) : null}
      </DetailPage>
    );
  }

  const restart = () => {
    setCursors([undefined]);
    void qc.resetQueries({ queryKey: ["submission-changes", id] });
  };
  const done = () => inv("submissions", "submission", "volumes");
  const path = `/submissions/${encodeURIComponent(id)}`;
  const warnings = list ? reviewWarnings(list) : [];
  const stats: DetailStat[] = (["created", "modified", "deleted", "renamed"] as const).map((k) => ({
    label: k.charAt(0).toUpperCase() + k.slice(1),
    value: list ? list.summary[k] : "—",
  }));
  const offset = (cursors.length - 1) * limit;

  return (
    <DetailPage
      crumbs={[...CRUMBS, { label: sub.workspace_name || id }]}
      eyebrow={<Badge kind={submissionKind(sub.state)} dot>{sub.state}</Badge>}
      title={sub.workspace_name || sub.workspace_id}
      state={stateLine(sub, list?.total)}
      actions={
        canDecide ? (
          <>
            {sub.state === "submitted" && (
              <>
                <Button variant="danger" onClick={() => setAction("reject")}>Reject</Button>
                <Button
                  variant="primary"
                  disabled={!list}
                  title={list ? undefined : "The change list has to load before approving"}
                  onClick={() => setAction("approve")}
                >
                  Approve
                </Button>
              </>
            )}
            {sub.state === "approved" && (
              <Button variant="primary" onClick={() => setAction("publish")}>Publish</Button>
            )}
          </>
        ) : null
      }
      stats={stats}
    >
      {warnings.length > 0 && (
        <div className="at-panel rv-warnings" role="alert">
          {warnings.map((w) => (
            <p key={w}>
              <AlertTriangle size={16} aria-hidden /> {w}
            </p>
          ))}
        </div>
      )}

      <div className="at-panel rv-facts">
        <p className="rv-summary">{sub.summary || "No summary was given."}</p>
        <dl>
          <Fact k="Submitted by" v={sub.submitted_by} />
          <Fact k="Submitted" v={timeAgo(sub.created_at)} />
          <Fact k="Tenant" v={sub.tenant_id} />
          <Fact k="Workspace" v={sub.workspace_id} />
          {sub.decided_by && <Fact k="Decided by" v={sub.decided_by} />}
          {sub.decided_at && <Fact k="Decided" v={timeAgo(sub.decided_at)} />}
          {sub.decision_reason && <Fact k="Reason" v={sub.decision_reason} />}
          {sub.published_volume_id && <Fact k="Published volume" v={<Link to="/volumes">{sub.published_volume_id}</Link>} />}
        </dl>
        {!canDecide && (sub.state === "submitted" || sub.state === "approved") && (
          <p className="rv-dim">Approving, rejecting and publishing need the operator role.</p>
        )}
      </div>

      {changes.isError ? (
        <div className="at-panel">
          <LoadError what="the change list" message={apiError(changes.error)} onRetry={restart} />
        </div>
      ) : (
        <Table
          soundings
          panelTitle="Changed paths"
          rows={list?.changes}
          pageTotal={list?.total}
          rowKey={(c, i) => `${i}:${c.change}:${c.path}`}
          empty="Nothing differs from the base snapshot."
          cols={[
            { h: "Path", f: (c) => <PathCell c={c} />, mono: true },
            { h: "Change", f: (c) => <Badge kind={c.change === "deleted" ? "danger" : "neutral"}>{c.change}</Badge> },
            { h: "Type", f: (c) => c.type },
            { h: "What", f: (c) => [c.replaced ? "replaced" : "", ...(c.changed || [])].filter(Boolean).join(", ") || "—" },
            { h: "Size", f: (c) => (c.size == null ? "—" : fmtBytes(c.size)) },
          ]}
          footer={
            list && (
              <Pager
                limit={limit}
                offset={offset}
                count={list.changes.length}
                total={list.total}
                noun="Changes"
                onOffset={(n) => {
                  if (changes.isPlaceholderData) return;
                  if (n < offset) setCursors((c) => c.slice(0, -1));
                  else if (list.next_cursor) setCursors((c) => [...c, list.next_cursor!]);
                }}
                onLimit={(n) => {
                  setLimit(n);
                  setCursors([undefined]);
                }}
              />
            )
          }
        />
      )}

      <FormModal
        open={action === "approve"}
        onClose={() => setAction(null)}
        title="Approve submission"
        submitLabel="Approve submission"
        fields={[{ name: "reason", label: "Reason", optional: true }]}
        onSubmit={(v) => submit("post", `${path}/approve`, { reason: v.reason }, "approve", done)}
      />
      <FormModal
        open={action === "reject"}
        onClose={() => setAction(null)}
        title="Reject submission"
        submitLabel="Reject submission"
        danger
        fields={[{ name: "reason", label: "Reason", hint: "The workspace becomes active again." }]}
        onSubmit={(v) => submit("post", `${path}/reject`, { reason: v.reason }, "reject", done)}
      />
      <FormModal
        open={action === "publish"}
        onClose={() => setAction(null)}
        title="Publish submission"
        submitLabel="Publish submission"
        fields={[{ name: "name", label: "New filesystem name", hint: "Creates an independent filesystem. The source is not changed." }]}
        onSubmit={(v) => submitJob("post", `${path}/publish`, { name: v.name.trim() }, "publish", done)}
      />
    </DetailPage>
  );
}

function stateLine(s: Submission, total: number | undefined): string {
  const count = total === undefined ? "" : ` ${total} changed path${total === 1 ? "" : "s"}.`;
  switch (s.state) {
    case "submitted":
      return `Waiting for review.${count} The submitter and the workspace owner cannot approve it.`;
    case "approved":
      return `Approved, not yet published.${count}`;
    case "rejected":
      return `Rejected.${count}`;
    default:
      return `Published.${count}`;
  }
}

function PathCell({ c }: { c: PathChange }) {
  return (
    <span className="rv-path">
      {c.from ? <span className="rv-dim">{c.from} → </span> : null}
      {c.path}
    </span>
  );
}

function Fact({ k, v }: { k: string; v: ReactNode }) {
  return (
    <div>
      <dt>{k}</dt>
      <dd>{v || "—"}</dd>
    </div>
  );
}
