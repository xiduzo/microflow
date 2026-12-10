import { describe, expect, test } from "bun:test";
import { QueryClient } from "@tanstack/react-query";

import { applyOptimistic, rollback } from "./optimistic";

// The module reaches the tRPC client, which validates the web env at import.
process.env.VITE_SERVER_URL ??= "http://localhost:3000";
const { trpc } = await import("./trpc");
const {
  FLOW_ACCESS_FRESH_MS,
  flowDetailOptions,
  flowMetaOptions,
  invalidateFlowMeta,
  markDeletedFlowStale,
  metaOf,
  revalidateFlowAccess,
  syncFlowAccess,
  withFlowAccess,
  flowChangeEdits,
  flowRemovalEdits,
  seedCreatedFlow,
  withCreatedFlow,
  withFlowChanges,
  withFlowChangesIn,
  withoutFlow,
} = await import("./flow-cache");
type FlowList = import("./flow-cache").FlowList;
type FlowDetail = import("./flow-cache").FlowDetail;
type FlowMeta = import("./flow-cache").FlowMeta;

const owned = (id: string, name = `flow ${id}`): FlowList["owned"][number] => ({
  id,
  name,
  color: "#111111",
  createdAt: "2026-01-01T00:00:00.000Z",
  updatedAt: "2026-01-01T00:00:00.000Z",
  nodes: [],
  edges: [],
  people: [],
});

const list = (): FlowList => ({
  owned: [owned("a"), owned("b")],
  collaborated: [{ ...owned("c"), role: "editor" }],
});

describe("flow list updaters", () => {
  test("withoutFlow drops the flow from whichever side holds it", () => {
    expect(withoutFlow(list(), "a").owned.map((f) => f.id)).toEqual(["b"]);
    expect(withoutFlow(list(), "c").collaborated).toEqual([]);
    expect(withoutFlow(list(), "z")).toEqual(list());
  });

  test("withFlowChangesIn renames one flow and keeps the other rows' identity", () => {
    const before = list();
    const after = withFlowChangesIn(before, "a", { name: "renamed" });
    expect(after.owned[0]).toEqual({ ...owned("a"), name: "renamed" });
    expect(after.owned[1]).toBe(before.owned[1]);
    expect(after.collaborated[0]).toBe(before.collaborated[0]);
  });

  test("withFlowChanges leaves an absent field alone", () => {
    const flow = owned("a");
    expect(withFlowChanges(flow, { color: "#222222" })).toEqual({ ...flow, color: "#222222" });
    expect(withFlowChanges(flow, { name: undefined, color: undefined })).toEqual(flow);
  });

  test("withCreatedFlow lists the new flow as empty and the user's own", () => {
    const now = new Date("2026-02-02T00:00:00.000Z");
    const after = withCreatedFlow(list(), { id: "n", name: "new", color: "#333333" }, now);
    expect(after.owned.at(-1)).toEqual({
      id: "n",
      name: "new",
      color: "#333333",
      createdAt: now.toISOString(),
      updatedAt: now.toISOString(),
      nodes: [],
      edges: [],
      people: [],
    });
  });

  test("withCreatedFlow does not list a flow twice", () => {
    const before = list();
    expect(withCreatedFlow(before, { id: "a", name: "again", color: "#333333" })).toBe(before);
  });
});

