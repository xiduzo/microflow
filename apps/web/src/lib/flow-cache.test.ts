import { describe, expect, test } from "bun:test";
import { QueryClient } from "@tanstack/react-query";

import { applyOptimistic, rollback } from "./optimistic";

// The module reaches the tRPC client, which validates the web env at import.
process.env.VITE_SERVER_URL ??= "http://localhost:3000";
const { trpc } = await import("./trpc");
const {
  FLOW_ACCESS_FRESH_MS,
  flowDetailOptions,
  revalidateFlowAccess,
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

  test("a rename with only the list cached edits the list and invents no opened flow", async () => {
    const queryClient = new QueryClient();
    queryClient.setQueryData(listKey, list());

    await applyOptimistic(queryClient, flowChangeEdits("a", { color: "#abcdef" }));

    expect(queryClient.getQueryData(listKey)?.owned[0]?.color).toBe("#abcdef");
    expect(queryClient.getQueryData(detailKey("a"))).toBeUndefined();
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

describe("flow.get is read once and its access checked again on an old answer", () => {
  const detail = { id: "a", role: "editor" } as unknown as FlowDetail;
  const key = trpc.flow.get.queryKey({ id: "a" });
  const NOW = 10_000_000;

  /** A client that notes what it is asked to refetch, and fetches nothing. */
  function clientNoting() {
    const queryClient = new QueryClient();
    const refetched: unknown[] = [];
    queryClient.refetchQueries = ((filters: { queryKey?: unknown }) => {
      refetched.push(filters.queryKey);
      return Promise.resolve();
    }) as typeof queryClient.refetchQueries;
    return { queryClient, refetched };
  }

  test("every reader shares one never-stale read, so a mount or a focus downloads nothing", () => {
    const options = flowDetailOptions("a");
    expect(options.queryKey).toEqual(key);
    expect(options.staleTime).toBe(Infinity);
    expect(options.refetchOnWindowFocus).toBe(false);
  });

  test("an old answer (a preload from a while ago) is asked for again", () => {
    const { queryClient, refetched } = clientNoting();
    queryClient.setQueryData(key, detail, { updatedAt: NOW - FLOW_ACCESS_FRESH_MS });
    expect(revalidateFlowAccess(queryClient, "a", NOW)).toBe(true);
    expect(refetched).toEqual([key]);
  });

  test("an answer just fetched (hover, then click) is not asked for twice", () => {
    const { queryClient, refetched } = clientNoting();
    queryClient.setQueryData(key, detail, { updatedAt: NOW - FLOW_ACCESS_FRESH_MS + 1 });
    expect(revalidateFlowAccess(queryClient, "a", NOW)).toBe(false);
    expect(refetched).toEqual([]);
  });

  test("with no answer yet there is nothing to check again", () => {
    const { queryClient, refetched } = clientNoting();
    expect(revalidateFlowAccess(queryClient, "a", NOW)).toBe(false);
    expect(refetched).toEqual([]);
  });
});
