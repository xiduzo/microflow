// The Function node's JavaScript engine (boa) is a wasm module of its own
// (`microflow-js-wasm`, ADR-0059): the flow runtime wasm carries none, so a
// flow without a Function node never downloads it.
//
// The runtime calls the engine synchronously (a runtime turn is synchronous),
// so the engine must be loaded and installed before the runtime builds a
// Function node: `WasmFlowUpdateSender` awaits `ensureFunctionEngine()` before
// it hands on a sync that has one. A flow page with a Function node prefetches
// the module at idle (`prefetchFunctionEngine`), so that wait is normally over
// before it starts. The code editor loads only the engine module, for its check.

import init, { FunctionScript } from "./function-engine/generated/microflow_js_wasm.js";
// `?url` asks Vite to emit the wasm as a hashed asset and hand us its URL.
import wasmUrl from "./function-engine/generated/microflow_js_wasm_bg.wasm?url";
import { lazyWasmInit } from "@/lib/wasm-init";

/** Lazily instantiate the engine module exactly once; concurrent callers share it. */
export const ensureEngineModule = lazyWasmInit(init, wasmUrl);

/** Where the engine is, for the Function node to show. */
export type FunctionEngineState = "idle" | "loading" | "ready" | "failed";

let state: FunctionEngineState = "idle";
const listeners = new Set<() => void>();

function setState(next: FunctionEngineState): void {
  if (state === next) return;
  state = next;
  for (const listener of listeners) listener();
}

export function getFunctionEngineState(): FunctionEngineState {
  return state;
}

export function subscribeFunctionEngineState(listener: () => void): () => void {
  listeners.add(listener);
  return () => listeners.delete(listener);
}

/** The engine object the runtime wasm calls into: it makes one module
 *  `FunctionScript` per Function node. */
export const engineForRuntime = {
  script: (code: string) => new FunctionScript(code),
};

let installed: Promise<void> | null = null;

/** Load the engine module and the runtime module, and install the engine in
 *  the runtime. Once only; a load that failed is tried again by the next
 *  caller. */
export function ensureFunctionEngine(): Promise<void> {
  installed ??= (async () => {
    setState("loading");
    const [runtime] = await Promise.all([import("./wasm"), ensureEngineModule()]);
    await runtime.ensureRuntimeReady();
    runtime.installFunctionEngine(engineForRuntime);
    setState("ready");
  })().catch((error: unknown) => {
    installed = null;
    setState("failed");
    throw error;
  });
  return installed;
}