describe("optimistic flow mutations against the query cache", () => {
  const listKey = trpc.flow.list.queryKey();
  const summariesKey = trpc.flow.listSummaries.queryKey();
  const detailKey = (id: string) => trpc.flow.get.queryKey({ id });
  const metaKey = (id: string) => trpc.flow.getMeta.queryKey({ id });
  const summary = (id: string) => ({ id, name: `flow ${id}`, color: "#111111" });
  const summaries = () => ({ owned: [summary("a"), summary("b")], collaborated: [summary("c")] });

  test("a delete removes the flow from the list and the summaries; a failure puts it back", async () => {
    const queryClient = new QueryClient();
    queryClient.setQueryData(listKey, list());
    queryClient.setQueryData(summariesKey, summaries());

    const snapshot = await applyOptimistic(queryClient, flowRemovalEdits("a"));
    expect(queryClient.getQueryData(listKey)?.owned.map((f) => f.id)).toEqual(["b"]);
    expect(queryClient.getQueryData(summariesKey)?.owned.map((f) => f.id)).toEqual(["b"]);

    rollback(queryClient, snapshot);
    expect(queryClient.getQueryData(listKey)).toEqual(list());
    expect(queryClient.getQueryData(summariesKey)).toEqual(summaries());
  });

  test("a recolour of a shared flow shows in the summaries; a failure restores them", async () => {
    const queryClient = new QueryClient();
    queryClient.setQueryData(summariesKey, summaries());

    const snapshot = await applyOptimistic(queryClient, flowChangeEdits("c", { color: "#abcdef" }));
    expect(queryClient.getQueryData(summariesKey)?.collaborated[0]).toEqual({
      id: "c",
      name: "flow c",
      color: "#abcdef",
    });

    rollback(queryClient, snapshot);
    expect(queryClient.getQueryData(summariesKey)).toEqual(summaries());
  });

  test("a rename shows in the list and in the opened flow; a failure restores both", async () => {
    const queryClient = new QueryClient();
    const detail = { id: "a", name: "flow a", color: "#111111" } as FlowDetail;
    queryClient.setQueryData(listKey, list());
    queryClient.setQueryData(detailKey("a"), detail);
    queryClient.setQueryData(detailKey("b"), { ...detail, id: "b" });

    const snapshot = await applyOptimistic(
      queryClient,
      flowChangeEdits("a", { name: "renamed", color: undefined }),
    );
    expect(queryClient.getQueryData(listKey)?.owned[0]?.name).toBe("renamed");
    expect(queryClient.getQueryData(detailKey("a"))).toMatchObject({
      name: "renamed",
      color: "#111111",
    });
    // Another opened flow is not this mutation's to touch.
    expect(queryClient.getQueryData(detailKey("b"))?.name).toBe("flow a");

    rollback(queryClient, snapshot);
    expect(queryClient.getQueryData(listKey)).toEqual(list());
    expect(queryClient.getQueryData(detailKey("a"))).toEqual(detail);
  });

  test("a rename and a recolour show in the flow's metadata as in its document's answer; a failure restores both", async () => {
    const queryClient = new QueryClient();
    const meta = { id: "a", name: "flow a", color: "#111111", role: "owner" } as FlowMeta;
    const detail = { ...meta, ydocBase64: "AAAA" } as FlowDetail;
    queryClient.setQueryData(metaKey("a"), meta);
    queryClient.setQueryData(detailKey("a"), detail);
    queryClient.setQueryData(metaKey("b"), { ...meta, id: "b" });

    const snapshot = await applyOptimistic(
      queryClient,
      flowChangeEdits("a", { name: "renamed", color: "#abcdef" }),
    );
    for (const key of [metaKey("a"), detailKey("a")]) {
      expect(queryClient.getQueryData(key)).toMatchObject({ name: "renamed", color: "#abcdef" });
    }
    expect(queryClient.getQueryData(detailKey("a"))?.ydocBase64).toBe("AAAA");
    expect(queryClient.getQueryData(metaKey("b"))?.name).toBe("flow a");

    rollback(queryClient, snapshot);
    expect(queryClient.getQueryData(metaKey("a"))).toEqual(meta);
    expect(queryClient.getQueryData(detailKey("a"))).toEqual(detail);
  });

  test("a rename with only the list cached edits the list and invents no opened flow", async () => {
    const queryClient = new QueryClient();
    queryClient.setQueryData(listKey, list());

    await applyOptimistic(queryClient, flowChangeEdits("a", { color: "#abcdef" }));

    expect(queryClient.getQueryData(listKey)?.owned[0]?.color).toBe("#abcdef");
    expect(queryClient.getQueryData(detailKey("a"))).toBeUndefined();
    expect(queryClient.getQueryData(metaKey("a"))).toBeUndefined();
  });

  test("a created flow is seeded into a loaded list, and nothing is seeded into an unloaded one", () => {
    const queryClient = new QueryClient();
    seedCreatedFlow(queryClient, { id: "n", name: "new", color: "#333333" });
    expect(queryClient.getQueryData(listKey)).toBeUndefined();

    queryClient.setQueryData(listKey, list());
    seedCreatedFlow(queryClient, { id: "n", name: "new", color: "#333333" });
    expect(queryClient.getQueryData(listKey)?.owned.map((f) => f.id)).toEqual(["a", "b", "n"]);
  });

  test("a created flow is seeded into loaded summaries, once", () => {
    const queryClient = new QueryClient();
    queryClient.setQueryData(summariesKey, summaries());

    seedCreatedFlow(queryClient, { id: "n", name: "new", color: "#333333" });
    seedCreatedFlow(queryClient, { id: "n", name: "new", color: "#333333" });

    expect(queryClient.getQueryData(summariesKey)?.owned).toEqual([
      summary("a"),
      summary("b"),
      { id: "n", name: "new", color: "#333333" },
    ]);
  });
});

