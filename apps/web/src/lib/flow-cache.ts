import type { AppRouter } from "@microflow/api/routers/index";
import type { QueryClient } from "@tanstack/react-query";
import type { inferRouterOutputs } from "@trpc/server";

import { cacheEdit, type CacheEdit } from "./optimistic";
import { trpc } from "./trpc";

type Outputs = inferRouterOutputs<AppRouter>;
export type FlowList = Outputs["flow"]["list"];
export type FlowDetail = Outputs["flow"]["get"];
/** A flow without its document: what the settings page shows and the access check reads. */
export type FlowMeta = Outputs["flow"]["getMeta"];
/** The same flows as `FlowList`, as id, name and colour only (sidebar, flow switcher). */
export type FlowSummaries = Outputs["flow"]["listSummaries"];

/** The envelope every "my flows" query answers with, whatever each row carries. */
type FlowLists<Owned, Collaborated> = { owned: Owned[]; collaborated: Collaborated[] };
type Identified = { id: string };
type FlowChanges = { name?: string; color?: string | null };

// ============================================================================
// `flow.get`: one flow with its document, collaborators and the user's role.
// `flow.getMeta`: the same without the document.
// ============================================================================

/**
 * `flow.get` as the flow layout asks it, to build the Flow Session. The
 * session is built once per flow from the first answer and Yjs carries every
 * change after that, so a refetched document would be thrown away: the answer
 * never goes stale on its own, and a mount or a window focus downloads
 * nothing. Nothing that only needs the flow's metadata reads it: the settings
 * page and the access check read `flow.getMeta` ({@link flowMetaOptions}).
 */
export function flowDetailOptions(flowId: string) {
  return {
    ...trpc.flow.get.queryOptions({ id: flowId }),
    staleTime: Infinity,
    refetchOnWindowFocus: false,
  } as const;
}

/**
 * `flow.getMeta`: the flow's name, colour, published state, people and the
 * user's role, without its document. Until it has answered, what a cached
 * `flow.get` holds of the same stands in (the settings page under an opened
 * flow shows at once).
 */
export function flowMetaOptions(queryClient: QueryClient, flowId: string) {
  return {
    ...trpc.flow.getMeta.queryOptions({ id: flowId }),
    placeholderData: () => metaOf(queryClient.getQueryData(trpc.flow.get.queryKey({ id: flowId }))),
  } as const;
}

/** A `flow.get` answer without its document. */
export function metaOf(detail: FlowDetail | undefined): FlowMeta | undefined {
  if (!detail) return undefined;
  const { ydocBase64: _document, ...meta } = detail;
  return meta;
}

/** How old the access an opened flow holds may be for it to open on it unasked. */
export const FLOW_ACCESS_FRESH_MS = 30 * 1000;

/**
 * Ask `flow.getMeta` when the newest answer about this flow (`flow.get` or
 * `flow.getMeta`) is older than {@link FLOW_ACCESS_FRESH_MS}: the user's role
 * may have changed since, or the flow may be gone, and a session must not
 * stay writable on an old role. An answer just fetched (a preload on hover,
 * then the click) is not asked for twice. Returns whether it asked.
 *
 * Only the metadata is asked for, never the document: the layout carries the
 * new role into `flow.get` ({@link syncFlowAccess}), and a refusal is the
 * `flow.getMeta` query's error.
 */
export function revalidateFlowAccess(
  queryClient: QueryClient,
  flowId: string,
  now: number = Date.now(),
): boolean {
  const detail = queryClient.getQueryState(trpc.flow.get.queryKey({ id: flowId }));
  // Never answered: the layout's own read is asking right now.
  if (!detail || detail.dataUpdatedAt === 0) return false;
  const meta = queryClient.getQueryState(trpc.flow.getMeta.queryKey({ id: flowId }));
  const answeredAt = Math.max(detail.dataUpdatedAt, meta?.dataUpdatedAt ?? 0);
  if (now - answeredAt < FLOW_ACCESS_FRESH_MS) return false;
  void queryClient
    .fetchQuery({ ...flowMetaOptions(queryClient, flowId), staleTime: 0 })
    // A refusal stays on the query for the layout to read.
    .catch(() => undefined);
  return true;
}

/**
 * Carry a `flow.getMeta` answer newer than the cached `flow.get` into it: the
 * role the session is confirmed with, and the name and colour. The document
 * is kept as it is, so the session is never re-seeded from it. Returns
 * whether it changed anything.
 */
export function syncFlowAccess(queryClient: QueryClient, flowId: string): boolean {
  const detailKey = trpc.flow.get.queryKey({ id: flowId });
  const metaKey = trpc.flow.getMeta.queryKey({ id: flowId });
  const detail = queryClient.getQueryState(detailKey);
  const meta = queryClient.getQueryState(metaKey);
  if (!detail?.data || !meta?.data || meta.dataUpdatedAt <= detail.dataUpdatedAt) return false;
  const synced = withFlowAccess(detail.data, meta.data);
  if (synced === detail.data) return false;
  queryClient.setQueryData(detailKey, synced, { updatedAt: meta.dataUpdatedAt });
  return true;
}

/** `detail` with the role, name and colour of `meta`; the same object when they agree. */
export function withFlowAccess(detail: FlowDetail, meta: FlowMeta): FlowDetail {
  if (
    detail.role === meta.role &&
    detail.isOwner === meta.isOwner &&
    detail.name === meta.name &&
    detail.color === meta.color
  ) {
    return detail;
  }
  return { ...detail, role: meta.role, isOwner: meta.isOwner, name: meta.name, color: meta.color };
}

/**
 * Refetch a flow's `flow.getMeta` (when something shows it) after a change to
 * what it carries and no optimistic edit covers: its people, its published
 * state. `flow.get` is left alone: of the metadata the layout reads only the
 * role, which {@link syncFlowAccess} carries over, so its document is never
 * downloaded again for it.
 */
export function invalidateFlowMeta(queryClient: QueryClient, flowId: string): Promise<void> {
  return queryClient.invalidateQueries({
    queryKey: trpc.flow.getMeta.queryKey({ id: flowId }),
    exact: true,
  });
}

/**
 * Mark a deleted flow's `flow.get` and `flow.getMeta` out of date without
 * asking the server now: reopening it asks again, and is refused.
 */
export function markDeletedFlowStale(queryClient: QueryClient, flowId: string): void {
  for (const queryKey of [
    trpc.flow.get.queryKey({ id: flowId }),
    trpc.flow.getMeta.queryKey({ id: flowId }),
  ]) {
    void queryClient.invalidateQueries({ queryKey, exact: true, refetchType: "none" });
  }
}

// ============================================================================
// Which queries list the user's flows: `flow.list` (the overview, with each
// flow's outline) and `flow.listSummaries` (the sidebar). One place, so every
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
 * cached list and in the opened flow (`flow.get` and `flow.getMeta`).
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
    cacheEdit<FlowMeta>(trpc.flow.getMeta.queryKey({ id: flowId }), (flow) =>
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
