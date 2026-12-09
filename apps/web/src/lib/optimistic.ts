import type { QueryClient, QueryKey } from "@tanstack/react-query";

/** What the cache held before an optimistic edit, entry by entry. */
export type CacheSnapshot = ReadonlyArray<readonly [QueryKey, unknown]>;

/**
 * One edit to the cache: every cached query under `queryKey` (a full key or a
 * path prefix) is replaced by `update(data)`. Queries with no data are skipped.
 */
export type CacheEdit = {
  queryKey: QueryKey;
  update: (data: unknown) => unknown;
};

/** A `CacheEdit` whose updater is typed by the data the caller knows is there. */
export function cacheEdit<T>(queryKey: QueryKey, update: (data: T) => T): CacheEdit {
  return { queryKey, update: (data) => update(data as T) };
}

/**
 * Show a mutation's expected result before the server answers.
 *
 * Fetches in flight for the edited queries are cancelled first, so a response
 * that started before the mutation cannot land on top of the edit. Returns the
 * previous cache contents; hand them to `rollback` when the mutation fails.
 */
export async function applyOptimistic(
  queryClient: QueryClient,
  edits: readonly CacheEdit[],
): Promise<CacheSnapshot> {
  await Promise.all(edits.map(({ queryKey }) => queryClient.cancelQueries({ queryKey })));

  const snapshot: Array<readonly [QueryKey, unknown]> = [];
  for (const { queryKey, update } of edits) {
    for (const [key, data] of queryClient.getQueriesData({ queryKey })) {
      if (data === undefined) continue;
      snapshot.push([key, data]);
      queryClient.setQueryData(key, update(data));
    }
  }
  return snapshot;
}

/** Put back what `applyOptimistic` replaced. Safe to call with no snapshot. */
export function rollback(queryClient: QueryClient, snapshot: CacheSnapshot | undefined): void {
  // Last edit first: when two edits touched one query, the earliest snapshot wins.
  for (const [key, data] of [...(snapshot ?? [])].reverse()) {
    queryClient.setQueryData(key, data);
  }
}
