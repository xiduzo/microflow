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
    .query(({ input }) => browseCommunity(input)),

  /**
   * One published flow, full snapshot for the preview page.
   */
  get: publicProcedure
    .input(z.object({ id: z.string() }))
    .query(({ input }) => getCommunityFlow(input.id)),

  /**
   * Public author profile: the user and their published flows, paginated.
   */
  byAuthor: publicProcedure
    .input(z.object({ userId: z.string(), cursor: cursorSchema }))
    .query(({ input }) => getCommunityAuthor(input.userId, input.cursor)),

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
    .query(({ ctx, input }) => listBookmarkedFlows(ctx.session.user.id, input.cursor)),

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
