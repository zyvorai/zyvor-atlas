// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { AlertTriangle } from "lucide-react";
import { Button } from "./kit";

/** The one "this list did not load" state: the gateway's own message, and a Retry wired to the refetch. */
export function LoadError({ what, message, onRetry }: { what?: string; message?: string; onRetry?: () => void }) {
  return (
    <div className="at-table-error" role="alert">
      <AlertTriangle size={18} aria-hidden />
      <span>{what ? `Couldn't load ${what}.` : "Couldn't load this."}</span>
      {message ? <span className="detail mono">{message}</span> : null}
      {onRetry ? (
        <Button size="sm" onClick={onRetry} className="mt-1">
          Retry
        </Button>
      ) : null}
    </div>
  );
}
