import { beforeEach, describe, expect, test } from "bun:test";
import * as Y from "yjs";
import { useTestDb } from "@microflow/db/testing";
import { user } from "@microflow/db/schema/auth";
import { flow } from "@microflow/db/schema/flow";
import { eq } from "drizzle-orm";
import { drizzleRoomStore } from "./drizzle-room-store";
import { flowPreviewOfDoc, flowPreviewOfState } from "./flow-preview";
import { RoomPersistence } from "./room-persistence";
import { FlowDocument, type FlowNode } from "./schema";

/**
 * The production store against the in-process Postgres: what a room's save
 * leaves in the row, when it merges and when it need not.
 */

const db = await useTestDb();

const node = (id: string, x = 0): FlowNode => ({
  id,
  type: "Note",
  position: { x, y: 0 },
  data: {},
});

async function seed(flowId: string, state: Uint8Array | null) {
  await db.insert(user).values({ id: "owner", name: "Owner", email: "owner@example.com" }).onConflictDoNothing();
  await db.insert(flow).values({
    id: flowId,
    name: flowId,
    ownerId: "owner",
    ydoc: state ? Buffer.from(state) : null,
  });
}

async function row(flowId: string) {
  const [stored] = await db
    .select({ ydoc: flow.ydoc, preview: flow.preview, previewAt: flow.previewAt, updatedAt: flow.updatedAt })
    .from(flow)
    .where(eq(flow.id, flowId));
  if (!stored) throw new Error(`no row for ${flowId}`);
  return stored;
}

function nodeIds(state: Uint8Array): string[] {
  const document = FlowDocument.decode(state);
  try {
    return document.getNodes().map((n) => n.id).sort();
  } finally {
    document.destroy();
  }
}

/** A room's doc loaded from `flowId`'s row, with the persistence a room gives it. */
async function room(flowId: string) {
  const loaded = await drizzleRoomStore.load(flowId);
  const document = new FlowDocument();
  if (loaded) Y.applyUpdate(document.doc, loaded);
  const persistence = new RoomPersistence(
    flowId,
    document.doc,
    drizzleRoomStore,
    { debounceMs: 60_000, maxWaitMs: 60_000, retryBaseMs: 60_000, retryMaxMs: 60_000 },
    loaded,
    () => {},
  );
  return { document, persistence };
}

beforeEach(async () => {
  await useTestDb();
});

describe("drizzleRoomStore.save", () => {
  test("a room that is the only writer stores its state as it is, with its live outline", async () => {
    const start = FlowDocument.createEmpty();
    start.setFlowData([node("a")], []);
    await seed("f1", start.encode());

    const { document, persistence } = await room("f1");
    document.setFlowData([node("a", 10), node("b", 20)], []);
    await persistence.flush();

    const stored = await row("f1");
    // Written as encoded: exactly the live doc's state, no merge re-encode.
    expect(Buffer.from(stored.ydoc!).equals(Y.encodeStateAsUpdate(document.doc))).toBe(true);
    expect(stored.preview).toEqual(flowPreviewOfDoc(document.doc));
    expect(stored.preview).toEqual(flowPreviewOfState(stored.ydoc!));
    expect(stored.previewAt?.getTime()).toBe(stored.updatedAt.getTime());

    // And again, now from the basis of the first save.
    document.updateNodePosition("b", { x: 99, y: 1 });
    await persistence.flush();
    const again = await row("f1");
    expect(again.preview).toEqual(flowPreviewOfState(again.ydoc!));
    expect(nodeIds(new Uint8Array(again.ydoc!))).toEqual(["a", "b"]);
    persistence.stop();
    document.destroy();
  });

  test("a save over another writer's state merges, and the preview is of the merge", async () => {
    await seed("f2", FlowDocument.createEmpty().encode());

    const ours = await room("f2");
    const theirs = await room("f2");
    ours.document.setFlowData([node("ours")], []);
    theirs.document.setFlowData([node("theirs")], []);

    await theirs.persistence.flush();
    // Our basis is the row as loaded; theirs changed it, so we must merge.
    await ours.persistence.flush();

    const stored = await row("f2");
    expect(nodeIds(new Uint8Array(stored.ydoc!))).toEqual(["ours", "theirs"]);
    expect(stored.preview).toEqual(flowPreviewOfState(stored.ydoc!));
    expect((stored.preview as { nodes: unknown[] }).nodes).toHaveLength(2);

    // Their next save sees our merge (not their basis) and merges too.
    theirs.document.updateNodePosition("theirs", { x: 5, y: 5 });
    await theirs.persistence.flush();
    const after = await row("f2");
    expect(nodeIds(new Uint8Array(after.ydoc!))).toEqual(["ours", "theirs"]);
    expect(after.preview).toEqual(flowPreviewOfState(after.ydoc!));

    for (const side of [ours, theirs]) {
      side.persistence.stop();
      side.document.destroy();
    }
  });

  test("a save without a hint (a rename with no room) always merges", async () => {
    const start = FlowDocument.createEmpty();
    start.setFlowData([node("a")], []);
    await seed("f3", start.encode());

    const other = FlowDocument.createEmpty();
    other.setFlowData([node("z")], []);
    await drizzleRoomStore.save("f3", other.encode());

    const stored = await row("f3");
    expect(nodeIds(new Uint8Array(stored.ydoc!))).toEqual(["a", "z"]);
    expect(stored.preview).toEqual(flowPreviewOfState(stored.ydoc!));
  });

  test("a hint whose basis is stale is ignored: nothing stored is lost", async () => {
    const start = FlowDocument.createEmpty();
    start.setFlowData([node("a")], []);
    const loaded = start.encode();
    await seed("f4", loaded);

    // Someone else writes after we loaded.
    const other = FlowDocument.decode(loaded);
    other.setFlowData([node("a"), node("other")], []);
    await drizzleRoomStore.save("f4", other.encode());

    const mine = FlowDocument.decode(loaded);
    mine.setFlowData([node("a"), node("mine")], []);
    await drizzleRoomStore.save("f4", mine.encode(), {
      basis: loaded,
      preview: flowPreviewOfDoc(mine.doc),
    });

    const stored = await row("f4");
    expect(nodeIds(new Uint8Array(stored.ydoc!))).toEqual(["a", "mine", "other"]);
    // The preview is of what was stored, not of the hint.
    expect(stored.preview).toEqual(flowPreviewOfState(stored.ydoc!));
  });

  test("a deleted flow's save is a no-op", async () => {
    await drizzleRoomStore.save("missing", FlowDocument.createEmpty().encode(), {
      basis: null,
      preview: null,
    });
    expect(await drizzleRoomStore.load("missing")).toBeNull();
  });
});
