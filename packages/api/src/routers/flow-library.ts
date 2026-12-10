import { and, desc, eq, ilike, inArray, isNotNull, or, sql, type SQL } from "drizzle-orm";
import { db } from "@microflow/db";
import { flow, flowBookmark, flowCollaborator } from "@microflow/db/schema/flow";
import { user } from "@microflow/db/schema/auth";
import { DEFAULT_COLLAB_IDENTITY, userSettings } from "@microflow/db/schema/user-settings";
import {
  FLOW_PREVIEW_VERSION,
  FlowDocument,
  flowPreviewOf,
  flowPreviewOfState,
  readFlowPreview,
  yjsServer,
  type FlowEdge,
  type FlowNode,
  type FlowPreview,
  type PreviewEdge,
  type PreviewNode,
} from "@microflow/collab/server";
import { mirrorNameToDocument } from "./flow-rename";
import { TimedCache } from "./timed-cache";

/**
 * The Flow library: the one module that owns the flow row and its documents.
 *
 * A cloud flow is a row plus two Yjs documents: `ydoc`, which collaborators
 * edit (the live room holds the current copy while one is loaded), and
 * `publishedYdoc`, the frozen snapshot the Community sees. Everything that
 * creates, reads, renames, publishes, lists, bookmarks or forks a flow goes
 * through here, so those rules are stated once:
 *
 * - A new flow starts from content: nothing (new), nodes and edges (import),
 *   or a Community flow's snapshot (fork). All three build the document the
 *   same way.
 * - Readers take the live room's document ahead of the stored one.
 * - The row also carries the document's outline as plain JSON (`preview`:
 *   node ids, positions and sizes, edge ends), written by everything that
 *   writes `ydoc`. Listing reads that and never the document.
 * - Publishing snapshots the current document; later edits stay private until
 *   the next publish. A flow is a Community flow while `publishedAt` is set.
 * - Popularity is the bookmark count; fork counts derive from `forkedFromId`.
 * - What the Community shows is the same for every viewer and is cached for
 *   a minute. What differs per viewer (their bookmark, whether the flow is
 *   theirs) is a separate, uncached read.
 * - People shown next to a flow carry their Collab identity.
 *
 * It does not decide who may call it. The routers run the Flow Access check
 * (`requireFlowAccess`, `flow-access.ts`) and then make one call into here.
 */

// ============================================================================
// Errors
// ============================================================================

/** What the library was asked for is not there (or is not published). */
export class FlowLibraryNotFound extends Error {
  constructor(readonly what: "flow" | "user") {
    super(what === "flow" ? "Flow not found" : "User not found");
    this.name = "FlowLibraryNotFound";
  }
}

// ============================================================================
// Collab identity
// ============================================================================

/** The colour and icon a user appears with next to a flow and in a room. */
export type CollabIdentity = { collabColor: string; collabIcon: string };

/** A user's Collab identity, falling back to the default for what is unset. */
export function collabIdentity(
  settings: { collabColor?: string | null; collabIcon?: string | null } | null | undefined,
): CollabIdentity {
  return {
    collabColor: settings?.collabColor ?? DEFAULT_COLLAB_IDENTITY.collabColor,
    collabIcon: settings?.collabIcon ?? DEFAULT_COLLAB_IDENTITY.collabIcon,
  };
}

/** One settings query for a whole set of people; returns the lookup. */
async function identitiesOf(userIds: string[]): Promise<(userId: string) => CollabIdentity> {
  const ids = [...new Set(userIds)];
  const rows = ids.length
    ? await db.query.userSettings.findMany({
        where: inArray(userSettings.userId, ids),
        columns: { userId: true, collabColor: true, collabIcon: true },
      })
    : [];
  const byUser = new Map(rows.map((row) => [row.userId, row]));
  return (userId) => collabIdentity(byUser.get(userId));
}

// ============================================================================
// Documents
// ============================================================================

const uid = () => Math.random().toString(36).substring(2, 9) + Date.now().toString(36);

