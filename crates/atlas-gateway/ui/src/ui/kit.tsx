// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
// Atlas primitives, styled by the design system in ../design.
import React, { useEffect, useId, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Loader2, X } from "lucide-react";
import { cx } from "../lib/format";
import { apiError } from "../api/client";

/** Close an overlay on Escape. */
function useEscape(active: boolean, onClose: () => void) {
  useEffect(() => {
    if (!active) return;
    const h = (e: KeyboardEvent) => e.key === "Escape" && onClose();
    window.addEventListener("keydown", h);
    return () => window.removeEventListener("keydown", h);
  }, [active, onClose]);
}

const TABBABLE =
  'a[href], button:not([disabled]), input:not([disabled]):not([hidden]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex="-1"])';

/** Keyboard focus for a modal panel: move into it on open, keep Tab inside it, and hand focus back to
 * whatever opened it on close. */
function useModalFocus<T extends HTMLElement>(open: boolean) {
  const ref = useRef<T>(null);
  useEffect(() => {
    if (!open) return;
    const opener = document.activeElement as HTMLElement | null;
    ref.current?.focus();
    return () => {
      if (opener?.isConnected) opener.focus();
    };
  }, [open]);
  const onKeyDown = (e: React.KeyboardEvent) => {
    const root = ref.current;
    if (e.key !== "Tab" || !root) return;
    const items = root.querySelectorAll<HTMLElement>(TABBABLE);
    const first = items[0];
    const last = items[items.length - 1];
    const at = document.activeElement;
    if (e.shiftKey && (at === first || at === root)) {
      e.preventDefault();
      last?.focus();
    } else if (!e.shiftKey && at === last) {
      e.preventDefault();
      first?.focus();
    }
  };
  return { ref, onKeyDown, tabIndex: -1 };
}

type Variant = "primary" | "secondary" | "ghost" | "danger";
const VAR: Record<Variant, string> = {
  primary: "at-btn primary",
  secondary: "at-btn",
  ghost: "at-btn",
  danger: "at-btn danger",
};

export const Button = React.forwardRef<
  HTMLButtonElement,
  {
    variant?: Variant;
    size?: "sm";
    loading?: boolean;
    icon?: React.ComponentType<{ size?: number }>;
    children?: React.ReactNode;
  } & React.ButtonHTMLAttributes<HTMLButtonElement>
>(function Button({ variant = "secondary", size, loading, icon: Icon, children, className, ...rest }, ref) {
  return (
    <button
      ref={ref}
      {...rest}
      disabled={rest.disabled || loading}
      className={cx(VAR[variant], size === "sm" && "compact", className)}
    >
      {loading ? <Loader2 size={14} className="animate-spin" /> : Icon ? <Icon size={14} /> : null}
      {children}
    </button>
  );
});
Button.displayName = "Button";

export function Card({ className, children, hoverable }: { className?: string; children: React.ReactNode; hoverable?: boolean }) {
  return <div className={cx("at-card", hoverable && "hoverable", className)}>{children}</div>;
}

export function GlassSection({
  title,
  actions,
  children,
  className,
}: {
  title?: React.ReactNode;
  actions?: React.ReactNode;
  children: React.ReactNode;
  className?: string;
}) {
  return (
    <section className={cx("at-panel", className)}>
      {(title || actions) && (
        <div className="at-panel-bar">
          <div className="at-caption grow" style={{ flex: 1 }}>
            {title}
          </div>
          {actions}
        </div>
      )}
      <div>{children}</div>
    </section>
  );
}

export function StatCard({
  label,
  value,
  sub,
  accent,
  children,
}: {
  label: React.ReactNode;
  value: React.ReactNode;
  sub?: React.ReactNode;
  accent?: string;
  children?: React.ReactNode;
}) {
  return (
    <div className="at-instr">
      <div className="at-caption">{label}</div>
      <div className="at-val md" style={accent ? { color: accent } : undefined}>
        {value}
      </div>
      {sub != null && sub !== false ? <div className="at-delta">{sub}</div> : null}
      {children}
    </div>
  );
}

type BadgeKind = "success" | "warning" | "danger" | "info" | "neutral" | "at-risk";
export function Badge({ kind = "neutral", dot, title, className, children }: { kind?: BadgeKind; dot?: boolean; title?: string; className?: string; children: React.ReactNode }) {
  return (
    <span className={cx("badge", `badge-${kind}`, className)} title={title}>
      {dot && <span className="dot" />}
      {children}
    </span>
  );
}

