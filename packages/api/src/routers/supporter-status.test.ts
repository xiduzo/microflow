import { describe, expect, test } from "bun:test";
import { createSupporterStatusCache, type SupporterStatus } from "./supporter-status";

const SUPPORTER: SupporterStatus = { isSupporter: true, since: "2026-01-01T00:00:00.000Z" };
const NOT: SupporterStatus = { isSupporter: false, since: null };

/** A cache over a scripted provider and a clock the test moves by hand. */
function setup(answer: (userId: string) => SupporterStatus | Error, maxEntries?: number) {
  const calls: string[] = [];
  let time = 0;
  const cache = createSupporterStatusCache({
    lookup: async (userId) => {
      calls.push(userId);
      const result = answer(userId);
      if (result instanceof Error) throw result;
      return result;
    },
    ttlMs: 300,
    negativeTtlMs: 60,
    maxEntries,
    now: () => time,
  });
  return { cache, calls, advance: (ms: number) => void (time += ms) };
}

describe("supporter status cache", () => {
  test("a second request inside the TTL does not ask the provider again", async () => {
    const { cache, calls, advance } = setup(() => SUPPORTER);

    expect(await cache.get("ada")).toEqual(SUPPORTER);
    advance(299);
    expect(await cache.get("ada")).toEqual(SUPPORTER);

    expect(calls).toEqual(["ada"]);
  });

  test("it asks again once the TTL has passed", async () => {
    const { cache, calls, advance } = setup(() => SUPPORTER);

    await cache.get("ada");
    advance(300);
    await cache.get("ada");

    expect(calls).toEqual(["ada", "ada"]);
  });

  test("each user has their own entry", async () => {
    const { cache, calls } = setup((userId) => (userId === "ada" ? SUPPORTER : NOT));

    expect(await cache.get("ada")).toEqual(SUPPORTER);
    expect(await cache.get("bob")).toEqual(NOT);
    expect(await cache.get("ada")).toEqual(SUPPORTER);

    expect(calls).toEqual(["ada", "bob"]);
  });

  test("'not a supporter' is remembered for the shorter TTL", async () => {
    let status = NOT;
    const { cache, calls, advance } = setup(() => status);

    expect(await cache.get("ada")).toEqual(NOT);
    status = SUPPORTER; // they subscribe
    advance(59);
    expect(await cache.get("ada")).toEqual(NOT);
    advance(1);
    expect(await cache.get("ada")).toEqual(SUPPORTER);

    expect(calls).toEqual(["ada", "ada"]);
  });

  test("concurrent requests for one user share a single lookup", async () => {
    const { cache, calls } = setup(() => SUPPORTER);

    const answers = await Promise.all([cache.get("ada"), cache.get("ada"), cache.get("ada")]);

    expect(answers).toEqual([SUPPORTER, SUPPORTER, SUPPORTER]);
    expect(calls).toEqual(["ada"]);
  });

  test("a provider failure reads as 'not a supporter' and is not remembered", async () => {
    let answer: SupporterStatus | Error = new Error("provider down");
    const { cache, calls } = setup(() => answer);

    expect(await cache.get("ada")).toEqual(NOT);
    answer = SUPPORTER;
    expect(await cache.get("ada")).toEqual(SUPPORTER);

    expect(calls).toEqual(["ada", "ada"]);
    expect(cache.size).toBe(1);
  });

  test("invalidate makes the next request ask again", async () => {
    let status = NOT;
    const { cache, calls } = setup(() => status);

    await cache.get("ada");
    status = SUPPORTER;
    cache.invalidate("ada");

    expect(await cache.get("ada")).toEqual(SUPPORTER);
    expect(calls).toEqual(["ada", "ada"]);
  });

  test("it never holds more than maxEntries, dropping the oldest first", async () => {
    const { cache, calls } = setup(() => SUPPORTER, 2);

    await cache.get("ada");
    await cache.get("bob");
    await cache.get("cy"); // evicts ada
    expect(cache.size).toBe(2);

    await cache.get("bob");
    await cache.get("cy");
    expect(calls).toEqual(["ada", "bob", "cy"]);

    await cache.get("ada"); // gone, so asked again
    expect(calls).toEqual(["ada", "bob", "cy", "ada"]);
    expect(cache.size).toBe(2);
  });

  test("expired entries are swept before a live one is evicted", async () => {
    const { cache, calls, advance } = setup((userId) => (userId === "old" ? NOT : SUPPORTER), 2);

    await cache.get("ada");
    await cache.get("old"); // short TTL
    advance(100);
    await cache.get("bob"); // sweeps "old" rather than evicting the older "ada"

    await cache.get("ada");
    expect(calls).toEqual(["ada", "old", "bob"]);
  });
});
