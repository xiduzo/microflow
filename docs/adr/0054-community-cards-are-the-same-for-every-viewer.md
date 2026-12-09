# ADR-0054 — Community cards are the same for every viewer

- **Status:** accepted (2026-12-09)
- **Date:** 2026-12-09
- **Deciders:** sander
- **Refines:** [ADR-0034](0034-database-handle-bound-at-the-composition-root.md)

> **Decision:** what the Community shows (`community.list`, `get`, `byAuthor`)
> does not depend on who asks, and the server caches it in memory for 60
> seconds. What does depend on the viewer, whether they bookmarked a flow and
> whether it is theirs, is a separate authenticated query,
> `community.viewerFlags`, keyed by flow id and never cached on the server.

## Context

A page of Community cards is an aggregate (bookmark counts and fork counts
over two tables) plus one decoded snapshot per card. Every visitor asks for
the same first page. With `bookmarked` and `isOwn` stamped onto each card the
answer was different per viewer, so nothing could be shared between two
requests, signed in or not.

## Decision

**The cards.** `browseCommunity`, `getCommunityFlow` and `getCommunityAuthor`
take no viewer. A card is the row, its decoded snapshot and its author with
their Collab identity.

**The cache.** One `TimedCache` in the Flow library holds these reads for 60
seconds, at most 64 entries, least recently used out first. The key is the
read and its arguments: sort, page and lower-cased search for the list; the
flow id; the author id and page. Requests for a key that is loading share the
one load. A read that fails (a flow that is not published) is not kept.

**Invalidation.** Everything in the Flow library that changes what a card
shows empties the cache: publish, unpublish, rename and recolour, delete,
bookmark and fork. The person who made the change sees it on their next read.
A change made elsewhere shows when the entry expires: a save on another server
instance during a deploy, a maker changing their name or Collab identity.

**The viewer's flags.** `community.viewerFlags({ ids })` (signed-in only, at
most 100 ids) answers `{ [flowId]: { bookmarked, isOwn } }` for the ids that
are published flows, in one query. The viewer's own bookmark list
(`community.bookmarks`) returns the same cards and is not cached, being one
user's.

**Builds that read the flags off the cards.** An installed desktop app keeps
the web code it shipped with, and builds from before `viewerFlags` read
`bookmarked` and `isOwn` on each card. For a signed-in caller the router
(`withLegacyViewerFlags`, `community.ts`) puts the two back on a copy of the
cards it returns, from the same query. The cached cards never carry them, and
a signed-out caller gets the cards as cached.

**The web app** merges the two in `useWithViewerFlags`
(`apps/web/src/community/viewer-flags.ts`): cards show at once, flags land
when their query does, asked 24 ids at a time so a list that grows by a page
adds one query. Signed out, nothing is asked. A bookmark toggle is optimistic
in both places: the flag in the cached flags, the count on every cached card
(`bookmark-cache.ts`).

**The index.** `flow_forkedFromId_idx` on `flow.forked_from_id` serves the
fork-count grouping.

## Consequences

- A cached page costs no query and no decode. On the in-process Postgres, a
  page of 24 flows of 200 nodes: about 300 ms uncached, under 0.1 ms cached.
- The cache is per process. Two instances can disagree for up to 60 seconds.
- Each entry holds decoded pages; 64 entries bounds the memory whatever
  search terms arrive.
- A signed-in page load makes one more small request than before, and the
  server answers the viewer's flags twice (on the cards and in `viewerFlags`)
  for as long as `withLegacyViewerFlags` stays.

## What this does NOT decide

- Paging. The listings stay offset-based
  ([ADR-0034](0034-database-handle-bound-at-the-composition-root.md)).
- Who may publish, bookmark or fork: the routers and the Flow Access seam.

## References

- `packages/api/src/routers/flow-library.ts` — `communityCache`,
  `invalidateCommunityCache`, `communityViewerFlags`.
- `packages/api/src/routers/timed-cache.ts` — `TimedCache`.
- `packages/api/src/routers/community.ts` — `viewerFlags`.
- `apps/web/src/community/viewer-flags.ts`, `bookmark-cache.ts`,
  `community-card.tsx` (`useToggleBookmark`).
- `packages/db/src/migrations/0007_outgoing_jack_murdock.sql` — the index.
