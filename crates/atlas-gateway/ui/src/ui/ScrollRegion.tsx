// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import React, { useCallback, useEffect, useRef, useState } from "react";

/**
 * A sideways-scrolling container that says so: a fade on the edge that has more to show, a small
 * "Scroll" hint while the right edge is hidden, and keyboard focus with an accessible name.
 */
export function ScrollRegion({ label, children }: { label: string; children: React.ReactNode }) {
  const ref = useRef<HTMLDivElement>(null);
  const [edge, setEdge] = useState({ left: false, right: false });
  const measure = useCallback(() => {
    const el = ref.current;
    if (!el) return;
    const left = el.scrollLeft > 1;
    const right = el.scrollLeft + el.clientWidth < el.scrollWidth - 1;
    setEdge((e) => (e.left === left && e.right === right ? e : { left, right }));
  }, []);
  useEffect(() => {
    measure();
    const el = ref.current;
    if (!el) return;
    el.addEventListener("scroll", measure, { passive: true });
    if (typeof ResizeObserver === "undefined") return () => el.removeEventListener("scroll", measure);
    const ro = new ResizeObserver(measure);
    ro.observe(el);
    if (el.firstElementChild) ro.observe(el.firstElementChild);
    return () => {
      el.removeEventListener("scroll", measure);
      ro.disconnect();
    };
  }, [measure]);
  return (
    <div className={`at-scroll${edge.left ? " can-left" : ""}${edge.right ? " can-right" : ""}`}>
      {/* `relative` keeps a visually hidden "Actions" heading inside the scroller. */}
      <div ref={ref} className="relative overflow-x-auto" role="region" tabIndex={0} aria-label={label}>
        {children}
      </div>
      {edge.right ? (
        <span className="at-scroll-hint" aria-hidden data-testid="scroll-hint">
          Scroll →
        </span>
      ) : null}
    </div>
  );
}
