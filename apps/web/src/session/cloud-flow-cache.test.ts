import { afterAll, beforeAll, beforeEach, describe, expect, test } from "bun:test";
import "fake-indexeddb/auto";
import * as Y from "yjs";
import {
  CLOSE_ACCESS_DENIED,
  CLOSE_FLOW_GONE,
  CLOSE_POLICY_VIOLATION,
  FlowDocument,
  type SyncProviderEvents,
} from "@microflow/collab";
import {
  CloudFlowCache,
  cloudFlowCacheName,
  purgeCachedFlow,
  purgeCachedFlowsOf,
} from "./cloud-flow-cache";
import {
  createCloudSession,
  followLocalCopy,
  provideHandleSets,
  sessionContent,
  setCloudSignIn,
  type FlowSession,
  type LocalCopySource,
} from "./flow-session";
import { SessionStatusMachine, initialSessionStatusState } from "./session-status";

// The index of copies lives in `localStorage`, which bun does not have. Give
// this file one, and take it away again so no other test file starts persisting.
const scope = globalThis as { localStorage?: Storage };
const hadStorage = "localStorage" in scope;
beforeAll(() => {
  if (!hadStorage) {
    const items = new Map<string, string>();
    scope.localStorage = {
      getItem: (key: string) => items.get(key) ?? null,
      setItem: (key: string, value: string) => void items.set(key, value),
      removeItem: (key: string) => void items.delete(key),
      clear: () => items.clear(),
      key: () => null,
      length: 0,
    };
  }
  provideHandleSets(() => null);
});
afterAll(() => {
  if (!hadStorage) delete scope.localStorage;
  provideHandleSets(null);
});

/** A fresh flow id per test, so cases cannot leak into each other. */
let counter = 0;
let flowId = "";
beforeEach(() => {
  flowId = `flow-${++counter}`;
});

/** Let IndexedDB take its write turn. */
const settle = () => new Promise((r) => setTimeout(r, 50));

const node = (id: string) => ({ id, type: "Led", position: { x: 0, y: 0 }, data: {} });

/** A server snapshot holding one node. */
function snapshotWith(id: string): Uint8Array {
  const server = FlowDocument.createEmpty();
  server.addNode(node(id));
  const bytes = Y.encodeStateAsUpdate(server.doc);
  server.destroy();
  return bytes;
}

/** A cloud session whose room is never reached: the network never answers. */
function open(userId: string, options: { initialData?: Uint8Array; role?: "editor" } = {}) {
  return createCloudSession({
    flowId,
    wsUrl: "ws://127.0.0.1:9",
    user: { id: userId, name: "Tester" },
    awaitAccess: true,
    localCopy: true,
    ...options,
  });
}

/** Resolves once the session has content, or `false` after `ms`. */
function contentWithin(session: FlowSession, ms: number): Promise<boolean> {
  const store = sessionContent(session);
  if (store.getSnapshot()) return Promise.resolve(true);
  return new Promise((resolve) => {
    const timer = setTimeout(() => resolve(false), ms);
    store.subscribe(() => {
      clearTimeout(timer);
      resolve(true);
    });
  });
}

/** Store a copy of the flow for `userId`, as an earlier visit would have. */
async function visitOnce(userId: string, nodeId = "n1"): Promise<void> {
  const session = open(userId, { initialData: snapshotWith(nodeId), role: "editor" });
  await settle();
  session.destroy();
  await settle();
}

async function hasCopy(userId: string): Promise<boolean> {
  const databases = await indexedDB.databases();
  return databases.some((db) => db.name === cloudFlowCacheName(userId, flowId));
}

