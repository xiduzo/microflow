// Which failed queries tell the user so with a toast (`QueryCache.onError` in
// `trpc.ts`).

import type { Query } from "@tanstack/react-query";

/**
 * `meta` for a query fetched ahead of a navigation that may never happen: a
 * route loader's `prefetchQuery`, which runs when a link is hovered.
 */
export const PREFETCH_META = { prefetch: true } as const;

/**
 * Whether the failure of `query` is the user's to hear about. Not when it was
 * fetched ahead and nothing on the page reads it: the user asked for nothing
 * yet. Once a component reads the query (the navigation happened), its
 * failure is reported like any other.
 */
export function wantsErrorToast(
  query: Pick<Query<unknown, unknown, unknown, readonly unknown[]>, "meta" | "getObserversCount">,
): boolean {
  return !(query.meta?.prefetch === true && query.getObserversCount() === 0);
}
