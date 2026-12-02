// Copyright (c) 2026 ZyvorAI Labs Private Limited.
// SPDX-License-Identifier: LicenseRef-Zyvor-Production-2.0
import { QueryClient } from "@tanstack/react-query";

/**
 * Lists poll every few seconds, but a tab in the background is throttled, and a volume created in
 * another window should show the moment this one is looked at again. react-query refetches on window
 * focus and on the tab becoming visible, and only a query older than `staleTime` — so switching back
 * and forth never hammers the gateway.
 */
export const QUERY_DEFAULTS = { staleTime: 3000, refetchOnWindowFocus: true, retry: 1 } as const;

export const makeQueryClient = () => new QueryClient({ defaultOptions: { queries: { ...QUERY_DEFAULTS } } });