/**
 * The flow's document as collaborators see it right now. `flow.ydoc` trails a
 * live room by up to the persist ceiling (or longer while the store is
 * failing), so readers take the room's state when one is loaded.
 */
function currentYdoc(flowId: string, stored: Buffer | null): Buffer | null {
  const live = yjsServer.currentState(flowId);
  return live ? Buffer.from(live) : stored;
}

/** Nodes and edges of an encoded document; an unreadable one reads as empty. */
function readDocument(ydoc: Buffer | null): { nodes: FlowNode[]; edges: FlowEdge[] } {
  if (!ydoc) return { nodes: [], edges: [] };
  let document: FlowDocument | undefined;
  try {
    document = FlowDocument.decode(new Uint8Array(ydoc));
    return document.getFlowData();
  } catch {
    return { nodes: [], edges: [] };
  } finally {
    document?.destroy();
  }
}

type FlowContent = { name: string; nodes?: FlowNode[]; edges?: FlowEdge[] };

/**
 * A fresh document carrying `content` (the name goes into its meta too), and
 * the preview of that same document.
 */
function writeDocument(content: FlowContent): { ydoc: Buffer; preview: FlowPreview } {
  const document = FlowDocument.createEmpty();
  try {
    document.setMeta({ name: content.name });
    if (content.nodes || content.edges) {
      document.setFlowData(content.nodes ?? [], content.edges ?? []);
    }
    return { ydoc: Buffer.from(document.encode()), preview: flowPreviewOf(document) };
  } finally {
    document.destroy();
  }
}

// ============================================================================
// Previews
// ============================================================================

/** What a list carries per flow for its thumbnail: the preview's nodes and edges. */
type FlowOutline = { nodes: PreviewNode[]; edges: PreviewEdge[] };

const EMPTY_CONTENTS: FlowOutline = { nodes: [], edges: [] };
const EMPTY_PREVIEW: FlowPreview = { v: FLOW_PREVIEW_VERSION, nodes: [], edges: [] };

/** How many missing previews one list stores. It still shows every flow. */
const PREVIEWS_STORED_PER_LIST = 25;

/**
 * Matches a row whose preview cannot be used: absent, of another version, or
 * taken from an earlier save than the row's last (`previewAt` trails
 * `updatedAt`: something wrote the row without writing the preview).
 */
const lacksPreview = sql`("flow"."preview" is null
  or "flow"."preview_at" is distinct from "flow"."updated_at"
  or ("flow"."preview"->>'v') is distinct from ${String(FLOW_PREVIEW_VERSION)})`;

type PreviewedRow = {
  id: string;
  preview: unknown;
  previewAt: Date | null;
  updatedAt: Date;
};

/** The row's preview, when it has one this code can read and it is of the row's last save. */
function currentPreview(row: PreviewedRow): FlowPreview | null {
  if (!row.previewAt || row.previewAt.getTime() !== row.updatedAt.getTime()) return null;
  return readFlowPreview(row.preview);
}

/** A preview computed from a stored document, and the `updatedAt` (as text) of the row it was read with. */
type ComputedPreview = { id: string; preview: FlowPreview; seen: string };

/** Read the documents of `where`-matching rows and compute their previews. */
async function computePreviews(where: SQL | undefined, limit?: number) {
  const query = db
    .select({ id: flow.id, ydoc: flow.ydoc, seen: sql<string>`${flow.updatedAt}::text` })
    .from(flow)
    .where(where)
    .orderBy(flow.id)
    .$dynamic();
  const rows = await (limit ? query.limit(limit) : query);
  return rows.map((row) => ({
    id: row.id,
    seen: row.seen,
    // A row with no document is an empty flow; an unreadable one has no preview.
    preview: row.ydoc ? flowPreviewOfState(row.ydoc) : EMPTY_PREVIEW,
  }));
}

/**
 * The current outline of each listed flow, by id, without opening a stored
 * document: a live room's state when one is loaded, the row's preview
 * otherwise.
 *
 * A row whose preview cannot be used (saved before previews existed, or by a
 * server that does not write them) has its document read once, here, and the
 * preview stored for the next list: at most `PREVIEWS_STORED_PER_LIST` rows
 * per call, so a long list spreads the writes over a few requests instead of
 * making one request pay for all of them.
 */
