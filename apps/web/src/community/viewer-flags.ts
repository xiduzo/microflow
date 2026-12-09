import { useMemo } from "react";
import { useQueries } from "@tanstack/react-query";

import { authClient } from "@/account/auth-client";
import { trpc } from "@/lib/trpc";
import type { ViewerFlags } from "./bookmark-cache";

/**
 * Community cards are the same for every viewer (the server caches them on
 * that basis). What a card is to *this* viewer, bookmarked and theirs, comes
 * from `community.viewerFlags` and is merged in here. Signed out, there is
 * nothing to ask: no card is bookmarked or the viewer's own.
 */

type Flagged = { bookmarked: boolean; isOwn: boolean };

/**
 * Ids are asked for in groups this size, the server's page size. A list that
 * grows by a page then adds one query and leaves the earlier ones cached.
 */
const IDS_PER_QUERY = 24;

/** Merged cards by the card they came from, so an unchanged card keeps its identity. */
const merged = new WeakMap<object, Flagged & { flow: unknown }>();

function withFlags<T extends { id: string } & Partial<Flagged>>(
  card: T,
  flags: Flagged | undefined,
  isSignedIn: boolean,
): T & Flagged {
  // Until the flags land, what the server put on the card itself (it still
  // does for a signed-in caller, for older builds) is the best answer. Signed
  // out, a card cached from before the sign-out says nothing.
  const bookmarked = isSignedIn && (flags?.bookmarked ?? card.bookmarked ?? false);
  const isOwn = isSignedIn && (flags?.isOwn ?? card.isOwn ?? false);
  const hit = merged.get(card);
  if (hit && hit.bookmarked === bookmarked && hit.isOwn === isOwn) return hit.flow as T & Flagged;
  const flow = { ...card, bookmarked, isOwn };
  merged.set(card, { bookmarked, isOwn, flow });
  return flow;
}

/**
 * `cards` (from `community.list`, `get`, `byAuthor` or `bookmarks`) with the
 * viewer's flags on each. The cards show at once, unflagged; the flags land
 * when their query does.
 */
export function useWithViewerFlags<T extends { id: string } & Partial<Flagged>>(
  cards: T[] | undefined,
): Array<T & Flagged> | undefined {
  const { data: session } = authClient.useSession();
  const isSignedIn = !!session?.user;

  const idKey = cards?.map((card) => card.id).join("\n") ?? "";
  const groups = useMemo(() => {
    const ids = idKey ? idKey.split("\n") : [];
    const out: string[][] = [];
    for (let i = 0; i < ids.length; i += IDS_PER_QUERY) out.push(ids.slice(i, i + IDS_PER_QUERY));
    return out;
  }, [idKey]);

  const flags = useQueries({
    queries: groups.map((ids) => ({
      ...trpc.community.viewerFlags.queryOptions({ ids }),
      enabled: isSignedIn,
    })),
    combine: (results) => results.map((result) => result.data as ViewerFlags | undefined),
  });

  if (!cards) return undefined;
  return cards.map((card, index) =>
    withFlags(card, flags[Math.floor(index / IDS_PER_QUERY)]?.[card.id], isSignedIn),
  );
}
