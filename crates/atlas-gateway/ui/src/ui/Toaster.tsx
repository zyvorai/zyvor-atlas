// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { useEffect, useRef, useState } from "react";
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
        <ToastItem key={t.id} t={t} onDismiss={() => dismiss(t.id)} />
      ))}
    </div>
  );
}

/** One toast. Its timer runs only while the pointer and keyboard focus are elsewhere, so a message
 * being read (or its text selected to copy) is not taken away; it restarts with the time still left. */
function ToastItem({ t, onDismiss }: { t: Toast; onDismiss: () => void }) {
  const [hover, setHover] = useState(false);
  const [focus, setFocus] = useState(false);
  const paused = hover || focus;
  const left = useRef(toastMs(t.kind));
  const dismiss = useRef(onDismiss);
  useEffect(() => {
    dismiss.current = onDismiss;
  });
  useEffect(() => {
    if (paused) return;
    const started = Date.now();
    const id = setTimeout(() => dismiss.current(), left.current);
    return () => {
      clearTimeout(id);
      left.current = Math.max(0, left.current - (Date.now() - started));
    };
  }, [paused]);
  return (
    <div
      className={`at-glass at-toast-item ${t.kind}`}
      onMouseEnter={() => setHover(true)}
      onMouseLeave={() => setHover(false)}
      onFocus={() => setFocus(true)}
      onBlur={(e) => {
        if (!e.currentTarget.contains(e.relatedTarget as Node | null)) setFocus(false);
      }}
    >
      {t.kind === "ok" ? (
        <CheckCircle2 size={17} aria-hidden />
      ) : t.kind === "err" ? (
        <XCircle size={17} aria-hidden />
      ) : (
        <Info size={17} aria-hidden />
      )}
      <span className="min-w-0 break-words">{t.msg}</span>
      {t.action ? (
        <Link to={t.action.to} className="a-link at-toast-action" onClick={() => onDismiss()}>
          {t.action.label}
        </Link>
      ) : null}
      <button type="button" className="at-toast-close" aria-label="Dismiss notification" onClick={() => onDismiss()}>
        <X size={14} aria-hidden />
      </button>
    </div>
  );
}