async function flowContents(rows: PreviewedRow[]) {
  const contents = new Map<string, FlowOutline>();
  const missing: string[] = [];

  for (const row of rows) {
    if (contents.has(row.id)) continue;
    const live = yjsServer.currentState(row.id);
    const preview = live ? flowPreviewOfState(live) : currentPreview(row);
    if (preview) contents.set(row.id, { nodes: preview.nodes, edges: preview.edges });
    else if (live) contents.set(row.id, EMPTY_CONTENTS);
    else missing.push(row.id);
  }
  if (missing.length === 0) return contents;

  const computed: ComputedPreview[] = [];
  for (const { id, preview, seen } of await computePreviews(inArray(flow.id, missing))) {
    contents.set(id, preview ? { nodes: preview.nodes, edges: preview.edges } : EMPTY_CONTENTS);
    if (preview) computed.push({ id, preview, seen });
  }

  await storePreviews(computed.slice(0, PREVIEWS_STORED_PER_LIST));
  return contents;
}

/**
 * Store previews computed from stored documents, in one statement. Only a row
 * that has not been written since its document was read is touched
 * (`updatedAt` still what was seen): a save that landed meanwhile wrote a
 * newer preview, or none, and either way this one is out of date.
 *
 * `updatedAt` is the application's clock, in milliseconds, so a save can land
 * in the millisecond that was seen. The row must therefore also still lack a
 * usable preview: one whose preview is current is never touched, whatever
 * its `updatedAt`.
 *
 * Not an edit, so `updatedAt` stays. A failure is logged and the list goes
 * on: the next one tries again. Returns how many rows were written.
 */
export async function storePreviews(previews: ComputedPreview[]): Promise<number> {
  if (previews.length === 0) return 0;
  try {
    const values = sql.join(
      previews.map(({ id, preview, seen }) => sql`(${id}, ${JSON.stringify(preview)}, ${seen})`),
      sql`, `,
    );
    const result = await db.execute(
      sql`update "flow" set "preview" = filled.preview::json, "preview_at" = "flow"."updated_at"
          from (values ${values}) as filled(id, preview, seen)
          where "flow"."id" = filled.id and "flow"."updated_at" = filled.seen::timestamp
            and ${lacksPreview}`,
    );
    // node-postgres reports `rowCount`, the in-process Postgres `affectedRows`.
    const counts = result as { rowCount?: number | null; affectedRows?: number };
    return counts.rowCount ?? counts.affectedRows ?? 0;
  } catch (error) {
    console.warn("[flow-library] could not store flow previews", error);
    return 0;
  }
}

/** How many flows have no preview that can be used. */
export async function flowsLackingPreview(): Promise<number> {
  const [row] = await db
    .select({ total: sql<number>`count(*)::int` })
    .from(flow)
    .where(lacksPreview);
  return row?.total ?? 0;
}

/**
 * Compute and store the preview of every flow that lacks a usable one,
 * `batchSize` rows at a time. Lists do this on their own for the flows they
 * show; this is for filling the whole table in one go
 * (`src/backfill-flow-previews.ts`). Returns how many rows were looked at and
 * how many previews were stored.
 */
export async function backfillFlowPreviews(batchSize = 50) {
  let scanned = 0;
  let stored = 0;
  let after = "";
  for (;;) {
    const rows = await computePreviews(and(sql`${flow.id} > ${after}`, lacksPreview), batchSize);
    if (rows.length === 0) return { scanned, stored };

    stored += await storePreviews(
      rows.flatMap(({ id, preview, seen }) => (preview ? [{ id, preview, seen }] : [])),
    );
    scanned += rows.length;
    after = rows[rows.length - 1]!.id;
  }
}

// ============================================================================
// Flows
// ============================================================================

