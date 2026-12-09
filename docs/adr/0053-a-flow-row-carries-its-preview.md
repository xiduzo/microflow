# ADR-0053 — A flow row carries its nodes and edges as a preview

- **Status:** accepted (2026-12-09)
- **Date:** 2026-12-09
- **Deciders:** sander
- **Refines:** [ADR-0034](0034-database-handle-bound-at-the-composition-root.md)

> **Decision:** the `flow` row holds a `preview` beside `ydoc`: the document's
> nodes and edges as plain JSON. Everything that writes `ydoc` writes `preview`
> from the same document, in the same statement, and stamps it with that
> save's time. `flow.list` reads `preview` and never selects or decodes a
> stored document, unless the stamp says the preview is not of the last save.

## Context

The overview draws a thumbnail for every flow the user owns or collaborates
on. `flow.list` produced the nodes and edges for them by selecting each flow's
`ydoc` and decoding it: a Yjs document per flow, per request, on the request
path. Its cost grew with the number of flows and with everything each document
holds.

The thumbnail is not a schematic. `FlowThumbnail` mounts the real node
components (`NODE_TYPES`) under a `PreviewFlowSessionProvider`, and they read
their label, icon, group, pins and configuration from `node.data`. The
overview also exports a flow from what the list returned. So what a list needs
per flow is the flow's content, in the shape `FlowDocument.getFlowData()`
gives, not a reduced outline.

## Decision

**The column.** `flow.preview` is `json`, nullable:
`{ v: 1, nodes: FlowNode[], edges: FlowEdge[] }` (`FlowPreview`,
`packages/collab/src/flow-preview.ts`). `v` is the shape's version. A reader
treats a missing preview and a preview of another version the same way: as no
preview.

**Written with the document.** Two places write `flow.ydoc`, and each writes
`preview` from the same document:

- `drizzleRoomStore.save` (every room save, and a rename with no room open):
  the preview of the merged state, in the statement that stores it.
- `insertFlow` in the Flow library (create, import, fork): the preview of the
  document it built.

A state the preview cannot be read from stores `NULL`. That never stops the
document from being saved.

**Stamped with its save.** `flow.preview_at` is the `updatedAt` of the save
the preview was taken from; both writers set the two to the same instant. A
preview is usable only while `preview_at` equals `updated_at`. A writer that
does not know the column (the previous server version, still draining its
rooms during a deploy) moves `updatedAt` and leaves the stamp behind, which
marks the preview stale instead of leaving it silently wrong. A recolour moves
`updatedAt` too; its preview is recomputed once.

**Read without the document.** `listFlows` selects `preview`, not `ydoc`. For
each flow it takes, in order: the live room's state when one is loaded
(readers take the live room ahead of the stored row, as before); the row's
preview.

**A row without a usable preview.** A row saved before the column existed has
none; a row written without it has a stale one. The first list that shows such
a row reads that one document, answers from it, and stores the preview with
its stamp: at most 25 rows per request, in one statement, leaving `updatedAt`
alone. The statement only touches a row whose `updatedAt` is still what was
read with the document and that still lacks a usable preview (none, a stamp
that differs from `updatedAt`, or another preview version). So a save that
landed meanwhile is never overwritten by the older reading, not even one that
landed in the millisecond that was read: its preview is current, and the row
is left alone. A failure to store is logged and the list still answers.

`bun run backfill:previews` (in `packages/api`) fills the whole table instead.
It counts by default and writes with `--write`, against the database named by
`DATABASE_URL` in its own environment.

## Consequences

- `flow.list` costs one row read per flow and no Yjs work. On the in-process
  Postgres, 30 flows of 200 nodes: about 170–320 ms before, 12–20 ms after.
- The response is unchanged, node `data` included: 2.5 MB of JSON for that
  list. The server gzips it ([ADR-0056](0056-the-web-container-serves-a-precompressed-build.md)),
  which takes it to about 108 kB.
- A flow's content is stored twice. The preview is the smaller copy: it has
  no CRDT history.
- A writer of `flow.ydoc` that does not write `preview` costs one decode on
  the next list, as long as it moves `updatedAt`. One that changes the
  document and keeps `updatedAt` would leave a stale preview unnoticed; no
  code does.

## What this does NOT decide

- A reduced thumbnail (positions and types only). That is a change to what
  the overview draws and to where export reads from; `v` exists so the shape
  can change and old rows recompute.
- A preview of `publishedYdoc`. Community cards are cached instead
  ([ADR-0054](0054-community-cards-are-the-same-for-every-viewer.md)).

## References

- `packages/collab/src/flow-preview.ts` — `FlowPreview`, `flowPreviewOf`,
  `flowPreviewOfState`, `readFlowPreview`.
- `packages/collab/src/drizzle-room-store.ts` — the save.
- `packages/api/src/routers/flow-library.ts` — `flowContents`,
  `storePreviews`, `backfillFlowPreviews`.
- `packages/api/src/backfill-flow-previews.ts` — the one-off script.
- `packages/db/src/migrations/0007_outgoing_jack_murdock.sql` — the columns.
- `packages/api/src/routers/flow-library.test.ts` § listFlows, "the preview is
  written with the document", backfillFlowPreviews.
