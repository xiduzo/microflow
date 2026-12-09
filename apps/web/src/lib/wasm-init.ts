// Shared lazy loader for the wasm-pack modules (runtime / firmata / codegen).
// Each generated glue exposes a default `init`; a surface module makes one
// loader and every entry point awaits it first. Concurrent callers share the
// single in-flight promise, so a module is fetched and compiled only once.

/** Make the lazy once-only initialiser for one wasm module. */
export function lazyWasmInit(
  init: (options: { module_or_path: string }) => Promise<unknown>,
  wasmUrl: string,
): () => Promise<unknown> {
  let initPromise: Promise<unknown> | null = null;
  // A fetch that failed is not kept: the next caller tries again. (A module is
  // warmed ahead of its use, and a warm-up that failed must not fail the use.)
  return () =>
    (initPromise ??= init({ module_or_path: wasmUrl }).catch((error: unknown) => {
      initPromise = null;
      throw error;
    }));
}