/** The one way a flow row comes into being. */
async function insertFlow(
  ownerId: string,
  content: FlowContent & { color?: string; forkedFromId?: string },
) {
  const [created] = await db
    .insert(flow)
    .values({
      id: uid(),
      name: content.name,
      color: content.color,
      ownerId,
      forkedFromId: content.forkedFromId,
      ...writeDocument(content),
      // The row's `updatedAt` defaults to the same `now()`.
      previewAt: sql`now()`,
    })
    .returning({ id: flow.id, name: flow.name });
  return created;
}

/**
 * Create a flow owned by `ownerId`: empty, or holding the given nodes and
 * edges (an import).
 */
export async function createFlow(
  ownerId: string,
  content: FlowContent & { color?: string },
) {
  return insertFlow(ownerId, {
    name: content.name,
    color: content.color,
    nodes: content.nodes,
    edges: content.edges,
  });
}

const PERSON = { id: true, name: true } as const;
const PERSON_WITH_CONTACT = { id: true, name: true, email: true, image: true } as const;

/**
 * Every flow `userId` owns or collaborates on, each with its current outline
 * and the other people on it ("shared with": owner and collaborators, minus
 * the user). The outline is what the overview's thumbnails draw: node ids,
 * positions and sizes, edge ends (`PreviewNode`, `PreviewEdge`), never a
 * node's type or configuration; exporting a flow opens it (`flow.get`). It
 * comes from the row's preview (see `flowContents`): no stored document is
 * read or decoded.
 */
export async function listFlows(userId: string) {
  const withPeople = {
    owner: { columns: PERSON },
    collaborators: { columns: { role: true }, with: { user: { columns: PERSON } } },
  } as const;
  const columns = {
    id: true,
    name: true,
    color: true,
    createdAt: true,
    updatedAt: true,
    preview: true,
    previewAt: true,
  } as const;

  const [owned, collaborations] = await Promise.all([
    db.query.flow.findMany({
      where: eq(flow.ownerId, userId),
      columns,
      with: withPeople,
    }),
    db.query.flowCollaborator.findMany({
      where: eq(flowCollaborator.userId, userId),
      with: { flow: { columns, with: withPeople } },
    }),
  ]);

  const involved = [...owned, ...collaborations.map((collaboration) => collaboration.flow)];
  const [identityOf, contents] = await Promise.all([
    identitiesOf(involved.flatMap((f) => [f.owner.id, ...f.collaborators.map((c) => c.user.id)])),
    flowContents(involved),
  ]);

  const listed = (f: (typeof involved)[number]) => {
    const { preview: _preview, previewAt: _previewAt, owner, collaborators, ...row } = f;
    const people = [
      { ...owner, role: "owner" as const },
      ...collaborators.map((c) => ({ ...c.user, role: c.role })),
    ]
      .filter((person) => person.id !== userId)
      .map((person) => ({ ...person, ...identityOf(person.id) }));
    return { ...row, ...(contents.get(f.id) ?? EMPTY_CONTENTS), people };
  };

  return {
    owned: owned.map(listed),
    collaborated: collaborations.map((collaboration) => ({
      ...listed(collaboration.flow),
      role: collaboration.role,
    })),
  };
}

/**
 * The flows `userId` owns or collaborates on, as the sidebar and the flow
 * switcher show them: id, name and colour. Unlike `listFlows` it carries no
 * nodes or edges, so its cost does not grow with what the flows contain.
 */
export async function listFlowSummaries(userId: string) {
  const summary = { id: flow.id, name: flow.name, color: flow.color };
  const [owned, collaborated] = await Promise.all([
    db.select(summary).from(flow).where(eq(flow.ownerId, userId)),
    db
      .select(summary)
      .from(flowCollaborator)
      .innerJoin(flow, eq(flow.id, flowCollaborator.flowId))
      .where(eq(flowCollaborator.userId, userId)),
  ]);
  return { owned, collaborated };
}

/** The row `openFlow` and `openFlowMeta` start from: what the Flow Access check returned. */
type OpenedRecord = Pick<
  typeof flow.$inferSelect,
  "id" | "name" | "color" | "ownerId" | "createdAt" | "updatedAt" | "publishedAt" | "description"
