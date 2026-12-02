// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { useEffect, useState } from "react";
import { Link } from "react-router-dom";
import { CheckCircle2, Info, X, XCircle } from "lucide-react";
import { onClearToasts, onToast, type Toast } from "../api/client";

/** How long a toast stays: a failure carries text to read (and copy), so it outlasts a confirmation. */
export const toastMs = (kind: Toast["kind"]) => (kind === "err" ? 12000 : 4500);

export function Toaster() {
  const [items, setItems] = useState<Toast[]>([]);
  useEffect(() => {
    const offToast = onToast((t) => {
      setItems((s) => [...s, t]);
      setTimeout(() => setItems((s) => s.filter((x) => x.id !== t.id)), toastMs(t.kind));
    });
    const offClear = onClearToasts(() => setItems([]));
    return () => {
      offToast();
      offClear();
    };
  }, []);
  const dismiss = (id: number) => setItems((s) => s.filter((x) => x.id !== id));
  return (
    <div className="at-toaster" role="status" aria-live="polite">
      {items.map((t) => (
        <div key={t.id} className={`at-glass at-toast-item ${t.kind}`}>
          {t.kind === "ok" ? (
            <CheckCircle2 size={17} aria-hidden />
          ) : t.kind === "err" ? (
            <XCircle size={17} aria-hidden />
          ) : (
            <Info size={17} aria-hidden />
          )}
          <span className="min-w-0 break-words">{t.msg}</span>
          {t.action ? (
            <Link to={t.action.to} className="a-link at-toast-action" onClick={() => dismiss(t.id)}>
              {t.action.label}
            </Link>
          ) : null}
          <button type="button" className="at-toast-close" aria-label="Dismiss notification" onClick={() => dismiss(t.id)}>
            <X size={14} aria-hidden />
          </button>
        </div>
      ))}
    </div>
  );
}
