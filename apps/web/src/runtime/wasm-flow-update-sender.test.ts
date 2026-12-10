import { describe, expect, test } from "bun:test";
import type { FlowSync } from "./flow-sync";
import { WasmFlowUpdateSender } from "./wasm-flow-update-sender";

const node = (id: string, type: string) => ({ id, type, data: {}, position: { x: 0, y: 0 } });
const snapshot = (...types: string[]): FlowSync => ({
  kind: "snapshot",
  version: 1,
  flow: { nodes: types.map((type, i) => node(`n${i}`, type)), edges: [] },
});
const dispatch = (sync: FlowSync) => ({ sync, brokers: [], providers: [] });

function sender(load: () => Promise<void> = () => Promise.resolve()) {
  const log: string[] = [];
  const instance = new WasmFlowUpdateSender({
    push: (sync) => {
      log.push(`push ${sync.version}`);
      return { ok: true };
    },
    ensureFunctionEngine: async () => {
      log.push("load");
      await load();
      log.push("loaded");
    },
  });
  return { instance, log };
}

describe("WasmFlowUpdateSender and the Function node's JS engine", () => {
  test("a flow without a Function node never loads the engine", async () => {
    const { instance, log } = sender();
    expect(await instance.send(dispatch(snapshot("Led", "Button")))).toEqual({ ok: true });
    expect(log).toEqual(["push 1"]);
  });

  test("a sync with a Function node reaches the runtime only once the engine is in", async () => {
    const { instance, log } = sender();
    expect(await instance.send(dispatch(snapshot("Led", "Function")))).toEqual({ ok: true });
    expect(log).toEqual(["load", "loaded", "push 1"]);
    const delta: FlowSync = { kind: "delta", base: 1, version: 2, nodes: [node("f", "Function")], edges: [], removedNodes: [], removedEdges: [] };
    await instance.send(dispatch(delta));
    expect(log.slice(3)).toEqual(["load", "loaded", "push 2"]);
  });

  test("an engine that fails to load fails the send, for the dispatcher to retry", async () => {
    const { instance, log } = sender(() => Promise.reject(new Error("offline")));
    const result = await instance.send(dispatch(snapshot("Function")));
    expect(result).toEqual({ ok: false, error: expect.stringContaining("offline") });
    expect(log).toEqual(["load"]);
  });
});