>;

/**
 * The flow's metadata and everyone on it with their Collab identity, and its
 * stored document when `withDocument`. One round trip's wait: the flow's
 * people (and document) and the Collab identities are read side by side.
 */
async function readOpenedFlow(flowRecord: OpenedRecord, withDocument: boolean) {
  const [stored, settings] = await Promise.all([
    db.query.flow.findFirst({
      where: eq(flow.id, flowRecord.id),
      // Never the document unless asked: it is the whole encoded flow.
      columns: withDocument ? { ydoc: true } : { id: true },
      with: {
        owner: { columns: PERSON_WITH_CONTACT },
        collaborators: {
          columns: { role: true },
          with: { user: { columns: PERSON_WITH_CONTACT } },
        },
      },
    }),
    db
      .select({
        userId: userSettings.userId,
        collabColor: userSettings.collabColor,
        collabIcon: userSettings.collabIcon,
      })
      .from(userSettings)
      .where(
        or(
          eq(userSettings.userId, flowRecord.ownerId),
          inArray(
            userSettings.userId,
            db
              .select({ userId: flowCollaborator.userId })
              .from(flowCollaborator)
              .where(eq(flowCollaborator.flowId, flowRecord.id)),
          ),
        ),
      ),
  ]);
  if (!stored) throw new FlowLibraryNotFound("flow");

  const settingsOf = new Map(settings.map((row) => [row.userId, row]));
  const identityOf = (userId: string) => collabIdentity(settingsOf.get(userId));

  const meta = {
    id: flowRecord.id,
    name: flowRecord.name,
    color: flowRecord.color,
    description: flowRecord.description,
    publishedAt: flowRecord.publishedAt,
    createdAt: flowRecord.createdAt,
    updatedAt: flowRecord.updatedAt,
    owner: { ...stored.owner, ...identityOf(stored.owner.id) },
    collaborators: stored.collaborators.map((c) => ({
      ...c,
      user: { ...c.user, ...identityOf(c.user.id) },
    })),
  };
  const storedYdoc = "ydoc" in stored ? (stored.ydoc as Buffer | null) : null;
  return { meta, storedYdoc };
}

/**
 * One flow as its settings and its share dialog show it: name, colour,
 * published state, and everyone on it with their Collab identity. Reads no
 * document, so its cost does not grow with what the flow contains.
 * `flowRecord` is the row the Flow Access check returned.
 */
export async function openFlowMeta(flowRecord: OpenedRecord) {
  return (await readOpenedFlow(flowRecord, false)).meta;
}

/**
 * One flow for the editor: its metadata (as `openFlowMeta`) and its current
 * document, encoded for the client to initialise from. `flowRecord` is the
 * row the Flow Access check returned; the stored document is read here, since
 * that check does not carry it.
 */
export async function openFlow(flowRecord: OpenedRecord) {
  const { meta, storedYdoc } = await readOpenedFlow(flowRecord, true);
  const ydoc = currentYdoc(flowRecord.id, storedYdoc);
  return { ...meta, ydocBase64: ydoc ? ydoc.toString("base64") : null };
}

/**
 * Change a flow's name or colour. The row owns the name; the document carries
 * a copy (export and sketch filenames read it), so a rename is mirrored into
 * the live room, or the stored document when none is open. Best-effort: the
 * row has committed, so a failed document write does not fail the rename.
 */
export async function updateFlow(flowId: string, changes: { name?: string; color?: string }) {
  const updated = await db
    .update(flow)
    .set({ name: changes.name, color: changes.color, updatedAt: new Date() })
    .where(eq(flow.id, flowId))
    // Not the whole row: that would send both documents back to the client.
    .returning({ id: flow.id, name: flow.name, color: flow.color, updatedAt: flow.updatedAt });
  invalidateCommunityCache();

  if (changes.name !== undefined) {
    await mirrorNameToDocument(flowId, changes.name, (id, meta) => yjsServer.writeMeta(id, meta));
  }

  return updated;
}

