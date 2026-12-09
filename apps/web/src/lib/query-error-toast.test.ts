import { describe, expect, test } from "bun:test";
import { QueryCache, QueryClient, QueryObserver } from "@tanstack/react-query";
import { PREFETCH_META, wantsErrorToast } from "./query-error-toast";

/** A client that notes the failures it would toast, as `trpc.ts` wires it. */
function client() {
  const toasted: string[] = [];
  const queryClient = new QueryClient({
    defaultOptions: { queries: { retry: false } },
    queryCache: new QueryCache({
      onError: (error, query) => {
        if (wantsErrorToast(query)) toasted.push(error.message);
      },
    }),
  });
  return { queryClient, toasted };
}
const failing = () => Promise.reject(new Error("boom"));

describe("which failed queries raise a toast", () => {
  test("a prefetch nobody reads fails without one", async () => {
    const { queryClient, toasted } = client();
    await queryClient.prefetchQuery({ queryKey: ["flow", "a"], queryFn: failing, meta: PREFETCH_META });
    expect(queryClient.getQueryState(["flow", "a"])?.status).toBe("error");
    expect(toasted).toEqual([]);
  });

  test("a query a component reads fails with one", async () => {
    const { queryClient, toasted } = client();
    await queryClient.fetchQuery({ queryKey: ["flow", "a"], queryFn: failing }).catch(() => {});
    expect(toasted).toEqual(["boom"]);
  });

  test("a prefetch still in flight when the page mounts fails with one: the user is waiting for it", async () => {
    const { queryClient, toasted } = client();
    let reject: (error: Error) => void = () => {};
    const pending = () => new Promise<never>((_, r) => (reject = r));
    const prefetch = queryClient.prefetchQuery({ queryKey: ["flow", "a"], queryFn: pending, meta: PREFETCH_META });
    const observer = new QueryObserver(queryClient, { queryKey: ["flow", "a"], queryFn: pending });
    const unsubscribe = observer.subscribe(() => {});
    reject(new Error("boom"));
    await prefetch;
    unsubscribe();
    expect(toasted).toEqual(["boom"]);
  });
});
