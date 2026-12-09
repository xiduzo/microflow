import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import "fake-indexeddb/auto";
import * as Y from "yjs";
import { createCloudSession, provideHandleSets } from "@/session";
import {
  forgetRememberedUser,
  forgetUserOnDevice,
  rememberSignedInUser,
  rememberedUser,
} from "./remembered-user";

// bun has no `localStorage`: give this file one, and take it away again.
const scope = globalThis as { localStorage?: Storage };
const hadStorage = "localStorage" in scope;
beforeAll(() => {
  provideHandleSets(() => null);
  if (hadStorage) return;
  const items = new Map<string, string>();
  scope.localStorage = {
    getItem: (key: string) => items.get(key) ?? null,
    setItem: (key: string, value: string) => void items.set(key, value),
    removeItem: (key: string) => void items.delete(key),
    clear: () => items.clear(),
    key: () => null,
    length: 0,
  };
});
afterAll(() => {
  provideHandleSets(null);
  if (!hadStorage) delete scope.localStorage;
});

const COPIES_INDEX = "microflow-cloud-flow-copies";
const listedCopiesOf = (userId: string) =>
  Object.values(JSON.parse(localStorage.getItem(COPIES_INDEX) ?? "{}") as Record<string, { userId: string }>)
    .filter((entry) => entry.userId === userId).length;

describe("the user this device remembers", () => {
  test("is the last one the server said is signed in", () => {
    rememberSignedInUser({ id: "u1", name: "Ada" });
    expect(rememberedUser()).toEqual({ id: "u1", name: "Ada" });
    rememberSignedInUser({ id: "u2" });
    expect(rememberedUser()).toEqual({ id: "u2", name: null });
  });

  test("is only forgotten for the user it is", () => {
    rememberSignedInUser({ id: "u1", name: "Ada" });
    forgetRememberedUser("u2");
    expect(rememberedUser()?.id).toBe("u1");
    forgetRememberedUser("u1");
    expect(rememberedUser()).toBeNull();
  });

  test("a sign-out forgets the remembered id along with that user's copies", async () => {
    rememberSignedInUser({ id: "u1", name: "Ada" });
    // A visit that kept a copy of a flow on this device.
    const session = createCloudSession({
      flowId: "flow-a",
      wsUrl: "ws://127.0.0.1:9",
      user: { id: "u1", name: "Ada" },
      role: "editor",
      initialData: Y.encodeStateAsUpdate(new Y.Doc()),
      localCopy: true,
    });
    session.destroy();
    expect(listedCopiesOf("u1")).toBe(1);

    await forgetUserOnDevice("u1");
    expect(rememberedUser()).toBeNull();
    expect(listedCopiesOf("u1")).toBe(0);
  });

  test("unreadable storage remembers nobody", () => {
    localStorage.setItem("microflow-signed-in-user", "{not json");
    expect(rememberedUser()).toBeNull();
  });
});
