import { describe, expect, test } from "bun:test";
import * as Y from "yjs";
import { YjsServer, type Connection } from "./yjs-server";
import { MemoryRoomStore } from "./room-store";

/**
 * `prefetch`: a room loaded alongside the caller's access check. It must never
 * reach a socket that was not admitted, and never outlive a refused one.
 */

class CountingStore extends MemoryRoomStore {
  loads = 0;
  private gate: Promise<void> = Promise.resolve();
  private open: () => void = () => {};

  hold(): void {
    this.gate = new Promise((resolve) => {
      this.open = resolve;
    });
  }

  releaseLoads(): void {
    this.open();
  }

  override async load(flowId: string): Promise<Uint8Array | null> {
    this.loads++;
    await this.gate;
    return super.load(flowId);
  }
}

function seeded(): CountingStore {
  const doc = new Y.Doc();
  doc.getMap("meta").set("name", "secret");
  return new CountingStore({ f: Y.encodeStateAsUpdate(doc) });
}

function socket() {
  const sent: Uint8Array[] = [];
  const connection: Connection = { send: (bytes) => sent.push(bytes), close: () => {} };
  return { connection, sent };
}

const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

describe("YjsServer.prefetch", () => {
  test("a refused socket leaves no room in memory", async () => {
    const store = seeded();
    const server = new YjsServer({ store });
    const release = server.prefetch("f");
    await settle();
    expect(server.getRoomCount()).toBe(1);

    release();
    await settle();
    expect(server.getRoomCount()).toBe(0);
    expect(store.saves).toHaveLength(0);
  });

  test("an admitted socket joins the room the prefetch loaded", async () => {
    const store = seeded();
    const server = new YjsServer({ store });
    const release = server.prefetch("f");
    const peer = socket();
    const connection = await server.join("f", peer.connection, "u", true);
    release();
    await settle();

    expect(store.loads).toBe(1);
    expect(server.getConnectionCount("f")).toBe(1);
    expect(peer.sent.length).toBeGreaterThan(0);
    connection.close();
    expect(server.getRoomCount()).toBe(0);
  });

  test("released before the load finished: the room goes once it is in", async () => {
    const store = seeded();
    store.hold();
    const server = new YjsServer({ store });
    const release = server.prefetch("f");
    release();
    expect(server.getRoomCount()).toBe(0);

    store.releaseLoads();
    await settle();
    await settle();
    expect(server.getRoomCount()).toBe(0);
  });

  test("a peer leaving does not tear the room down under a pending join", async () => {
    const store = seeded();
    const server = new YjsServer({ store });
    const first = await server.join("f", socket().connection, "a", true);

    const release = server.prefetch("f");
    first.close();
    expect(server.getRoomCount()).toBe(1);

    const second = await server.join("f", socket().connection, "b", true);
    release();
    expect(store.loads).toBe(1);
    second.close();
    expect(server.getRoomCount()).toBe(0);
  });

  test("holds are counted: the room stays until the last is released", async () => {
    const store = seeded();
    const server = new YjsServer({ store });
    const one = server.prefetch("f");
    const two = server.prefetch("f");
    await settle();
    one();
    one(); // idempotent
    await settle();
    expect(server.getRoomCount()).toBe(1);
    two();
    await settle();
    expect(server.getRoomCount()).toBe(0);
    expect(store.loads).toBe(1);
  });

  test("a failed load is swallowed; join reports it", async () => {
    const server = new YjsServer({
      store: {
        load: async () => {
          throw new Error("db down");
        },
        save: async () => {},
      },
    });
    const release = server.prefetch("f");
    await settle();
    release();
    await settle();
    await expect(server.join("f", socket().connection, "u", true)).rejects.toThrow("db down");
  });
});