/** Delete a flow, and discard its live room rather than let it save back. */
export async function deleteFlow(flowId: string): Promise<void> {
  await db.delete(flow).where(eq(flow.id, flowId));
  invalidateCommunityCache();
  yjsServer.dropRoom(flowId);
}

// ============================================================================
// Community flows
// ============================================================================

const isPublished = isNotNull(flow.publishedAt);

/**
 * What the Community shows (a page of the list, one flow, a maker's profile)
 * is the same for every viewer, so it is computed once and served from memory
 * for `COMMUNITY_CACHE_TTL_MS`. Each entry is a decoded page, so the number
 * of entries is capped; search terms make the key space unbounded.
 *
 * Everything in this module that changes what a card shows (publish,
 * unpublish, rename, recolour, delete, bookmark, fork) empties the cache, so
 * the person who made the change sees it at once. A change made elsewhere
 * (another server instance during a deploy, a maker editing their profile)
 * shows when the entry expires.
 */
const COMMUNITY_CACHE_TTL_MS = 60_000;
const COMMUNITY_CACHE_MAX_ENTRIES = 64;
const communityCache = new TimedCache<unknown>({
  ttlMs: COMMUNITY_CACHE_TTL_MS,
  maxEntries: COMMUNITY_CACHE_MAX_ENTRIES,
});

function cachedCommunity<T>(key: string, load: () => Promise<T>): Promise<T> {
  return communityCache.get(key, load) as Promise<T>;
}

/** Drop every cached Community read: the next one asks the database. */
export function invalidateCommunityCache(): void {
  communityCache.clear();
}

/**
 * Publish (or republish) a flow to the Community: freeze the current document
 * into the public snapshot. Publishing is not an edit, so `updatedAt` stays.
 */
export async function publishFlow(flowId: string, description?: string): Promise<void> {
  // The live room when there is one; otherwise the stored document, copied
  // inside the statement so a save landing meanwhile cannot be missed.
  const live = yjsServer.currentState(flowId);
  await db
    .update(flow)
    .set({
      publishedYdoc: live ? Buffer.from(live) : sql`${flow.ydoc}`,
      publishedAt: new Date(),
      description,
      updatedAt: sql`${flow.updatedAt}`,
    })
    .where(eq(flow.id, flowId));
  invalidateCommunityCache();
}

/** Take a flow out of the Community. Its bookmarks and forks stay. */
export async function unpublishFlow(flowId: string): Promise<void> {
  await db
    .update(flow)
    .set({ publishedYdoc: null, publishedAt: null, updatedAt: sql`${flow.updatedAt}` })
    .where(eq(flow.id, flowId));
  invalidateCommunityCache();
}

const PAGE_SIZE = 24;

/** Offset-based: good enough until the Community needs keyset paging. */
type Cursor = number | null | undefined;

/**
 * Community flows with author and SQL-side bookmark and fork counts, so
 * "popular" can order and paginate in the database.
 */
function communityCards() {
  const bookmarkCounts = db
    .select({
      flowId: flowBookmark.flowId,
      bookmarkCount: sql<number>`count(*)::int`.as("bookmark_count"),
    })
    .from(flowBookmark)
    .groupBy(flowBookmark.flowId)
    .as("bookmark_counts");

  const forkCounts = db
    .select({
      forkedFromId: flow.forkedFromId,
      forkCount: sql<number>`count(*)::int`.as("fork_count"),
    })
    .from(flow)
    .where(isNotNull(flow.forkedFromId))
    .groupBy(flow.forkedFromId)
    .as("fork_counts");

  const query = db
    .select({
      id: flow.id,
      name: flow.name,
      color: flow.color,
      description: flow.description,
      publishedYdoc: flow.publishedYdoc,
      publishedAt: flow.publishedAt,
      ownerId: flow.ownerId,
      authorId: user.id,
      authorName: user.name,
      authorImage: user.image,
      authorCollabColor: userSettings.collabColor,
      authorCollabIcon: userSettings.collabIcon,
      bookmarkCount: sql<number>`coalesce(${bookmarkCounts.bookmarkCount}, 0)`,
      forkCount: sql<number>`coalesce(${forkCounts.forkCount}, 0)`,
    })
    .from(flow)
    .innerJoin(user, eq(flow.ownerId, user.id))
    .leftJoin(userSettings, eq(userSettings.userId, flow.ownerId))
    .leftJoin(bookmarkCounts, eq(bookmarkCounts.flowId, flow.id))
    .leftJoin(forkCounts, eq(forkCounts.forkedFromId, flow.id))
    .$dynamic();

  const byPopularity: SQL[] = [
    desc(sql`coalesce(${bookmarkCounts.bookmarkCount}, 0)`),
    desc(flow.publishedAt),
    desc(flow.id),
  ];

  return { query, byPopularity };
}