describe("opening a cloud flow from the copy on this device", () => {
  test("a repeat open has the flow without waiting for the network", async () => {
    await visitOnce("u1");

    const session = open("u1");
    try {
      // Nothing to show at first: no snapshot was given and no room answered.
      expect(sessionContent(session).getSnapshot()).toBe(false);

      expect(await contentWithin(session, 1000)).toBe(true);
      expect(session.doc.getNodes().map((n) => n.id)).toEqual(["n1"]);
      // The room never answered: this is the copy, and the status says so.
      expect(session.status.getSnapshot().kind).not.toBe("connected");
    } finally {
      session.destroy();
    }
  });

  test("a first open has nothing to show until the network answers", async () => {
    const session = open("u1");
    try {
      expect(await contentWithin(session, 200)).toBe(false);
    } finally {
      session.destroy();
    }
  });

  test("until the server states the access, the copy is read-only and loading it counts as no edit", async () => {
    await visitOnce("u1");

    const session = open("u1");
    try {
      await contentWithin(session, 1000);
      const status = session.status.getSnapshot();
      expect(status.readOnly).toBe(true);
      expect(session.readOnly).toBe(true);
      expect(status.unsyncedChanges).toBe(0);
      // The session's document refuses writes outright.
      session.doc.addNode(node("written-by-viewer"));
      expect(session.doc.getNode("written-by-viewer")).toBeUndefined();
    } finally {
      session.destroy();
    }
  });

  test("the copy is kept per user: another user on this device opens from the network", async () => {
    await visitOnce("u1");

    const other = open("u2");
    try {
      expect(await contentWithin(other, 200)).toBe(false);
      expect(other.doc.getNodes()).toEqual([]);
    } finally {
      other.destroy();
    }
  });
});

describe("purging the copy", () => {
  test("sign-out deletes every copy that user holds, and nobody else's", async () => {
    await visitOnce("u1");
    await visitOnce("u2");
    const first = flowId;
    flowId = `${first}-second`;
    await visitOnce("u1");

    await purgeCachedFlowsOf("u1");

    expect(await hasCopy("u1")).toBe(false);
    flowId = first;
    expect(await hasCopy("u1")).toBe(false);
    expect(await hasCopy("u2")).toBe(true);

    const reopened = open("u1");
    try {
      expect(await contentWithin(reopened, 200)).toBe(false);
    } finally {
      reopened.destroy();
    }
  });

  test("sign-out with the flow open deletes the copy under the open session", async () => {
    await visitOnce("u1");
    const session = open("u1");
    try {
      await contentWithin(session, 1000);
      await purgeCachedFlowsOf("u1");
      expect(await hasCopy("u1")).toBe(false);

      // And the session keeps none from here on.
      await settle();
      expect(await hasCopy("u1")).toBe(false);
    } finally {
      session.destroy();
    }
  });

  test("deleting a flow deletes every user's copy of it; a refusal deletes that user's", async () => {
    await visitOnce("u1");
    await visitOnce("u2");

    await purgeCachedFlow(flowId, "u1");
    expect(await hasCopy("u1")).toBe(false);
    expect(await hasCopy("u2")).toBe(true);

    await purgeCachedFlow(flowId);
    expect(await hasCopy("u2")).toBe(false);
  });
});

/** A room connection the test speaks for. */
function fakeRoom() {
  const listeners = new Map<string, Set<(...args: never[]) => void>>();
  const source: LocalCopySource & {
    access: "read" | "write" | null;
    isSynced: boolean;
    emit<K extends "accessDenied" | "access" | "ack">(
      event: K,
      ...args: Parameters<SyncProviderEvents[K]>
    ): void;
  } = {
    access: null,
    isSynced: false,
    on(event, callback) {
      const set = listeners.get(event) ?? new Set();
      listeners.set(event, set);
      set.add(callback as (...args: never[]) => void);
      return () => set.delete(callback as (...args: never[]) => void);
    },
    emit(event, ...args) {
      for (const listener of listeners.get(event) ?? []) {
        (listener as (...a: unknown[]) => void)(...args);
      }
    },
  };
  return source;
}

