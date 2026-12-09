import { describe, expect, test } from "bun:test";
import { QueryClient } from "@tanstack/react-query";

import { applyOptimistic, cacheEdit, rollback } from "./optimistic";

type Counter = { count: number };

function client() {
  return new QueryClient({ defaultOptions: { queries: { retry: false } } });
}

describe("applyOptimistic / rollback", () => {
  test("the edit shows at once, and rollback restores what was cached", async () => {
    const queryClient = client();
    queryClient.setQueryData(["counter"], { count: 1 });

    const snapshot = await applyOptimistic(queryClient, [
      cacheEdit<Counter>(["counter"], (data) => ({ count: data.count + 1 })),
    ]);
    expect(queryClient.getQueryData<Counter>(["counter"])).toEqual({ count: 2 });

    rollback(queryClient, snapshot);
    expect(queryClient.getQueryData<Counter>(["counter"])).toEqual({ count: 1 });
  });

  test("a key prefix edits every query under it, and each is restored to its own data", async () => {
    const queryClient = client();
    queryClient.setQueryData(["list", { sort: "popular" }], { count: 1 });
    queryClient.setQueryData(["list", { sort: "recent" }], { count: 10 });
    queryClient.setQueryData(["other"], { count: 100 });

    const snapshot = await applyOptimistic(queryClient, [
      cacheEdit<Counter>(["list"], (data) => ({ count: data.count + 1 })),
    ]);
    expect(queryClient.getQueryData<Counter>(["list", { sort: "popular" }])).toEqual({ count: 2 });
    expect(queryClient.getQueryData<Counter>(["list", { sort: "recent" }])).toEqual({ count: 11 });
    expect(queryClient.getQueryData<Counter>(["other"])).toEqual({ count: 100 });

    rollback(queryClient, snapshot);
    expect(queryClient.getQueryData<Counter>(["list", { sort: "popular" }])).toEqual({ count: 1 });
    expect(queryClient.getQueryData<Counter>(["list", { sort: "recent" }])).toEqual({ count: 10 });
  });

  test("a query with nothing cached is left alone, and so is not created by rollback", async () => {
    const queryClient = client();
    let called = false;

    const snapshot = await applyOptimistic(queryClient, [
      cacheEdit<Counter>(["missing"], (data) => {
        called = true;
        return data;
      }),
    ]);
    rollback(queryClient, snapshot);

    expect(called).toBe(false);
    expect(snapshot).toEqual([]);
    expect(queryClient.getQueryData(["missing"])).toBeUndefined();
  });

  test("a fetch already in flight cannot land on top of the edit", async () => {
    const queryClient = client();
    queryClient.setQueryData(["counter"], { count: 1 });

    let answer!: (value: Counter) => void;
    const inFlight = queryClient
      .fetchQuery({
        queryKey: ["counter"],
        queryFn: () => new Promise<Counter>((resolve) => (answer = resolve)),
        staleTime: 0,
      })
      // Cancelling with data present resolves to that data or rejects; either is fine here.
      .catch(() => undefined);

    await applyOptimistic(queryClient, [
      cacheEdit<Counter>(["counter"], (data) => ({ count: data.count + 1 })),
    ]);
    answer({ count: 1 });
    await inFlight;

    expect(queryClient.getQueryData<Counter>(["counter"])).toEqual({ count: 2 });
  });

  test("two edits to one query roll back to the data before the first", async () => {
    const queryClient = client();
    queryClient.setQueryData(["counter"], { count: 1 });

    const snapshot = await applyOptimistic(queryClient, [
      cacheEdit<Counter>(["counter"], (data) => ({ count: data.count + 1 })),
      cacheEdit<Counter>(["counter"], (data) => ({ count: data.count * 10 })),
    ]);
    expect(queryClient.getQueryData<Counter>(["counter"])).toEqual({ count: 20 });

    rollback(queryClient, snapshot);
    expect(queryClient.getQueryData<Counter>(["counter"])).toEqual({ count: 1 });
  });

  test("rollback without a snapshot does nothing", () => {
    const queryClient = client();
    queryClient.setQueryData(["counter"], { count: 1 });
    rollback(queryClient, undefined);
    expect(queryClient.getQueryData<Counter>(["counter"])).toEqual({ count: 1 });
  });
});
