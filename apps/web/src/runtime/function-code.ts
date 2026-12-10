// The Function node's side of its JS engine, which is a wasm module of its own
// loaded only when wanted (ADR-0059; see ./function-engine.ts):
//
// - the code check for the editor — the same check the node runs when it is
//   built (`check_function_code` in core), so the marker under the code and the
//   badge on the node say the same thing;
// - the prefetch a flow with a Function node starts, so the runtime never waits
//   on the engine;
// - where the engine is, for the node to show while it loads.

import { useSyncExternalStore } from "react";
import type { FunctionCodeProblem } from "@/lib/bindings/FunctionCodeProblem";
import { isDesktop } from "@/platform/platform";
import { whenIdle } from "./use-warm-runtime";

export type { FunctionCodeProblem };

/** Why a Function node would refuse `code`, or `null` when it would run it.
 *  Loads the engine module on first use (and only it: not the runtime). */
export async function checkFunctionCode(code: string): Promise<FunctionCodeProblem | null> {
  const engine = await import("./function-engine");
  await engine.ensureEngineModule();
  const { checkFunctionCode: check } = await import("./function-engine/generated/microflow_js_wasm.js");
  const json = check(code);
  return json === "" ? null : (JSON.parse(json) as FunctionCodeProblem);
}

/** Load and install the engine once the page is idle — for a flow page with a
 *  Function node, in the browser, where the flow runtime is wasm. The desktop
 *  runs the engine natively. A load that fails is left to the flow dispatch,
 *  which asks again. Returns the cancel. */
export function prefetchFunctionEngine(): () => void {
  if (isDesktop()) return () => {};
  return whenIdle(() => {
    void import("./function-engine").then((engine) => engine.ensureFunctionEngine()).catch(() => {});
  });
}

export type FunctionEngineState = "idle" | "loading" | "ready" | "failed";

let engineModule: typeof import("./function-engine") | null = null;
const waiting = new Set<() => void>();

function subscribe(listener: () => void): () => void {
  if (engineModule !== null) return engineModule.subscribeFunctionEngineState(listener);
  // Until the engine surface is loaded nothing can change; subscribe once it is.
  waiting.add(listener);
  let unsubscribe: (() => void) | null = null;
  void import("./function-engine").then((engine) => {
    engineModule = engine;
    if (!waiting.delete(listener)) return;
    unsubscribe = engine.subscribeFunctionEngineState(listener);
    listener();
  });
  return () => {
    waiting.delete(listener);
    unsubscribe?.();
  };
}

/** Where the JS engine is: `loading` while a flow with a Function node waits
 *  on it. */
export function useFunctionEngineState(): FunctionEngineState {
  return useSyncExternalStore(subscribe, () => engineModule?.getFunctionEngineState() ?? "idle");
}