describe("a purge in another tab", () => {
  const INDEX_KEY = "microflow-cloud-flow-copies";
  /** What another tab's purge leaves behind: the index without the entry, and a `storage` event here. */
  function purgedElsewhere(name: string): void {
    const index = JSON.parse(scope.localStorage!.getItem(INDEX_KEY) ?? "{}") as Record<string, unknown>;
    delete index[name];
    scope.localStorage!.setItem(INDEX_KEY, JSON.stringify(index));
    const event = new Event("storage") as Event & { key?: string };
    event.key = INDEX_KEY;
    globalThis.dispatchEvent(event);
  }
  const listed = (name: string) =>
    name in (JSON.parse(scope.localStorage!.getItem(INDEX_KEY) ?? "{}") as Record<string, unknown>);

  test("makes this tab let go of its copy: the next edit does not list it again", async () => {
    const name = cloudFlowCacheName("u1", flowId);
    const doc = FlowDocument.createEmpty();
    const cache = new CloudFlowCache(doc.doc, "u1", flowId);
    await cache.whenRestored;
    expect(listed(name)).toBe(true);

    purgedElsewhere(name);
    doc.addNode(node("after"));
    cache.setUnsynced(true);
    await settle();
    expect(listed(name)).toBe(false);

    // The other tab's delete of the database is not held up by this tab.
    const blocked = await new Promise<boolean>((resolve) => {
      const request = indexedDB.deleteDatabase(name);
      request.onsuccess = () => resolve(false);
      request.onblocked = () => resolve(true);
    });
    expect(blocked).toBe(false);
    expect(await hasCopy("u1")).toBe(false);
    doc.destroy();
  });

  test("leaves a copy that is still listed alone", async () => {
    const name = cloudFlowCacheName("u1", flowId);
    const doc = FlowDocument.createEmpty();
    const cache = new CloudFlowCache(doc.doc, "u1", flowId);
    await cache.whenRestored;

    purgedElsewhere(cloudFlowCacheName("u2", "another-flow"));
    cache.setUnsynced(true);
    expect(listed(name)).toBe(true);
    doc.addNode(node("kept"));
    await settle();
    expect(await hasCopy("u1")).toBe(true);

    cache.destroy();
    doc.destroy();
  });
});

describe("the server stays the authority over the copy", () => {
  async function following(userId: string, readOnly = true) {
    const doc = new Y.Doc();
    const cache = new CloudFlowCache(doc, userId, flowId);
    const room = fakeRoom();
    const status = new SessionStatusMachine(initialSessionStatusState({ readOnly }));
    let content = false;
    const stop = followLocalCopy(cache, room, status, () => (content = true));
    await cache.whenRestored;
    return { doc, cache, room, status, stop, hasContent: () => content };
  }

  for (const [name, code] of [
    ["access revoked", CLOSE_ACCESS_DENIED],
    ["flow deleted", CLOSE_FLOW_GONE],
  ] as const) {
    test(`a terminal close (${name}) deletes the copy`, async () => {
      await visitOnce("u1");
      const { room, stop, cache } = await following("u1");

      room.emit("accessDenied", name, code);
      await settle();

      expect(await hasCopy("u1")).toBe(false);
      stop();
      cache.destroy();
    });
  }

  test("an expired sign-in is not a refusal: the copy stays", async () => {
    await visitOnce("u1");
    const { room, stop, cache } = await following("u1");

    room.emit("accessDenied", "Unauthorized", CLOSE_POLICY_VIOLATION);
    await settle();

    expect(await hasCopy("u1")).toBe(true);
    stop();
    cache.destroy();
  });

  test("a viewer keeps a copy: read access alone deletes nothing", async () => {
    await visitOnce("u1");
    const { room, stop, cache, hasContent } = await following("u1");

    room.access = "read";
    room.emit("access", "read");
    await settle();

    expect(hasContent()).toBe(true);
    expect(await hasCopy("u1")).toBe(true);
    stop();
    cache.destroy();
  });

  test("edits the room never confirmed are dropped with the copy when the room grants read access only", async () => {
    await visitOnce("u1");
    // An earlier session edited offline and was closed before the room took it.
    const earlier = await following("u1", false);
    earlier.cache.setUnsynced(true);
    earlier.stop();
    earlier.cache.destroy();
    await settle();

    const { room, status, stop, cache } = await following("u1");
    // They are counted, so the status does not claim everything is synced.
    expect(status.getSnapshot().unsyncedChanges).toBe(1);

    room.access = "read";
    room.emit("access", "read");
    await settle();

    expect(await hasCopy("u1")).toBe(false);
    stop();
    cache.destroy();
  });

  test("a writer's unconfirmed edits stay in the copy until the room has stored them", async () => {
    await visitOnce("u1");
    const { room, status, stop, cache } = await following("u1", false);
    cache.setUnsynced(true);

    // The ack a room sends on join confirms nothing of ours.
    room.emit("ack", 1);
    expect(cache.hasUnsynced).toBe(true);

    room.access = "write";
    room.isSynced = true;
    status.dispatch({ type: "transport", state: "synced" });
    room.emit("ack", 2);
    expect(cache.hasUnsynced).toBe(false);
    expect(await hasCopy("u1")).toBe(true);
    stop();
    cache.destroy();
  });
});

