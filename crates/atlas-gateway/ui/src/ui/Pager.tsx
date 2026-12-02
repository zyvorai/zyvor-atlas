// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { useCallback, useEffect, useState } from "react";
import { ChevronLeft, ChevronRight } from "lucide-react";
import type { PageReq } from "../api/hooks";

export const PAGE_SIZES = [50, 100, 250] as const;

/** Page position for a server-paged list. Lives in the view, so the poll never resets it. */
export function usePager(initial: number = 100) {
  const [limit, setLimit] = useState<number>(initial);
  const [offset, setOffset] = useState(0);
  const page: PageReq = { limit, offset };
  const reset = useCallback(() => setOffset(0), []);
  const setSize = useCallback((n: number) => {
    setLimit(n);
    setOffset(0);
  }, []);
  return { page, setOffset, setSize, reset };
}

/**
 * Steps back to the last page when rows vanish under the reader (deleted, or a filter changed) and
 * the current page now lies past the end. Only acts on a real total.
 */
export function useClampOffset(offset: number, limit: number, total: number | undefined, setOffset: (n: number) => void) {
  useEffect(() => {
    if (total !== undefined && offset > 0 && offset >= total) setOffset(Math.max(0, Math.floor((total - 1) / limit) * limit));
  }, [offset, limit, total, setOffset]);
}

const nf = new Intl.NumberFormat("en-US");

/**
 * '1-100 of 1,243' with Prev/Next and a page-size select. Renders nothing while everything fits one
 * page. `count` is the rows on this page. With `approx` the total is only a floor (the gateway's
 * /jobs counts rows fetched, not the table), so it reads '100+' and Next follows a full page.
 */
export function Pager({
  offset,
  limit,
  count,
  total,
  approx,
  noun = "rows",
  onOffset,
  onLimit,
}: {
  offset: number;
  limit: number;
  count: number;
  total: number | undefined;
  approx?: boolean;
  noun?: string;
  onOffset: (n: number) => void;
  onLimit: (n: number) => void;
}) {
  if (total === undefined) return null;
  const more = approx ? count >= limit : offset + count < total;
  if (offset === 0 && !more) return null;
  const from = count ? offset + 1 : 0;
  const to = offset + count;
  return (
    <nav className="at-pager" aria-label={`${noun} pages`}>
      <span className="at-sub at-pager-range" role="status" aria-live="polite">
        {nf.format(from)}-{nf.format(to)} of {nf.format(approx && more ? Math.max(total, to) : total)}
        {approx && more ? "+" : ""}
      </span>
      <span className="grow" />
      <label className="at-pager-size at-sub">
        Per page
        <select
          className="field"
          aria-label="Rows per page"
          value={limit}
          onChange={(e) => onLimit(Number(e.target.value))}
        >
          {[...new Set<number>([...PAGE_SIZES, limit])].sort((a, b) => a - b).map((n) => (
            <option key={n} value={n}>
              {n}
            </option>
          ))}
        </select>
      </label>
      <button
        type="button"
        className="at-btn compact"
        aria-label="Previous page"
        disabled={offset === 0}
        onClick={() => onOffset(Math.max(0, offset - limit))}
      >
        <ChevronLeft size={14} aria-hidden /> Prev
      </button>
      <button
        type="button"
        className="at-btn compact"
        aria-label="Next page"
        disabled={!more}
        onClick={() => onOffset(offset + limit)}
      >
        Next <ChevronRight size={14} aria-hidden />
      </button>
    </nav>
  );
}
