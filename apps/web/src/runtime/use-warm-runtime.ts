// Warm the wasm a board connection needs, ahead of the connection.
//
// The flow runtime and the Firmata codec are WebAssembly modules that are
// fetched and compiled at their first use, which is the moment a board is
// connected: the user waits on both then. A flow page fetches them while it is
// idle instead, so the connection finds them ready.
//
// Only where they are used: in a browser that can reach a board (Web Serial).
// The desktop app runs the runtime and the board link natively and never loads
// either module. Not on a connection that asked to save data.

import { useEffect } from "react";
import { isDesktop } from "@/platform/platform";

/** How long the page may stay busy before the wasm is fetched all the same. */
const IDLE_TIMEOUT_MS = 5000;
/** The wait where there is no `requestIdleCallback` (Safari). */
const FALLBACK_DELAY_MS = 2000;

/** What is read of `navigator`: Web Serial, and the Network Information API
 *  where the browser has it. */
type WarmNavigator = { serial?: unknown; connection?: { saveData?: boolean } };

/** Whether this page will use the wasm, and may fetch it unasked. */
export function shouldWarmRuntime(
  nav: WarmNavigator = navigator as Navigator & WarmNavigator,
  desktop: boolean = isDesktop(),
): boolean {
  if (desktop) return false;
  if (!("serial" in nav) || nav.serial === undefined) return false;
  return nav.connection?.saveData !== true;
}

/** Run `task` when the page is idle; the returned function cancels it. */
export function whenIdle(task: () => void): () => void {
  if (typeof requestIdleCallback === "function") {
    const handle = requestIdleCallback(task, { timeout: IDLE_TIMEOUT_MS });
    return () => cancelIdleCallback(handle);
  }
  const handle = setTimeout(task, FALLBACK_DELAY_MS);
  return () => clearTimeout(handle);
}

/**
 * Fetch and compile the runtime and Firmata wasm once the page is idle. For
 * the flow routes: a page without a flow connects no board. It never delays a
 * render (an effect, then an idle callback), and a module that is warm already
 * costs nothing. A fetch that fails is left to the connection, which asks
 * again.
 */
export function useWarmRuntime(): void {
  useEffect(() => {
    if (!shouldWarmRuntime()) return;
    return whenIdle(() => {
      void import("./wasm").then((wasm) => wasm.ensureRuntimeReady()).catch(() => {});
      void import("@/board/wasm").then((wasm) => wasm.ensureFirmataReady()).catch(() => {});
    });
  }, []);
}
