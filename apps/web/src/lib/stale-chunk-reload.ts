// A page left open across a deploy runs a build whose lazy chunks (route
// chunks, `mqtt.js`, the LLM SDK) no longer exist on the server: their names
// carry a content hash, and the server answers a missing asset with 404. The
// next navigation then fails to import its chunk. Vite reports every failed
// dynamic import as a `vite:preloadError` event on `window`; this module
// answers it with one reload, which fetches the build that is deployed now.

/** Where the time of the last such reload is kept, for this tab. */
export const CHUNK_RELOAD_KEY = "microflow:chunk-reload-at";

/**
 * How long after such a reload no other one is made. A reload that did not
 * help (the chunk is missing from the new build too) must not become a loop.
 */
export const CHUNK_RELOAD_GUARD_MS = 5 * 60 * 1000;

/** What a decision to reload reads and does. A test passes its own. */
export type ChunkReloadEnv = {
  now(): number;
  /** `sessionStorage`, or `null` where site data is blocked. */
  storage: Pick<Storage, "getItem" | "setItem"> | null;
  /** The browser has a network connection. */
  online(): boolean;
  /** Nothing would be lost: no open flow holds edits that exist only in this page. */
  safeToReload(): boolean;
  reload(): void;
};

/**
 * A lazy chunk could not be imported: reload the page, once, when that can
 * help and costs nothing. Returns whether it did.
 *
 * It does not reload:
 * - offline: the chunk is not stale, it is unreachable, and so is the page;
 * - when a reload was made less than {@link CHUNK_RELOAD_GUARD_MS} ago, or
 *   the time of this one cannot be kept (no `sessionStorage`): no loop;
 * - when an open flow holds edits a reload could lose (`safeToReload`).
 *
 * Without a reload the import error goes on to whoever imported: a route
 * shows the error screen, which offers the reload to the user.
 */
export function reloadForMissingChunk(env: ChunkReloadEnv): boolean {
  if (!env.online() || !env.safeToReload() || !env.storage) return false;
  try {
    const last = Number(env.storage.getItem(CHUNK_RELOAD_KEY));
    const now = env.now();
    if (Number.isFinite(last) && last > 0 && now - last < CHUNK_RELOAD_GUARD_MS) return false;
    env.storage.setItem(CHUNK_RELOAD_KEY, String(now));
  } catch {
    return false;
  }
  env.reload();
  return true;
}

function sessionStorageOf(target: Window): Storage | null {
  try {
    return target.sessionStorage;
  } catch {
    // A SecurityError where site data is blocked.
    return null;
  }
}

/**
 * Answer every failed dynamic import of `target`'s page with
 * {@link reloadForMissingChunk}. When the page reloads, the error is taken
 * (`preventDefault`), so nothing renders an error screen on the way out.
 * Returns the function that stops it.
 */
export function installChunkReload(
  target: Window,
  options: { safeToReload: () => boolean },
): () => void {
  const onPreloadError = (event: Event) => {
    const reloaded = reloadForMissingChunk({
      now: () => Date.now(),
      storage: sessionStorageOf(target),
      online: () => target.navigator.onLine !== false,
      safeToReload: options.safeToReload,
      reload: () => target.location.reload(),
    });
    if (reloaded) event.preventDefault();
  };
  target.addEventListener("vite:preloadError", onPreloadError);
  return () => target.removeEventListener("vite:preloadError", onPreloadError);
}
