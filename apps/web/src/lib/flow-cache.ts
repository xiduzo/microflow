import type { AppRouter } from "@microflow/api/routers/index";
import type { QueryClient } from "@tanstack/react-query";
import type { inferRouterOutputs } from "@trpc/server";

import { cacheEdit, type CacheEdit } from "./optimistic";
import { trpc } from "./trpc";

type Outputs = inferRouterOutputs<AppRouter>;
export type FlowList = Outputs["flow"]["list"];
export type FlowDetail = Outputs["flow"]["get"];
/** The same flows as `FlowList`, as id, name and colour only (sidebar, flow switcher). */
export type FlowSummaries = Outputs["flow"]["listSummaries"];

/** The envelope every "my flows" query answers with, whatever each row carries. */
type FlowLists<Owned, Collaborated> = { owned: Owned[]; collaborated: Collaborated[] };
type Identified = { id: string };
type FlowChanges = { name?: string; color?: string | null };

// ============================================================================
// `flow.get`: one flow with its document, collaborators and the user's role.
// ============================================================================

/**
 * `flow.get` as every reader of it asks: the flow layout, which builds the
 * Flow Session from it, and the settings page under that layout. The session
 * is built once per flow from the first answer and Yjs carries every change
 * after that, so a refetched document would be thrown away: the answer never
 * goes stale on its own, and a mount or a window focus downloads nothing.
 * Mutations that change what the settings page shows invalidate it, and the
 * layout asks again once when it opens on an old answer
 * ({@link revalidateFlowAccess}).
 */
export function flowDetailOptions(flowId: string) {
  return {
    ...trpc.flow.get.queryOptions({ id: flowId }),
    staleTime: Infinity,
    refetchOnWindowFocus: false,
  } as const;
}

/** How old a cached `flow.get` answer may be for a flow to open on it unasked. */
export const FLOW_ACCESS_FRESH_MS = 30 * 1000;

/**
 * Ask `flow.get` again when the answer in the cache is older than
 * {@link FLOW_ACCESS_FRESH_MS}: the user's role may have changed since, or the
 * flow may be gone, and a session must not stay writable on an old role. An
 * answer just fetched (a preload on hover, then the click) is not asked for
 * twice. Returns whether it asked.
 *
 * The answer updates the role, or becomes the refusal. Its document reaches a
 * session only through `seedCloudSession`, which never applies one to a
 * session whose socket is open.
 */
export function revalidateFlowAccess(
  queryClient: QueryClient,
  flowId: string,
  now: number = Date.now(),
): boolean {
  const queryKey = trpc.flow.get.queryKey({ id: flowId });
  const state = queryClient.getQueryState(queryKey);
  // Never answered: the layout's own read is asking right now.
  if (!state || state.dataUpdatedAt === 0) return false;
  if (now - state.dataUpdatedAt < FLOW_ACCESS_FRESH_MS) return false;
  void queryClient.refetchQueries({ queryKey, exact: true });
  return true;
}

// ============================================================================
// Which queries list the user's flows: `flow.list` (the overview, with each
// flow's document) and `flow.listSummaries` (the sidebar). One place, so every
// create, rename, delete and import covers both.
// ============================================================================

/** Refetch every query that lists the user's flows. */
export async function invalidateFlowLists(queryClient: QueryClient): Promise<void> {
  await Promise.all([
    queryClient.invalidateQueries({ queryKey: trpc.flow.list.queryKey() }),
    queryClient.invalidateQueries({ queryKey: trpc.flow.listSummaries.queryKey() }),
  ]);
}

/**
 * Mark every list of the user's flows out of date without refetching it now:
 * the next component that mounts one (or the next window focus) does.
 */
export function markFlowListsStale(queryClient: QueryClient): void {
  // Only the overview's list: it carries what editing moves (thumbnail,
  // "edited" time). Summaries hold name and colour, which only mutations change.
  void queryClient.invalidateQueries({
    queryKey: trpc.flow.list.queryKey(),
    refetchType: "none",
  });
}

