import { describe, expect, test } from "bun:test";

import { bookmarkedIn, withBookmarkCountMoved, withBookmarkSet } from "./bookmark-cache";

const card = (id: string, bookmarkCount: number) => ({ id, name: `flow ${id}`, bookmarkCount });
const flag = (bookmarked: boolean, isOwn = false) => ({ bookmarked, isOwn });

describe("withBookmarkSet", () => {
  test("sets the viewer's flag for the flow and leaves the others", () => {
    const flags = { a: flag(false), b: flag(true, true) };

    const next = withBookmarkSet(flags, "a", true);

    expect(next).toEqual({ a: flag(true), b: flag(true, true) });
    expect(next.b).toBe(flags.b);
  });

  test("keeps whether the flow is the viewer's own", () => {
    expect(withBookmarkSet({ a: flag(false, true) }, "a", true)).toEqual({ a: flag(true, true) });
  });

  test("flags that do not cover the flow, or already say so, come back as the same object", () => {
    const flags = { a: flag(true) };
    expect(withBookmarkSet(flags, "z", true)).toBe(flags);
    expect(withBookmarkSet(flags, "a", true)).toBe(flags);
  });

  test("data of another shape is left alone", () => {
    expect(withBookmarkSet(undefined, "a", true)).toBeUndefined();
    expect(withBookmarkSet(null, "a", true)).toBeNull();
  });
});

describe("bookmarkedIn", () => {
  test("reads the flag, and is undefined when the flow is not covered", () => {
    const flags = { a: flag(true), b: flag(false) };
    expect(bookmarkedIn(flags, "a")).toBe(true);
    expect(bookmarkedIn(flags, "b")).toBe(false);
    expect(bookmarkedIn(flags, "z")).toBeUndefined();
    expect(bookmarkedIn(undefined, "a")).toBeUndefined();
  });
});

describe("withBookmarkCountMoved", () => {
  test("a single card (community.get) counts up", () => {
    expect(withBookmarkCountMoved(card("a", 3), "a", 1)).toEqual(card("a", 4));
  });

  test("removing a bookmark counts down, never below zero", () => {
    expect(withBookmarkCountMoved(card("a", 4), "a", -1)).toEqual(card("a", 3));
    expect(withBookmarkCountMoved(card("a", 0), "a", -1)).toEqual(card("a", 0));
  });

  test("paged data moves the flow on whichever page holds it", () => {
    const data = {
      pageParams: [null, 24],
      pages: [
        { items: [card("a", 1), card("b", 2)], nextCursor: 24 },
        { items: [card("c", 5)], nextCursor: null },
      ],
    };

    const next = withBookmarkCountMoved(data, "c", -1);

    expect(next.pages[1]?.items).toEqual([card("c", 4)]);
    expect(next.pageParams).toBe(data.pageParams);
    // The page without the flow, and its cards, keep their identity.
    expect(next.pages[0]).toBe(data.pages[0]);
  });

  test("an author page keeps its other fields", () => {
    const data = {
      pageParams: [null],
      pages: [{ total: 1, author: { id: "u" }, items: [card("a", 0)], nextCursor: null }],
    };
    expect(withBookmarkCountMoved(data, "a", 1).pages[0]).toEqual({
      total: 1,
      author: { id: "u" },
      items: [card("a", 1)],
      nextCursor: null,
    });
  });

  test("data without the flow comes back as the same object", () => {
    const single = card("a", 1);
    const paged = { pageParams: [null], pages: [{ items: [single], nextCursor: null }] };
    expect(withBookmarkCountMoved(single, "z", 1)).toBe(single);
    expect(withBookmarkCountMoved(paged, "z", 1)).toBe(paged);
  });

  test("up then down is where it started", () => {
    const start = card("a", 2);
    expect(withBookmarkCountMoved(withBookmarkCountMoved(start, "a", 1), "a", -1)).toEqual(start);
  });

  test("the viewer's flags are not cards, and data of another shape is left alone", () => {
    const flags = { a: flag(true) };
    expect(withBookmarkCountMoved(flags, "a", 1)).toBe(flags);
    expect(withBookmarkCountMoved(undefined, "a", 1)).toBeUndefined();
    expect(withBookmarkCountMoved(null, "a", 1)).toBeNull();
    const other = { pages: [{ rows: [] }] };
    expect(withBookmarkCountMoved(other, "a", 1)).toBe(other);
  });
});