type CardRow = Awaited<ReturnType<ReturnType<typeof communityCards>["query"]["execute"]>>[number];

/**
 * A row as the card the Community shows: the snapshot decoded, the author
 * with their Collab identity. Nothing in it depends on who is looking.
 */
function toCard(row: CardRow) {
  const {
    publishedYdoc,
    ownerId: _ownerId,
    authorId,
    authorName,
    authorImage,
    authorCollabColor,
    authorCollabIcon,
    ...card
  } = row;
  return {
    ...card,
    ...readDocument(publishedYdoc),
    author: {
      id: authorId,
      name: authorName,
      image: authorImage,
      ...collabIdentity({ collabColor: authorCollabColor, collabIcon: authorCollabIcon }),
    },
  };
}

/** A Community flow as every viewer sees it. */
export type CommunityCard = ReturnType<typeof toCard>;

/** Run a card query one row past the page to learn whether more exist. */
async function page<
  T extends { limit: (n: number) => { offset: (n: number) => Promise<CardRow[]> } },
>(query: T, cursor: Cursor) {
  const offset = cursor ?? 0;
  const rows = await query.limit(PAGE_SIZE + 1).offset(offset);
  return {
    items: rows.slice(0, PAGE_SIZE).map(toCard),
    nextCursor: rows.length > PAGE_SIZE ? offset + PAGE_SIZE : null,
  };
}

/**
 * A page of Community flows, most bookmarked first (or most recently
 * published), optionally narrowed to names containing `search`.
 */
export async function browseCommunity(options: {
  search?: string;
  sort: "popular" | "recent";
  cursor?: Cursor;
}) {
  // The match ignores case, so the key does too.
  const search = options.search?.toLowerCase() ?? "";
  return cachedCommunity(`list:${options.sort}:${options.cursor ?? 0}:${search}`, () => {
    const { query, byPopularity } = communityCards();
    return page(
      query
        .where(
          and(isPublished, options.search ? ilike(flow.name, `%${options.search}%`) : undefined),
        )
        .orderBy(
          ...(options.sort === "popular" ? byPopularity : [desc(flow.publishedAt), desc(flow.id)]),
        ),
      options.cursor,
    );
  });
}

/** One Community flow, with its full snapshot. */
export async function getCommunityFlow(flowId: string) {
  return cachedCommunity(`get:${flowId}`, async () => {
    const { query } = communityCards();
    const [row] = await query.where(and(eq(flow.id, flowId), isPublished)).limit(1);
    if (!row) throw new FlowLibraryNotFound("flow");
    return toCard(row);
  });
}

/**
 * A maker's public profile: who they are (with the Collab identity they
 * configured), how many flows they have published, and a page of those flows,
 * most bookmarked first.
 */
export async function getCommunityAuthor(authorId: string, cursor: Cursor) {
  return cachedCommunity(`author:${authorId}:${cursor ?? 0}`, async () => {
    const author = await db.query.user.findFirst({
      where: eq(user.id, authorId),
      columns: { id: true, name: true, image: true, createdAt: true },
    });
    if (!author) throw new FlowLibraryNotFound("user");

    const identityOf = await identitiesOf([authorId]);
    const theirs = and(eq(flow.ownerId, authorId), isPublished);

    const { query, byPopularity } = communityCards();
    const { items, nextCursor } = await page(query.where(theirs).orderBy(...byPopularity), cursor);
    const [count] = await db
      .select({ total: sql<number>`count(*)::int` })
      .from(flow)
      .where(theirs);

    return {
      total: count?.total ?? 0,
      author: { ...author, ...identityOf(authorId) },
      items,
      nextCursor,
    };
  });
}