describe("flow.get is read once and its access checked again, metadata only, on an old answer", () => {
  const detail = { id: "a", name: "A", color: "#111111", role: "editor", isOwner: false, ydocBase64: "AAAA" } as unknown as FlowDetail;
  const key = trpc.flow.get.queryKey({ id: "a" });
  const metaKey = trpc.flow.getMeta.queryKey({ id: "a" });
  const NOW = 10_000_000;

  /** A client that notes which queries it is asked to fetch, and fetches nothing. */
  function clientNoting() {
    const queryClient = new QueryClient();
    const fetched: unknown[] = [];
    const refetched: unknown[] = [];
    queryClient.fetchQuery = ((options: { queryKey: unknown }) => {
      fetched.push(options.queryKey);
      return Promise.resolve();
    }) as typeof queryClient.fetchQuery;
    queryClient.refetchQueries = ((filters: { queryKey?: unknown }) => {
      refetched.push(filters.queryKey);
      return Promise.resolve();
    }) as typeof queryClient.refetchQueries;
    return { queryClient, fetched, refetched };
  }

  test("the layout's read of the document never goes stale, so a mount or a focus downloads nothing", () => {
    const options = flowDetailOptions("a");
    expect(options.queryKey).toEqual(key);
    expect(options.staleTime).toBe(Infinity);
    expect(options.refetchOnWindowFocus).toBe(false);
  });

  test("the settings page reads the metadata, and the cached flow.get stands in without its document", () => {
    const queryClient = new QueryClient();
    const options = flowMetaOptions(queryClient, "a");
    expect(options.queryKey).toEqual(metaKey);
    expect(options.placeholderData()).toBeUndefined();

    queryClient.setQueryData(key, detail);
    const placeholder = options.placeholderData();
    expect(placeholder).toMatchObject({ id: "a", name: "A", role: "editor" });
    expect(placeholder).not.toHaveProperty("ydocBase64");
    expect(metaOf(undefined)).toBeUndefined();
  });

  test("an old answer (a preload from a while ago) is checked with flow.getMeta, never flow.get", () => {
    const { queryClient, fetched, refetched } = clientNoting();
    queryClient.setQueryData(key, detail, { updatedAt: NOW - FLOW_ACCESS_FRESH_MS });
    expect(revalidateFlowAccess(queryClient, "a", NOW)).toBe(true);
    expect(fetched).toEqual([metaKey]);
    expect(refetched).toEqual([]);
  });

  test("an answer just fetched (hover, then click) is not asked for twice", () => {
    const { queryClient, fetched } = clientNoting();
    queryClient.setQueryData(key, detail, { updatedAt: NOW - FLOW_ACCESS_FRESH_MS + 1 });
    expect(revalidateFlowAccess(queryClient, "a", NOW)).toBe(false);
    expect(fetched).toEqual([]);
  });

  test("a fresh flow.getMeta answer counts as a fresh check", () => {
    const { queryClient, fetched } = clientNoting();
    queryClient.setQueryData(key, detail, { updatedAt: NOW - 10 * FLOW_ACCESS_FRESH_MS });
    queryClient.setQueryData(metaKey, metaOf(detail), { updatedAt: NOW - 1 });
    expect(revalidateFlowAccess(queryClient, "a", NOW)).toBe(false);
    expect(fetched).toEqual([]);
  });

  test("with no answer yet there is nothing to check again", () => {
    const { queryClient, fetched } = clientNoting();
    expect(revalidateFlowAccess(queryClient, "a", NOW)).toBe(false);
    expect(fetched).toEqual([]);
  });

  test("a newer role from flow.getMeta reaches flow.get, keeping its document", () => {
    const queryClient = new QueryClient();
    queryClient.setQueryData(key, detail, { updatedAt: NOW - 1000 });
    queryClient.setQueryData(metaKey, { ...metaOf(detail)!, role: "viewer" }, { updatedAt: NOW });

    expect(syncFlowAccess(queryClient, "a")).toBe(true);
    const synced = queryClient.getQueryData(key)!;
    expect(synced.role).toBe("viewer");
    expect(synced.ydocBase64).toBe("AAAA");
    // Already in step: nothing to do.
    expect(syncFlowAccess(queryClient, "a")).toBe(false);
  });

  test("an older flow.getMeta answer never overwrites a newer flow.get", () => {
    const queryClient = new QueryClient();
    queryClient.setQueryData(key, detail, { updatedAt: NOW });
    queryClient.setQueryData(metaKey, { ...metaOf(detail)!, role: "owner" }, { updatedAt: NOW - 1000 });

    expect(syncFlowAccess(queryClient, "a")).toBe(false);
    expect(queryClient.getQueryData(key)).toBe(detail);
  });

  test("withFlowAccess keeps the same object when nothing differs", () => {
    expect(withFlowAccess(detail, metaOf(detail)!)).toBe(detail);
    expect(withFlowAccess(detail, { ...metaOf(detail)!, name: "B" }).name).toBe("B");
  });

  test("a share change refetches the metadata and leaves the document's answer alone", async () => {
    const queryClient = new QueryClient();
    queryClient.setQueryData(key, detail);
    queryClient.setQueryData(metaKey, metaOf(detail));

    await invalidateFlowMeta(queryClient, "a");

    expect(queryClient.getQueryState(metaKey)?.isInvalidated).toBe(true);
    expect(queryClient.getQueryState(key)?.isInvalidated).toBe(false);
  });

  test("a delete marks both answers stale, so a reopen asks again", () => {
    const queryClient = new QueryClient();
    queryClient.setQueryData(key, detail);
    queryClient.setQueryData(metaKey, metaOf(detail));

    markDeletedFlowStale(queryClient, "a");

    expect(queryClient.getQueryState(metaKey)?.isInvalidated).toBe(true);
    expect(queryClient.getQueryState(key)?.isInvalidated).toBe(true);
  });
});
