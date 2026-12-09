/**
 * What toggling a bookmark does to cached Community data, before the server
 * answers. A bookmark lives in two places:
 *
 * - whether the viewer holds it is in the viewer's flags
 *   (`community.viewerFlags`): a record of flow id to `{ bookmarked, isOwn }`;
 * - how many people hold it is on the card, which every other `community.*`
 *   query carries, either alone (`community.get`) or in pages of `items` (the
 *   list, an author's flows, the viewer's bookmarks).
 *
 * So a toggle sets the flag in the first and moves the count in the second.
 */

export type ViewerFlags = Record<string, { bookmarked: boolean; isOwn: boolean }>;

type Counted = { id: string; bookmarkCount: number };

function isFlags(value: unknown): value is ViewerFlags {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isCard(value: unknown): value is Counted {
  if (typeof value !== "object" || value === null) return false;
  const card = value as Record<string, unknown>;
  return typeof card.id === "string" && typeof card.bookmarkCount === "number";
}

function moved<T extends Counted>(card: T, by: 1 | -1): T {
  return { ...card, bookmarkCount: Math.max(0, card.bookmarkCount + by) };
}

function hasItems(value: unknown): value is { items: unknown[] } {
  return typeof value === "object" && value !== null && Array.isArray((value as { items?: unknown }).items);
}

function hasPages(value: unknown): value is { pages: unknown[] } {
  return typeof value === "object" && value !== null && Array.isArray((value as { pages?: unknown }).pages);
}

/**
 * `flags` (the cached result of a `community.viewerFlags` query) with flow
 * `flowId` bookmarked or not. Flags that do not cover the flow, or already
 * say so, come back as the same object.
 */
export function withBookmarkSet<T>(flags: T, flowId: string, bookmarked: boolean): T {
  if (!isFlags(flags)) return flags;
  const current = flags[flowId];
  if (!current || current.bookmarked === bookmarked) return flags;
  return { ...flags, [flowId]: { ...current, bookmarked } };
}

/**
 * Whether `flags` shows flow `flowId` as bookmarked, or `undefined` when it
 * does not cover the flow. Used to read where a toggle starts from, and to
 * check the optimistic result against the server.
 */
export function bookmarkedIn(flags: unknown, flowId: string): boolean | undefined {
  if (!isFlags(flags)) return undefined;
  const current = flags[flowId];
  return typeof current?.bookmarked === "boolean" ? current.bookmarked : undefined;
}

/**
 * `data` (the cached result of a `community.*` query that carries cards) with
 * flow `flowId`'s bookmark count moved by one, never below zero. Data that
 * does not hold the flow comes back as the same object.
 */
export function withBookmarkCountMoved<T>(data: T, flowId: string, by: 1 | -1): T {
  if (isCard(data)) return data.id === flowId ? moved(data, by) : data;

  if (hasPages(data)) {
    let changed = false;
    const pages = data.pages.map((page) => {
      if (!hasItems(page)) return page;
      if (!page.items.some((item) => isCard(item) && item.id === flowId)) return page;
      changed = true;
      return {
        ...page,
        items: page.items.map((item) => (isCard(item) && item.id === flowId ? moved(item, by) : item)),
      };
    });
    return changed ? { ...data, pages } : data;
  }

  return data;
}
