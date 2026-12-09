import { describe, expect, test } from "bun:test";
import { TimedCache } from "./timed-cache";

function cacheAt(start = 0, maxEntries = 2) {
  const clock = { now: start };
  const cache = new TimedCache<string>({ ttlMs: 1_000, maxEntries, now: () => clock.now });
  let loads = 0;
  const load = (value: string) => async () => {
    loads++;
    return value;
  };
  return { cache, clock, load, loads: () => loads };
}

describe("TimedCache", () => {
  test("serves the loaded value until it expires, then loads again", async () => {
    const { cache, clock, load, loads } = cacheAt();

    expect(await cache.get("a", load("first"))).toBe("first");
    clock.now = 999;
    expect(await cache.get("a", load("second"))).toBe("first");
    expect(loads()).toBe(1);

    clock.now = 1_000;
    expect(await cache.get("a", load("second"))).toBe("second");
    expect(loads()).toBe(2);
  });

  test("callers asking while a key loads share the one load", async () => {
    const { cache, load, loads } = cacheAt();

    const [one, two] = await Promise.all([cache.get("a", load("x")), cache.get("a", load("y"))]);

    expect([one, two]).toEqual(["x", "x"]);
    expect(loads()).toBe(1);
  });

  test("a failed load is not kept", async () => {
    const { cache, load } = cacheAt();

    await expect(
      cache.get("a", async () => {
        throw new Error("down");
      }),
    ).rejects.toThrow("down");
    expect(await cache.get("a", load("recovered"))).toBe("recovered");
  });

  test("holds at most maxEntries keys, dropping the least recently used", async () => {
    const { cache, load, loads } = cacheAt(0, 2);

    await cache.get("a", load("a"));
    await cache.get("b", load("b"));
    await cache.get("a", load("a")); // touch: "b" is now the oldest
    await cache.get("c", load("c"));

    expect(cache.size).toBe(2);
    await cache.get("a", load("a"));
    expect(loads()).toBe(3);
    await cache.get("b", load("b"));
    expect(loads()).toBe(4);
  });

  test("clear drops everything, including a load still in flight", async () => {
    const { cache, load, loads } = cacheAt();

    const stale = cache.get("a", load("before"));
    cache.clear();
    expect(await cache.get("a", load("after"))).toBe("after");
    expect(await stale).toBe("before");
    expect(loads()).toBe(2);
  });
});