/**
 * The Community flows `userId` bookmarked, most recently saved first. One
 * user's list, so it is read each time rather than cached.
 */
export async function listBookmarkedFlows(userId: string, cursor: Cursor) {
  const { query } = communityCards();
  return page(
    query
      .innerJoin(
        flowBookmark,
        and(eq(flowBookmark.flowId, flow.id), eq(flowBookmark.userId, userId)),
      )
      .where(isPublished)
      .orderBy(desc(flowBookmark.createdAt)),
    cursor,
  );
}

/** What a Community flow is to one viewer. */
export type CommunityViewerFlags = { bookmarked: boolean; isOwn: boolean };

/**
 * For each of `flowIds` that is published: whether `viewerId` bookmarked it
 * and whether it is theirs. The cards themselves carry neither, so they can
 * be shared between viewers; this is the part that cannot. An id that is not
 * a Community flow is left out.
 */
export async function communityViewerFlags(
  flowIds: string[],
  viewerId: string,
): Promise<Record<string, CommunityViewerFlags>> {
  const ids = [...new Set(flowIds)];
  if (ids.length === 0) return {};
  const rows = await db
    .select({ id: flow.id, ownerId: flow.ownerId, bookmarkId: flowBookmark.id })
    .from(flow)
    .leftJoin(
      flowBookmark,
      and(eq(flowBookmark.flowId, flow.id), eq(flowBookmark.userId, viewerId)),
    )
    .where(and(inArray(flow.id, ids), isPublished));
  return Object.fromEntries(
    rows.map((row) => [
      row.id,
      { bookmarked: row.bookmarkId !== null, isOwn: row.ownerId === viewerId },
    ]),
  );
}

/** The published flow `flowId`, as the given columns; throws when there is none. */
async function requireCommunityFlow<
  TColumns extends Partial<Record<keyof typeof flow.$inferSelect, true>>,
>(flowId: string, columns: TColumns) {
  const published = await db.query.flow.findFirst({
    where: and(eq(flow.id, flowId), isPublished),
    columns,
  });
  if (!published) throw new FlowLibraryNotFound("flow");
  return published;
}

/**
 * Bookmark a Community flow, or remove the bookmark `userId` already has.
 * A user holds at most one bookmark per flow. Removing works on a flow that
 * has since been unpublished; adding does not.
 */
export async function toggleBookmark(
  flowId: string,
  userId: string,
): Promise<{ bookmarked: boolean }> {
  const existing = await db.query.flowBookmark.findFirst({
    where: and(eq(flowBookmark.flowId, flowId), eq(flowBookmark.userId, userId)),
  });
  if (existing) {
    await db.delete(flowBookmark).where(eq(flowBookmark.id, existing.id));
    invalidateCommunityCache();
    return { bookmarked: false };
  }

  await requireCommunityFlow(flowId, { id: true });
  await db.insert(flowBookmark).values({ id: uid(), flowId, userId }).onConflictDoNothing();
  invalidateCommunityCache();
  return { bookmarked: true };
}

/**
 * Copy a Community flow into `ownerId`'s own flows: the published snapshot,
 * never the author's live document. The copy records where it came from
 * (`forkedFromId`), which is what the source's fork count counts.
 */
export async function forkCommunityFlow(flowId: string, ownerId: string) {
  const source = await requireCommunityFlow(flowId, {
    id: true,
    name: true,
    color: true,
    publishedYdoc: true,
  });
  const fork = await insertFlow(ownerId, {
    name: `${source.name} (copy)`.slice(0, 100),
    color: source.color,
    forkedFromId: source.id,
    ...readDocument(source.publishedYdoc),
  });
  invalidateCommunityCache();
  return fork;
}