export function Field(props: React.InputHTMLAttributes<HTMLInputElement>) {
  return <input {...props} className={cx("field", props.className)} />;
}
export function Select(props: React.SelectHTMLAttributes<HTMLSelectElement>) {
  return <select {...props} className={cx("field", props.className)} />;
}
export function Label({ children, htmlFor }: { children: React.ReactNode; htmlFor?: string }) {
  const className = "section-label block mb-1 mt-3";
  return htmlFor ? (
    <label className={className} htmlFor={htmlFor}>
      {children}
    </label>
  ) : (
    <div className={className}>{children}</div>
  );
}

export function PageHeader({
  icon: Icon,
  title,
  subtitle,
  actions,
}: {
  icon?: React.ComponentType<{ size?: number }>;
  title: string;
  subtitle?: string;
  actions?: React.ReactNode;
}) {
  return (
    <div className="flex items-center gap-3 mb-5">
      {Icon && (
        <div className="at-appicon at-appicon-lg">
          <Icon size={20} />
        </div>
      )}
      <div className="flex-1">
        <h1 className="text-2xl font-semibold tracking-tight">{title}</h1>
        {subtitle && <div className="text-sm text-muted-foreground">{subtitle}</div>}
      </div>
      <div className="flex items-center gap-2">{actions}</div>
    </div>
  );
}

export function EmptyState({ msg, copy, cta }: { msg: string; copy?: string; cta?: React.ReactNode }) {
  return (
    <div className="at-empty-box">
      <div className="at-empty-title">{msg}</div>
      {copy ? <p className="at-empty-copy">{copy}</p> : null}
      {cta && <div className="mt-2 flex justify-center gap-2 flex-wrap">{cta}</div>}
    </div>
  );
}

/** Monospace text that copies to the clipboard on click, and says so to a screen reader. */
export function Copyable({ text, label, className }: { text: string; label?: string; className?: string }) {
  const [ok, setOk] = useState(false);
  const timer = useRef<ReturnType<typeof setTimeout>>(undefined);
  useEffect(() => () => clearTimeout(timer.current), []);
  const name = label ?? text;
  return (
    <>
      <button
        type="button"
        className={cx("mono at-copyable text-left", className)}
        title="Click to copy"
        aria-label={`Copy ${name}`}
        onClick={(e) => {
          e.stopPropagation();
          navigator.clipboard
            ?.writeText(text)
            .then(() => {
              setOk(true);
              clearTimeout(timer.current);
              timer.current = setTimeout(() => setOk(false), 1500);
            })
            .catch(() => {});
        }}
      >
        {ok ? "copied ✓" : text}
      </button>
      <span className="sr-only" role="status">
        {ok ? `Copied ${name}` : ""}
      </span>
    </>
  );
}

/** SVG radial capacity gauge, colored by threshold. */
export function RadialGauge({ pct, size = 120, label }: { pct: number; size?: number; label?: string }) {
  const r = size / 2 - 10;
  const c = 2 * Math.PI * r;
  const p = Math.max(0, Math.min(100, pct));
  const color = p >= 90 ? "var(--a-fail)" : p >= 75 ? "var(--a-warn)" : "var(--a-blue)";
  return (
    <div className="relative grid place-items-center" style={{ width: size, height: size }}>
      <svg width={size} height={size} className="-rotate-90">
        <circle cx={size / 2} cy={size / 2} r={r} fill="none" stroke="var(--a-surface-3)" strokeWidth={9} />
        <circle
          cx={size / 2} cy={size / 2} r={r} fill="none" stroke={color} strokeWidth={9} strokeLinecap="round"
          strokeDasharray={c} strokeDashoffset={c - (p / 100) * c} style={{ transition: "stroke-dashoffset .6s var(--a-ease)" }}
        />
      </svg>
      <div className="absolute text-center">
        <div className="text-2xl font-bold" style={{ color }}>{p.toFixed(0)}%</div>
        {label && <div className="text-xs text-muted-foreground">{label}</div>}
      </div>
    </div>
  );
}
export function Spinner() {
  return (
    <div className="py-10 grid place-items-center text-muted-foreground">
      <Loader2 className="animate-spin" />
    </div>
  );
}

