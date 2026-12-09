import { describe, expect, test } from "bun:test";
import {
  CHUNK_RELOAD_GUARD_MS,
  CHUNK_RELOAD_KEY,
  installChunkReload,
  reloadForMissingChunk,
  type ChunkReloadEnv,
} from "./stale-chunk-reload";

function memoryStorage(initial: Record<string, string> = {}) {
  const items = new Map(Object.entries(initial));
  return {
    getItem: (key: string) => items.get(key) ?? null,
    setItem: (key: string, value: string) => void items.set(key, value),
  };
}

function env(overrides: Partial<ChunkReloadEnv> = {}) {
  let reloads = 0;
  const value: ChunkReloadEnv = {
    now: () => 1_000_000,
    storage: memoryStorage(),
    online: () => true,
    safeToReload: () => true,
    reload: () => void reloads++,
    ...overrides,
  };
  return { value, reloads: () => reloads };
}

describe("a lazy chunk that cannot be imported", () => {
  test("reloads the page and notes when", () => {
    const storage = memoryStorage();
    const { value, reloads } = env({ storage });
    expect(reloadForMissingChunk(value)).toBe(true);
    expect(reloads()).toBe(1);
    expect(storage.getItem(CHUNK_RELOAD_KEY)).toBe("1000000");
  });

  test("does not reload again right after a reload: no loop", () => {
    const storage = memoryStorage({ [CHUNK_RELOAD_KEY]: String(1_000_000 - CHUNK_RELOAD_GUARD_MS + 1) });
    const { value, reloads } = env({ storage });
    expect(reloadForMissingChunk(value)).toBe(false);
    expect(reloads()).toBe(0);
  });

  test("reloads again once the guard time has passed", () => {
    const storage = memoryStorage({ [CHUNK_RELOAD_KEY]: String(1_000_000 - CHUNK_RELOAD_GUARD_MS) });
    const { value, reloads } = env({ storage });
    expect(reloadForMissingChunk(value)).toBe(true);
    expect(reloads()).toBe(1);
  });

  test("does not reload while an open flow holds unsaved edits", () => {
    const storage = memoryStorage();
    const { value, reloads } = env({ storage, safeToReload: () => false });
    expect(reloadForMissingChunk(value)).toBe(false);
    expect(reloads()).toBe(0);
    // Nothing noted: the reload the user then asks for is not held against a later one.
    expect(storage.getItem(CHUNK_RELOAD_KEY)).toBeNull();
  });

  test("does not reload offline", () => {
    const { value, reloads } = env({ online: () => false });
    expect(reloadForMissingChunk(value)).toBe(false);
    expect(reloads()).toBe(0);
  });

  test("does not reload where the time of the reload cannot be kept", () => {
    const blocked = env({ storage: null });
    expect(reloadForMissingChunk(blocked.value)).toBe(false);
    const throwing = env({
      storage: {
        getItem: () => null,
        setItem: () => {
          throw new Error("QuotaExceededError");
        },
      },
    });
    expect(reloadForMissingChunk(throwing.value)).toBe(false);
    expect(blocked.reloads() + throwing.reloads()).toBe(0);
  });
});

describe("installChunkReload", () => {
  function fakeWindow(online = true) {
    const target = new EventTarget() as EventTarget & Record<string, unknown>;
    let reloads = 0;
    target.sessionStorage = memoryStorage();
    target.navigator = { onLine: online };
    target.location = { reload: () => void reloads++ };
    return { target: target as unknown as Window, reloads: () => reloads };
  }
  const preloadError = () => new Event("vite:preloadError", { cancelable: true });

  test("takes the error when it reloads, and leaves the next one to the error screen", () => {
    const { target, reloads } = fakeWindow();
    installChunkReload(target, { safeToReload: () => true });

    const first = preloadError();
    target.dispatchEvent(first);
    expect(reloads()).toBe(1);
    expect(first.defaultPrevented).toBe(true);

    // Vite throws the import error on when the event is not taken.
    const second = preloadError();
    target.dispatchEvent(second);
    expect(reloads()).toBe(1);
    expect(second.defaultPrevented).toBe(false);
  });

  test("leaves the error to the error screen while edits are unsaved", () => {
    const { target, reloads } = fakeWindow();
    installChunkReload(target, { safeToReload: () => false });
    const event = preloadError();
    target.dispatchEvent(event);
    expect(reloads()).toBe(0);
    expect(event.defaultPrevented).toBe(false);
  });

  test("stops when uninstalled", () => {
    const { target, reloads } = fakeWindow();
    installChunkReload(target, { safeToReload: () => true })();
    target.dispatchEvent(preloadError());
    expect(reloads()).toBe(0);
  });
});
