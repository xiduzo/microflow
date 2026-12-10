// Browser counterpart to TauriFlowUpdateSender: instead of an IPC round-trip to
// a native runtime, it drives the in-browser wasm flow runtime via the
// board-controller. Satisfies the same `FlowUpdateSender` seam, so the
// platform-neutral `FlowUpdateDispatcher` is reused wholesale.
//
// Pure transport: the sync is already the core `FlowSync` shape (built once
// by the dispatcher). `brokers` / `providers` are dropped — the browser
// resolves cloud config live from its stores (`CloudDeps` in
// board-controller.ts), so only the sync crosses.
//
// The result is the runtime's own verdict (a rejected flow, a dead engine), so
// the dispatcher's retry policy sees browser failures as it sees desktop ones.

import { pushFlowSync } from "@/board/board-controller";
import type { FlowDispatch, FlowUpdateSender, SendResult } from "./flow-update-sender";

/** What a sync waits on before it reaches the runtime. */
export type WasmSenderDeps = {
  push: (sync: FlowDispatch["sync"]) => SendResult;
  /** Load and install the Function node's JS engine (ADR-0059). */
  ensureFunctionEngine: () => Promise<void>;
};

const defaultDeps: WasmSenderDeps = {
  push: pushFlowSync,
  ensureFunctionEngine: () => import("./function-engine").then((engine) => engine.ensureFunctionEngine()),
};

export class WasmFlowUpdateSender implements FlowUpdateSender {
  constructor(private readonly deps: WasmSenderDeps = defaultDeps) {}

  /** A sync with a Function node waits for the JS engine first: the runtime
   *  calls it synchronously, so it must be installed before the node is
   *  built. The sync is held, not dropped — the runtime keeps running the flow
   *  it has meanwhile — and an engine that fails to load fails the send, for
   *  the dispatcher to retry. */
  async send(dispatch: FlowDispatch): Promise<SendResult> {
    if (dispatch.sync.kind === "snapshot" ? hasFunction(dispatch.sync.flow.nodes) : hasFunction(dispatch.sync.nodes)) {
      try {
        await this.deps.ensureFunctionEngine();
      } catch (error) {
        return { ok: false, error: `the JavaScript engine failed to load: ${String(error)}` };
      }
    }
    return this.deps.push(dispatch.sync);
  }
}

function hasFunction(nodes: { type: string | null }[]): boolean {
  return nodes.some((node) => node.type === "Function");
}