export function Tabs({ tabs, value, onChange }: { tabs: string[]; value: string; onChange: (t: string) => void }) {
  return (
    <div className="at-chips">
      {tabs.map((t) => (
        <button
          key={t}
          type="button"
          onClick={() => onChange(t)}
          aria-pressed={value === t}
          className={cx("at-chip", value === t && "on")}
        >
          {t}
        </button>
      ))}
    </div>
  );
}

/** Colorize a JSON string for TerminalPane (keys / strings / numbers / literals). */
export function colorizeJson(raw: string): React.ReactNode[] {
  const parts: React.ReactNode[] = [];
  const re =
    /("(?:\\.|[^"\\])*")\s*:|("(?:\\.|[^"\\])*")|(\btrue\b|\bfalse\b|\bnull\b)|(-?\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)|([{}[\],:])|(\s+)|([^\s"{}[\],:]+)/g;
  let m: RegExpExecArray | null;
  let i = 0;
  while ((m = re.exec(raw))) {
    const [full, key, str, lit, num, punct, ws, other] = m;
    if (key) {
      parts.push(
        <span key={i++} className="term-key">
          {key}
        </span>,
        <span key={i++} className="term-punct">
          :
        </span>,
      );
    } else if (str) parts.push(<span key={i++} className="term-str">{str}</span>);
    else if (lit) parts.push(<span key={i++} className="term-lit">{lit}</span>);
    else if (num) parts.push(<span key={i++} className="term-num">{num}</span>);
    else if (punct) parts.push(<span key={i++} className="term-punct">{punct}</span>);
    else if (ws) parts.push(ws);
    else if (other) parts.push(<span key={i++} className="term-plain">{other}</span>);
    else parts.push(full);
  }
  return parts.length ? parts : [raw];
}

/** Dark monospace pane for logs, JSON, tokens, CRUSH dumps. */
export function TerminalPane({
  children,
  title,
  variant = "default",
  chrome = true,
  className,
}: {
  children: React.ReactNode;
  title?: string;
  variant?: "default" | "error";
  chrome?: boolean;
  className?: string;
}) {
  return (
    <div className={cx("at-terminal", variant === "error" && "is-error", className)}>
      {chrome && (
        <div className="at-terminal-chrome">
          <span className="at-terminal-dot red" />
          <span className="at-terminal-dot yellow" />
          <span className="at-terminal-dot green" />
          {title ? <span className="at-terminal-title">{title}</span> : null}
        </div>
      )}
      <div className="at-terminal-body">{children}</div>
    </div>
  );
}

export function SlideOver({
  open,
  onClose,
  title,
  children,
  width = 460,
}: {
  open: boolean;
  onClose: () => void;
  title: React.ReactNode;
  children: React.ReactNode;
  width?: number;
}) {
  useEscape(open, onClose);
  const focus = useModalFocus<HTMLDivElement>(open);
  const titleId = useId();
  if (!open) return null;
  return createPortal(
    <div className="fixed inset-0 z-50" onMouseDown={onClose}>
      <div className="at-overlay-scrim" />
      <div
        {...focus}
        className="at-slideover"
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        style={{ width, maxWidth: "94vw" }}
        onMouseDown={(e) => e.stopPropagation()}
      >
        <div className="at-slideover-bar sticky top-0 z-1">
          <div id={titleId} className="at-modal-title">
            {title}
          </div>
          <button type="button" className="at-iconbtn" aria-label="Close" onClick={onClose}>
            <X size={16} aria-hidden />
          </button>
        </div>
        <div className="at-slideover-body">{children}</div>
      </div>
    </div>,
    document.body,
  );
}

export function Modal({
  open,
  onClose,
  title,
  children,
  footer,
}: {
  open: boolean;
  onClose: () => void;
  title: React.ReactNode;
  children: React.ReactNode;
  footer?: React.ReactNode;
}) {
  useEscape(open, onClose);
  const focus = useModalFocus<HTMLDivElement>(open);
  const titleId = useId();
  if (!open) return null;
  return createPortal(
    <div className="at-modal-root" onMouseDown={onClose}>
      <div className="at-overlay-scrim" />
      <div
        {...focus}
        className="at-modal at-glass"
        role="dialog"
        aria-modal="true"
        aria-labelledby={titleId}
        onMouseDown={(e) => e.stopPropagation()}
      >
        <div className="at-modal-head">
          <div id={titleId} className="at-modal-title">
            {title}
          </div>
          <button type="button" className="at-iconbtn" aria-label="Close" onClick={onClose}>
            <X size={16} aria-hidden />
          </button>
        </div>
        {children}
        {footer && <div className="at-modal-footer">{footer}</div>}
      </div>
    </div>,
    document.body,
  );
}

/** A tiny declarative form modal — fields produce a values object on submit. */
export type FormField = {
  name: string;
  label: string;
  type?: "text" | "number";
  value?: string;
  placeholder?: string;
  options?: { value: string; label: string }[];
  optional?: boolean;
  /** For type "number": reject (and disable submit on) values below this. */
  min?: number;
  /** For type "text": reject (and disable submit on) values failing this regex. */
  pattern?: RegExp;
  hint?: string;
};
export function FormModal({
  open,
  onClose,
  title,
  fields: fieldsProp,
  submitLabel = "Create",
  danger = false,
  onValuesChange,
  onSubmit,
}: {
  open: boolean;
  onClose: () => void;
  title: React.ReactNode;
  /** Static fields, or a function of the current values — e.g. show/hide "Bucket"/"Mode" only
      when "Kind" is "backup". */
  fields: FormField[] | ((vals: Record<string, string>) => FormField[]);
  submitLabel?: string;
  /** Use danger styling on the primary submit (e.g. irreversible creates). */
  danger?: boolean;
  /** Notified with the live values on every change — e.g. so a parent can fetch data that depends
      on the current selection (a device list scoped to the currently-picked node). */
  onValuesChange?: (v: Record<string, string>) => void;
  onSubmit: (v: Record<string, string>) => Promise<void> | void;
}) {
  const [vals, setVals] = useState<Record<string, string>>({});
  const [busy, setBusy] = useState(false);
  // The toast fades; a failed submit also keeps its reason visible next to the form it came from.
  const [failure, setFailure] = useState<string | null>(null);
  const failureRef = useRef<HTMLDivElement>(null);
  // The submit button loses focus while it is busy, and a tall form is scrolled down to it: move to
  // the reason, which brings it into view and puts keyboard focus back inside the dialog.
  useEffect(() => {
    if (failure) failureRef.current?.focus();
  }, [failure]);
  const idBase = useId();
  useEffect(() => {
    onValuesChange?.(vals);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [vals]);
  // Resolved with an empty {} on the very first pass (before `vals` is populated below) — fine in
  // practice since a conditional field's branch condition is a specific non-default value (e.g.
  // kind === "backup"), so an empty/undefined value naturally falls through to the default branch.
  const fields = typeof fieldsProp === "function" ? fieldsProp(vals) : fieldsProp;
  useEffect(() => {
    if (open) {
      const init: Record<string, string> = {};
      const initFields = typeof fieldsProp === "function" ? fieldsProp({}) : fieldsProp;
      initFields.forEach((f) => (init[f.name] = f.value ?? (f.options ? f.options[0]?.value ?? "" : "")));
      // Re-seed the form's values each time it opens — reset-on-open, not a sync loop.
      // eslint-disable-next-line react-hooks/set-state-in-effect
      setVals(init);
      setFailure(null);
    }
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open]);
  // A select field whose options load asynchronously after mount (e.g. a snapshot list fetched by
  // the parent) initializes with an empty/stale value from the effect above, since that only runs
  // once on open. The native <select> then visually falls back to showing its first option as
  // selected even though the bound value doesn't match any of them — silently submitting the wrong
  // (empty) value. Re-sync any select's stored value to a real option whenever the options change.
  useEffect(() => {
    // See the comment above: re-syncs a select's stored value once its real options arrive.
    // eslint-disable-next-line react-hooks/set-state-in-effect
    setVals((s) => {
      let changed = false;
      const next = { ...s };
      fields.forEach((f) => {
        if (f.options && f.options.length > 0 && !f.options.some((o) => o.value === s[f.name])) {
          next[f.name] = f.options[0].value;
          changed = true;
        }
      });
      return changed ? next : s;
    });
  }, [fields]);
  const set = (k: string, v: string) => setVals((s) => ({ ...s, [k]: v }));
  // Select fields normally always carry a value (they default to the first option); only plain
  // text/number fields can be left blank. But a select with zero options (e.g. "pick a bucket" when
  // none exist yet) has nothing valid to submit either — treat that the same as missing-required.
  // Number fields with a `min` and text fields with a `pattern` are checked once non-empty.
  const missingRequired = fields.some((f) => {
    if (f.options) return !f.optional && f.options.length === 0;
    const raw = (vals[f.name] ?? "").trim();
    if (!f.optional && !raw) return true;
    if (!raw) return false;
    if (f.type === "number" && f.min != null) {
      const n = Number(raw);
      return Number.isNaN(n) || n < f.min;
    }
    if (f.pattern) return !f.pattern.test(raw);
    return false;
  });
  // A ref, not `busy`: a second Enter can arrive before the busy state has rendered.
  const running = useRef(false);
  const run = async () => {
    if (running.current || missingRequired) return;
    running.current = true;
    setBusy(true);
    setFailure(null);
    try {
      await onSubmit(vals);
      onClose();
    } catch (e) {
      setFailure(apiError(e));
      // onSubmit is submit()/submitJob(), which already toasts the error and rethrows so
      // callers can keep the modal open on failure. Swallow it here — otherwise, with no
      // catch, it becomes an unhandled promise rejection on every failed create/write.
    } finally {
      running.current = false;
      setBusy(false);
    }
  };
  return (
    <Modal
      open={open}
      onClose={onClose}
      title={title}
      footer={
        <>
          <Button onClick={onClose}>Cancel</Button>
          <Button
            variant={danger ? "danger" : "primary"}
            loading={busy}
            disabled={missingRequired}
            onClick={() => void run()}
          >
            {submitLabel}
          </Button>
        </>
      }
    >
      {/* Enter in a text field submits. Destructive forms still need the button. */}
      <div
        style={{ display: "contents" }}
        onKeyDown={(e) => {
          if (e.key !== "Enter" || danger || e.nativeEvent.isComposing || !(e.target instanceof HTMLInputElement)) return;
          e.preventDefault();
          void run();
        }}
      >
        {failure && (
          <div className="at-form-error" role="alert" ref={failureRef} tabIndex={-1}>
            {failure}
          </div>
        )}
        {fields.map((f) => (
          <div key={f.name}>
            {/* A tile group names itself (radiogroup); every other control is labelled. */}
            <Label htmlFor={f.options && f.options.length > 0 && f.options.length <= 8 ? undefined : `${idBase}-${f.name}`}>
              {f.label}
            </Label>
            {f.options ? (
              f.options.length === 0 ? (
                <Select id={`${idBase}-${f.name}`} value="" disabled>
                  <option value="">{f.hint || `No ${f.label.toLowerCase()} available`}</option>
                </Select>
              ) : f.options.length <= 8 ? (
                <div className="at-select-grid" role="radiogroup" aria-label={f.label}>
                  {f.options.map((o) => (
                    <button
                      key={o.value}
                      type="button"
                      role="radio"
                      aria-checked={(vals[f.name] ?? "") === o.value}
                      className={cx("at-select-tile", (vals[f.name] ?? "") === o.value && "on")}
                      onClick={() => set(f.name, o.value)}
                    >
                      <span className="at-select-title">{o.label}</span>
                    </button>
                  ))}
                </div>
              ) : (
                <Select
                  id={`${idBase}-${f.name}`}
                  value={vals[f.name] ?? ""}
                  onChange={(e) => set(f.name, e.target.value)}
                >
                  {f.options.map((o) => (
                    <option key={o.value} value={o.value}>
                      {o.label}
                    </option>
                  ))}
                </Select>
              )
            ) : (
              <Field
                id={`${idBase}-${f.name}`}
                type={f.type || "text"}
                min={f.min}
                placeholder={f.placeholder}
                value={vals[f.name] ?? ""}
                onChange={(e) => set(f.name, e.target.value)}
              />
            )}
            {/* For selects, the hint is only ever shown as the disabled placeholder option above
                (when there's nothing to pick); once options exist it'd otherwise linger as a stale
                footnote even after a valid choice is selected. */}
            {f.hint && !f.options && <div className="text-xs text-muted-foreground mt-1">{f.hint}</div>}
          </div>
        ))}
      </div>
    </Modal>
  );
}