describe("a cold load, before the server confirms who is signed in", () => {
  /** A socket that never opens, counting how many the session tried. */
  class CountingSocket {
    static opened = 0;
    readonly CONNECTING = 0;
    readonly OPEN = 1;
    readonly CLOSING = 2;
    readonly CLOSED = 3;
    readyState = 0;
    binaryType = "arraybuffer";
    onopen: (() => void) | null = null;
    onmessage: ((event: unknown) => void) | null = null;
    onclose: ((event?: unknown) => void) | null = null;
    onerror: ((event?: unknown) => void) | null = null;
    constructor() {
      CountingSocket.opened++;
    }
    send(): void {}
    close(): void {
      this.readyState = 3;
    }
  }
  const realWebSocket = globalThis.WebSocket;
  beforeEach(() => {
    CountingSocket.opened = 0;
    (globalThis as { WebSocket: unknown }).WebSocket = CountingSocket;
  });
  afterAll(() => {
    (globalThis as { WebSocket: unknown }).WebSocket = realWebSocket;
  });

  /** The session a cold load opens for the user this device remembers. */
  function openRemembered(userId: string): FlowSession {
    return createCloudSession({
      flowId,
      wsUrl: "ws://127.0.0.1:9",
      user: { id: userId, name: "Tester" },
      awaitAccess: true,
      localCopy: true,
      awaitSignIn: true,
    });
  }

  test("draws the remembered user's copy at once, read-only, and joins no room", async () => {
    await visitOnce("u1");
    CountingSocket.opened = 0;

    const session = openRemembered("u1");
    try {
      expect(await contentWithin(session, 1000)).toBe(true);
      expect(session.doc.getNodes().map((n) => n.id)).toEqual(["n1"]);
      expect(session.status.getSnapshot()).toMatchObject({ kind: "checking-sign-in", readOnly: true });
      session.doc.addNode(node("written-before-sign-in"));
      expect(session.doc.getNode("written-before-sign-in")).toBeUndefined();
      // The browser's sign-in may be someone else's: no socket carries it yet.
      expect(CountingSocket.opened).toBe(0);

      // The server confirms the user: the room is joined, and access is the
      // server's to state as on any open.
      setCloudSignIn(session, "confirmed");
      expect(CountingSocket.opened).toBe(1);
      expect(session.status.getSnapshot()).toMatchObject({ kind: "connecting", readOnly: true });
    } finally {
      session.destroy();
    }
  });

  test("offline, the copy stays on screen read-only, its unsynced edits counted and kept", async () => {
    // An earlier visit left an edit the room never received.
    const earlier = open("u1", { initialData: snapshotWith("n1"), role: "editor" });
    await settle();
    earlier.doc.addNode(node("made-offline"));
    await settle();
    earlier.destroy();
    await settle();
    CountingSocket.opened = 0;

    const session = openRemembered("u1");
    try {
      expect(await contentWithin(session, 1000)).toBe(true);
      setCloudSignIn(session, "unreachable");
      await settle();
      expect(session.status.getSnapshot()).toMatchObject({
        kind: "offline-copy",
        readOnly: true,
        unsyncedChanges: 1,
      });
      expect(session.doc.getNode("made-offline")).toBeDefined();
      expect(CountingSocket.opened).toBe(0);
    } finally {
      session.destroy();
    }
    await settle();
    expect(await hasCopy("u1")).toBe(true);
  });

  test("once confirmed, a later check result changes nothing", async () => {
    const session = openRemembered("u1");
    try {
      setCloudSignIn(session, "confirmed");
      setCloudSignIn(session, "unreachable");
      expect(session.status.getSnapshot().kind).not.toBe("offline-copy");
      expect(CountingSocket.opened).toBe(1);
    } finally {
      session.destroy();
    }
  });
});
