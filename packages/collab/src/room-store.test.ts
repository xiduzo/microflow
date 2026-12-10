import { describe, expect, test } from "bun:test";
import * as Y from "yjs";
import { flowPreviewOfDoc, flowPreviewOfState } from "./flow-preview";
import { MemoryRoomStore, unionOfStates } from "./room-store";
import { RoomPersistence } from "./room-persistence";
import { FlowDocument, type FlowNode } from "./schema";

const node = (id: string, x = 0): FlowNode => ({ id, type: "Note", position: { x, y: 0 }, data: {} });
const policy = { debounceMs: 60_000, maxWaitMs: 60_000, retryBaseMs: 60_000, retryMaxMs: 60_000 };

function nodeIds(state: Uint8Array): string[] {
  const document = FlowDocument.decode(state);
  try {
    return document.getNodes().map((n) => n.id).sort();
  } finally {
    document.destroy();
  }
}

async function roomOn(store: MemoryRoomStore, flowId: string) {
  const loaded = await store.load(flowId);
  const document = new FlowDocument();
  if (loaded) Y.applyUpdate(document.doc, loaded);
  const persistence = new RoomPersistence(flowId, document.doc, store, policy, loaded, () => {});
  return { document, persistence };
}

describe("a room's save skips the merge only when nothing else wrote", () => {
  test("the only writer never merges", async () => {
    const start = FlowDocument.createEmpty();
    start.setFlowData([node("a")], []);
    const store = new MemoryRoomStore({ f: start.encode() });

    const { document, persistence } = await roomOn(store, "f");
    for (let i = 0; i < 3; i++) {
      document.updateNodePosition("a", { x: i + 1, y: i + 1 });
      await persistence.flush();
    }
    expect(store.saves.map((s) => s.merged)).toEqual([false, false, false]);
    expect(await store.load("f")).toEqual(Y.encodeStateAsUpdate(document.doc));
    persistence.stop();
    document.destroy();
  });

  test("two rooms on one flow (a deploy overlap) merge and lose nothing", async () => {
    const store = new MemoryRoomStore({ f: FlowDocument.createEmpty().encode() });
    const ours = await roomOn(store, "f");
    const theirs = await roomOn(store, "f");

    ours.document.setFlowData([node("ours")], []);
    theirs.document.setFlowData([node("theirs")], []);
    await theirs.persistence.flush(); // the row is still what both loaded
    await ours.persistence.flush(); // theirs changed it
    theirs.document.updateNodePosition("theirs", { x: 1, y: 1 });
    await theirs.persistence.flush(); // ours changed it

    expect(store.saves.map((s) => s.merged)).toEqual([false, true, true]);
    expect(nodeIds((await store.load("f"))!)).toEqual(["ours", "theirs"]);
    for (const side of [ours, theirs]) {
      side.persistence.stop();
      side.document.destroy();
    }
  });

  test("a rename written with no room loaded makes the room's next save merge", async () => {
    const store = new MemoryRoomStore({ f: FlowDocument.createEmpty().encode() });
    const { document, persistence } = await roomOn(store, "f");

    const rename = FlowDocument.decode((await store.load("f"))!);
    rename.meta.set("name", "Renamed");
    await store.save("f", rename.encode());

    document.setFlowData([node("a")], []);
    await persistence.flush();

    const stored = FlowDocument.decode((await store.load("f"))!);
    expect(stored.getMeta().name).toBe("Renamed");
    expect(stored.getNodes().map((n) => n.id)).toEqual(["a"]);
    expect(store.saves.at(-1)?.merged).toBe(true);
    persistence.stop();
    document.destroy();
  });
});

describe("unionOfStates", () => {
  test("a matching basis takes the incoming state as it is", () => {
    const basis = new Uint8Array([1, 2, 3]);
    const incoming = new Uint8Array([9]);
    expect(unionOfStates(new Uint8Array([1, 2, 3]), incoming, { basis, preview: null })).toEqual({
      state: incoming,
      merged: false,
    });
    // No basis and nothing stored: also nothing to merge.
    expect(unionOfStates(null, incoming, { basis: null, preview: null }).merged).toBe(false);
  });
});

describe("flowPreviewOfDoc", () => {
  test("reads a live doc in place: the same outline as its encoded state, and the doc untouched", () => {
    const document = FlowDocument.createEmpty();
    document.setFlowData(
      [node("a", 1.4), { ...node("b", 2), width: 10.6, height: 20 }],
      [{ id: "e", source: "a", target: "b", sourceHandle: "out", targetHandle: "in" }],
    );
    let updates = 0;
    document.doc.on("update", () => updates++);

    const preview = flowPreviewOfDoc(document.doc);
    expect(preview).toEqual(flowPreviewOfState(document.encode()));
    expect(updates).toBe(0);
    // Still usable: nothing was destroyed or detached from its owner.
    document.updateNodePosition("a", { x: 5, y: 5 });
    expect(document.getNode("a")?.position).toEqual({ x: 5, y: 5 });
    expect(document.canUndo()).toBe(true);
    document.destroy();
  });
});
