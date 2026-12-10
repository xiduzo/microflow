# ADR-0053 — A flow row carries its outline as a preview

- **Status:** accepted (2026-12-09)
- **Date:** 2026-12-09
- **Deciders:** sander
- **Refines:** [ADR-0034](0034-database-handle-bound-at-the-composition-root.md)

> **Decision:** the `flow` row holds a `preview` beside `ydoc`: the
> document's outline as plain JSON (node ids, positions and stored sizes, edge
> ends). Everything that writes `ydoc` writes `preview` from the same
> document, in the same statement, and stamps it with that save's time.
> `flow.list` reads `preview` and never selects or decodes a stored document,
> unless the stamp says the preview is not of the last save. The overview
> draws each flow from it as a schematic, and Export reads the one flow it
> exports.

## Context

The overview draws a thumbnail for every flow the user owns or collaborates
on, and `flow.list` is what it draws them from. Reading each flow's `ydoc`
for that means decoding a Yjs document per flow, per request, on the request
path, and sending each node's configuration (label, icon, pins, settings) to
a card that cannot show it at thumbnail size.

## Decision

**The thumbnail is a schematic.** `FlowSchematic`
(`apps/web/src/flows/flow-schematic.tsx`) draws a flow as one SVG: a rounded
box per node, a curved wire per edge from the source's right side to the
target's left side, framed to fit over a dot grid. It mounts no React Flow and
no node components. A node with no stored size is drawn at 320×160
(`schematicLayout`, `flow-schematic-layout.ts`). The overview's spotlight and
flow cards use it, the local flow included (a full `FlowNode` draws the same
as its outline).

**The column.** `flow.preview` is `json`, nullable:
`{ v: 2, nodes: PreviewNode[], edges: PreviewEdge[] }` (`FlowPreview`,
`packages/collab/src/flow-preview.ts`), where a node is
`{ id, position: { x, y }, width?, height? }` in whole pixels (`width` and
`height` only when the node has a stored size) and an edge is
`{ source, target }`. `v` is the shape's version. A reader treats a missing
preview and a preview of another version the same way: as no preview.

**Written with the document.** Two places write `flow.ydoc`, and each writes
`preview` from the same document:

- `drizzleRoomStore.save` (every room save, and a rename with no room open):
  the preview of the state it stores, in the same statement. When the room
  is the only writer the state is stored as the room encoded it, and the
  preview is the one the room read from its live document in the same step;
  when something else wrote the row since, the state is a merge and the
  preview is read from the merge ([ADR-0015](0015-room-connection-owns-access.md),
  "A save merges only when something else wrote").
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
(readers take the live room ahead of the stored row); the row's preview. Each
listed flow carries the preview's `nodes` and `edges` and nothing else of the
document.

**A row without a usable preview.** A row saved before the column existed has
none; a row written without it has a stale one; a row written by an earlier
shape has one of another version. The first list that shows such a row reads
that one document, answers from it, and stores the preview with its stamp: at
most 25 rows per request, in one statement, leaving `updatedAt` alone. The
statement only touches a row whose `updatedAt` is still what was read with the
document and that still lacks a usable preview (none, a stamp that differs
from `updatedAt`, or another preview version). So a save that landed
meanwhile is never overwritten by the older reading, not even one that landed
in the millisecond that was read: its preview is current, and the row is left
alone. A failure to store is logged and the list still answers.

`bun run backfill:previews` (in `packages/api`) fills the whole table instead.
It counts by default and writes with `--write`, against the database named by
`DATABASE_URL` in its own environment.

**Export reads the flow.** The list has no node types or configuration, so
Export on the overview (`useExportListedFlow`, `listedFlowData`) reads the one
flow it exports: `flow.get` for a cloud flow, the device's document for the
local flow.

## Consequences

- `flow.list` costs one row read per flow and no Yjs work. On the in-process
  Postgres, 30 flows of 200 nodes list in about 12–20 ms.
- For that list the response is 0.73 MB of JSON, 91 kB gzipped
  (`flow-list-payload.test.ts`); with node configuration it was 2.8 MB,
  237 kB gzipped. The server gzips it
  ([ADR-0056](0056-the-web-container-serves-a-precompressed-build.md)).
- A card is a few hundred SVG elements, not a React Flow instance with a node
  component per node.
- A thumbnail shows layout and wiring, not what each node is. A node keeps
  the size it was resized to; others are drawn at one default size, so a
  schematic's boxes can differ from the editor's.
- Export costs one `flow.get` round trip.
- A flow's content is stored twice. The preview is the smaller copy: an
  outline, with no configuration and no CRDT history.
- A writer of `flow.ydoc` that does not write `preview` costs one decode on
  the next list, as long as it moves `updatedAt`. One that changes the
  document and keeps `updatedAt` would leave a stale preview unnoticed; no
  code does.

## What this does NOT decide

- Template cards and Community cards. They draw with the node components
  (`FlowThumbnail`) from their own data: templates ship with the app,
  Community cards are cached ([ADR-0054](0054-community-cards-are-the-same-for-every-viewer.md)).
  There is no preview of `publishedYdoc`.

## References

- `packages/collab/src/flow-preview.ts` — `FlowPreview`, `PreviewNode`,
  `PreviewEdge`, `flowPreviewOf`, `flowPreviewOfState`, `readFlowPreview`.
- `packages/collab/src/drizzle-room-store.ts` — the save.
- `packages/api/src/routers/flow-library.ts` — `listFlows`, `flowContents`,
  `storePreviews`, `backfillFlowPreviews`.
- `packages/api/src/backfill-flow-previews.ts` — the one-off script.
- `packages/db/src/migrations/0007_outgoing_jack_murdock.sql` — the columns.
- `apps/web/src/flows/flow-schematic.tsx`, `flow-schematic-layout.ts` — the
  thumbnail.
- `apps/web/src/flows/export-listed-flow.ts` — what Export reads.
- `packages/api/src/routers/flow-library.test.ts` § listFlows, "the preview is
  written with the document", backfillFlowPreviews;
  `packages/api/src/routers/flow-list-payload.test.ts` — the size.