/** Edits for `applyOptimistic`: flow `flowId` gone from every cached list. */
export function flowRemovalEdits(flowId: string): CacheEdit[] {
  return [
    cacheEdit<FlowList>(trpc.flow.list.queryKey(), (list) => withoutFlow(list, flowId)),
    cacheEdit<FlowSummaries>(trpc.flow.listSummaries.queryKey(), (summaries) =>
      withoutFlow(summaries, flowId),
    ),
  ];
}

/**
 * Edits for `applyOptimistic`: flow `flowId` renamed or recoloured, in every
 * cached list and in the opened flow (`flow.get`).
 */
export function flowChangeEdits(flowId: string, changes: FlowChanges): CacheEdit[] {
  return [
    cacheEdit<FlowList>(trpc.flow.list.queryKey(), (list) =>
      withFlowChangesIn(list, flowId, changes),
    ),
    cacheEdit<FlowSummaries>(trpc.flow.listSummaries.queryKey(), (summaries) =>
      withFlowChangesIn(summaries, flowId, changes),
    ),
    cacheEdit<FlowDetail>(trpc.flow.get.queryKey({ id: flowId }), (flow) =>
      withFlowChanges(flow, changes),
    ),
  ];
}

/**
 * Put a flow the user just created into the cached list, so the overview and
 * the sidebar show it before the refetch lands. Nothing is cached yet for a
 * user whose list never loaded; the refetch fills it in.
 */
export function seedCreatedFlow(
  queryClient: QueryClient,
  created: { id: string; name: string; color?: string },
): void {
  // Without a chosen colour the server picks one, which only the refetch knows.
  const { color } = created;
  if (color === undefined) return;
  queryClient.setQueryData(trpc.flow.list.queryKey(), (list) =>
    list ? withCreatedFlow(list, { ...created, color }) : list,
  );
  queryClient.setQueryData(trpc.flow.listSummaries.queryKey(), (summaries) =>
    !summaries || summaries.owned.some((flow) => flow.id === created.id)
      ? summaries
      : { ...summaries, owned: [...summaries.owned, { id: created.id, name: created.name, color }] },
  );
}

// ============================================================================
// What each mutation does to the cached data. Pure: the same objects come back
// for rows that did not change, so untouched cards do not re-render.
// ============================================================================

/** The lists without flow `flowId`: what a delete leaves behind. */
export function withoutFlow<O extends Identified, C extends Identified>(
  lists: FlowLists<O, C>,
  flowId: string,
): FlowLists<O, C> {
  return {
    ...lists,
    owned: lists.owned.filter((flow) => flow.id !== flowId),
    collaborated: lists.collaborated.filter((flow) => flow.id !== flowId),
  };
}

/** The lists with flow `flowId` renamed or recoloured. */
export function withFlowChangesIn<O extends Identified & FlowChanges, C extends Identified & FlowChanges>(
  lists: FlowLists<O, C>,
  flowId: string,
  changes: FlowChanges,
): FlowLists<O, C> {
  return {
    ...lists,
    owned: lists.owned.map((flow) => (flow.id === flowId ? withFlowChanges(flow, changes) : flow)),
    collaborated: lists.collaborated.map((flow) =>
      flow.id === flowId ? withFlowChanges(flow, changes) : flow,
    ),
  };
}

/** `flow` with the name and colour a `flow.update` sets; an absent field is left alone. */
export function withFlowChanges<T extends FlowChanges>(flow: T, changes: FlowChanges): T {
  return {
    ...flow,
    ...(changes.name !== undefined ? { name: changes.name } : {}),
    ...(changes.color !== undefined ? { color: changes.color } : {}),
  };
}

/**
 * The list with a flow the user just created: empty, theirs alone, edited now.
 * A flow already listed (the refetch won the race) is left as the server sent it.
 */
export function withCreatedFlow(
  list: FlowList,
  created: { id: string; name: string; color: string },
  now: Date = new Date(),
): FlowList {
  if (list.owned.some((flow) => flow.id === created.id)) return list;
  const timestamp = now.toISOString();
  const flow: FlowList["owned"][number] = {
    id: created.id,
    name: created.name,
    color: created.color,
    createdAt: timestamp,
    updatedAt: timestamp,
    nodes: [],
    edges: [],
    people: [],
  };
  return { ...list, owned: [...list.owned, flow] };
}
