// Flow sync through the *compiled* wasm runtime (ADR-0005): a delta on the
// held version applies, a delta on another one is answered with `resync` and
// changes nothing — the same core the desktop runs, through the bridge the
// reactor uses.
//
// Needs the generated module: `bun run build:wasm:runtime`.

import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { FlowRuntime, initSync } from "./generated/microflow_runtime_wasm.js";
import { RuntimeBridge, type RuntimeFault } from "./runtime-bridge";
import type { FlowSync } from "./flow-sync";

initSync({
  module: readFileSync(new URL("./generated/microflow_runtime_wasm_bg.wasm", import.meta.url)),
});

const counter = (id: string, step: number) => ({
  id,
  type: "Counter",
  data: { instance: "Counter", step },
  position: { x: 0, y: 0 },
});

const delta = (base: number, nodes: ReturnType<typeof counter>[], removedNodes: string[] = []): FlowSync => ({
  kind: "delta",
  base,
  version: base + 1,
  nodes,
  removedNodes,
  edges: [],
  removedEdges: [],
});

describe("wasm runtime flow sync", () => {
  test("a delta on the held version applies; one on another asks for the whole flow", () => {
    const faults: RuntimeFault[] = [];
    const runtime = new FlowRuntime();
    const bridge = new RuntimeBridge(runtime, (fault) => faults.push(fault));

    const first = bridge.syncFlow(
      { kind: "snapshot", version: 1, flow: { nodes: [counter("a", 1)], edges: [] } },
      0,
    );
    expect(first?.kind).toBe("applied");

    expect(bridge.syncFlow(delta(1, [counter("b", 1)]), 0)?.kind).toBe("applied");

    const stale = bridge.syncFlow(delta(1, [], ["a"]), 0);
    expect(stale?.kind).toBe("resync");
    expect(stale?.kind === "resync" && stale.message).toStartWith("flow version mismatch");

    expect(bridge.syncFlow(delta(2, [], ["a"]), 0)?.kind).toBe("applied");
    expect(faults).toEqual([]);
    runtime.free();
  });
});
