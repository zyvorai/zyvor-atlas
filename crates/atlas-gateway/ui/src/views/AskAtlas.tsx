// Copyright (c) 2027 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
// Ask your data — a plain-language question answered by the configured model over a read-only view.
import { useState, type FormEvent } from "react";
import { MessageSquare, Sparkles } from "lucide-react";
import { apiError, http } from "../api/client";
import type { AskResponse } from "../api/types";
import { Badge, Button } from "../ui/kit";

export default function AskAtlas() {
  const [question, setQuestion] = useState("");
  const [result, setResult] = useState<AskResponse>();
  const [error, setError] = useState("");
  const [loading, setLoading] = useState(false);

  async function ask(e: FormEvent) {
    e.preventDefault();
    setLoading(true);
    setError("");
    setResult(undefined);
    try {
      const { data } = await http.post<AskResponse>("/ai/ask", { question });
      setResult(data);
    } catch (err) {
      setError(apiError(err));
    } finally {
      setLoading(false);
    }
  }

  return (
    <form className="at-panel" onSubmit={ask}>
      <div className="at-panel-bar">
        <MessageSquare size={16} aria-hidden />
        <h2 className="at-caption">Ask your data</h2>
        <span className="grow" />
        <Badge kind="info">read-only</Badge>
      </div>
      <div className="adv-form">
        <textarea
          className="field adv-question"
          rows={2}
          maxLength={512}
          value={question}
          aria-label="Data question"
          placeholder="Which volumes are unhealthy?"
          onChange={(e) => setQuestion(e.target.value)}
        />
        <div className="adv-toolbar">
          <span className="adv-grow adv-note">
            Sends resource names, states and capacity figures to the configured model endpoint.
          </span>
          <Button type="submit" variant="primary" icon={Sparkles} loading={loading} disabled={!question.trim()}>
            Ask
          </Button>
        </div>
        {error ? <div role="alert" className="at-fail">{error}</div> : null}
        {result ? (
          <div className="adv-result" aria-live="polite">
            <p className="adv-copy" style={{ whiteSpace: "pre-wrap" }}>{result.answer}</p>
            <div className="adv-note">
              {result.model} · {result.scope} data · {result.sent.volumes} of {result.sent.volumes_total} volumes sent ·
              model output, check it against the inventory
            </div>
          </div>
        ) : null}
      </div>
    </form>
  );
}
