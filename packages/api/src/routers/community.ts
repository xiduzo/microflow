import { z } from "zod";
import { protectedProcedure, publicProcedure, router } from "../index";
import {
  browseCommunity,
  communityViewerFlags,
  forkCommunityFlow,
  getCommunityAuthor,
  getCommunityFlow,
  listBookmarkedFlows,
  toggleBookmark,
  type CommunityViewerFlags,
} from "./flow-library";

/** Offset-based cursor: good enough until the community needs keyset paging. */
const cursorSchema = z.number().int().min(0).nullish();

// ============================================================================
// Router — browsing and profiles are public; bookmarking and forking into an
// account require a session. Publishing lives on the flow router (owner-only).
// The Community flow rules themselves live in the Flow library.
//
// `list`, `get` and `byAuthor` answer the same for every viewer (and are
// cached on that basis). What depends on the viewer comes from `viewerFlags`.
// ============================================================================

/**
 * Compatibility with app builds released before `viewerFlags` existed (the
 * desktop app ships its web code, so an installed copy keeps asking the old
 * way): those read `bookmarked` and `isOwn` off each card. For a signed-in
 * caller the flags are put back on a copy of the cards, from the same query
 * `viewerFlags` runs. The cached cards themselves stay without them, and a
 * signed-out caller gets them as they are.
 *
 * The current web app ignores these two fields and asks `viewerFlags`. Once no
 * build in use predates it, this function and its four calls can go.
 */
async function withLegacyViewerFlags<T extends { id: string }>(
  cards: T[],
  viewerId: string | undefined,
): Promise<Array<T & Partial<CommunityViewerFlags>>> {
  if (!viewerId || cards.length === 0) return cards;
  const flags = await communityViewerFlags(
    cards.map((card) => card.id),
    viewerId,
  );
  return cards.map((card) => ({
    ...card,
    bookmarked: flags[card.id]?.bookmarked ?? false,
    isOwn: flags[card.id]?.isOwn ?? false,
  }));
}

export const communityRouter = router({
  /**
   * Browse published flows. Anyone, signed in or not. Cursor-paginated.
   */
  list: publicProcedure
    .input(
      z.object({
        search: z.string().optional(),
        sort: z.enum(["popular", "recent"]).default("popular"),
        cursor: cursorSchema,
      })
    )
    .query(async ({ ctx, input }) => {
      const page = await browseCommunity(input);
      return { ...page, items: await withLegacyViewerFlags(page.items, ctx.session?.user.id) };
    }),

  /**
   * One published flow, full snapshot for the preview page.
   */
  get: publicProcedure
    .input(z.object({ id: z.string() }))
    .query(async ({ ctx, input }) => {
      const card = await getCommunityFlow(input.id);
      return (await withLegacyViewerFlags([card], ctx.session?.user.id))[0]!;
    }),

  /**
   * Public author profile: the user and their published flows, paginated.
   */
  byAuthor: publicProcedure
    .input(z.object({ userId: z.string(), cursor: cursorSchema }))
    .query(async ({ ctx, input }) => {
      const profile = await getCommunityAuthor(input.userId, input.cursor);
      return {
        ...profile,
        items: await withLegacyViewerFlags(profile.items, ctx.session?.user.id),
      };
    }),

  /**
   * The viewer's own relation to the given published flows: bookmarked, and
   * theirs. Keyed by flow id; an id that is not a Community flow is left out.
   */
  viewerFlags: protectedProcedure
    .input(z.object({ ids: z.array(z.string()).max(100) }))
    .query(({ ctx, input }) => communityViewerFlags(input.ids, ctx.session.user.id)),

  /**
   * The viewer's bookmarked community flows, most recently saved first.
   */
  bookmarks: protectedProcedure
    .input(z.object({ cursor: cursorSchema }))
    .query(async ({ ctx, input }) => {
      const page = await listBookmarkedFlows(ctx.session.user.id, input.cursor);
      return { ...page, items: await withLegacyViewerFlags(page.items, ctx.session.user.id) };
    }),

  /**
   * Bookmark or un-bookmark a published flow
   */
  toggleBookmark: protectedProcedure
    .input(z.object({ flowId: z.string() }))
    .mutation(({ ctx, input }) => toggleBookmark(input.flowId, ctx.session.user.id)),

  /**
   * Copy a published flow into the caller's own flows.
   * Signed-out users fork client-side into the local flow instead.
   */
  fork: protectedProcedure
    .input(z.object({ id: z.string() }))
    .mutation(({ ctx, input }) => forkCommunityFlow(input.id, ctx.session.user.id)),
});
