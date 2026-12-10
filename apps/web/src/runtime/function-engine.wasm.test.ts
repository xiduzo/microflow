// The Function node on the split path the browser takes (ADR-0059): the flow
// runtime wasm, built without a JS engine, runs its Function nodes in the
// engine module (`microflow-js-wasm`) installed into it. The same scenarios
// core's `function::runtime::sim_tests` run in process, against the compiled
// modules, so the two paths cannot part.
//
// Needs the generated modules: `bun run build:wasm:runtime && bun run build:wasm:js`.

import { beforeAll, describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import type { Effects } from "@/lib/bindings/Effects";
import type { FlowUpdate } from "@/lib/bindings/FlowUpdate";
import { FlowRuntime, initSync, installFunctionEngine } from "./generated/microflow_runtime_wasm.js";
import { FunctionScript, initSync as initEngineSync } from "./function-engine/generated/microflow_js_wasm.js";

initSync({
  module: readFileSync(new URL("./generated/microflow_runtime_wasm_bg.wasm", import.meta.url)),
});
initEngineSync({
  module: readFileSync(
    new URL("./function-engine/generated/microflow_js_wasm_bg.wasm", import.meta.url),
  ),
});

const node = (id: string, type: string, data: Record<string, unknown>) => ({
  id,
  type,
  data,
  position: { x: 0, y: 0 },
});

const parse = (json: string): Effects | null => (json === "" ? null : (JSON.parse(json) as Effects));

/** A Function running `code`, with a Constant -3 on its `{{k}}` slot. */
function rig(code: string) {
  const runtime = new FlowRuntime();
  const flow: FlowUpdate = {
    nodes: [node("f", "Function", { code }), node("k", "Constant", { value: -3 })],
    edges: [{ id: "e", source: "k", sourceHandle: "value", target: "f", targetHandle: "k" }],
  };
  const setup = parse(runtime.updateFlow(JSON.stringify(flow), 0));
  const diagnostics = () => setup?.nodeDiagnostics.filter((d) => d.node === "f") ?? [];
  /** What `f` sends on `value` for each of `inputs`, in turn. */
  const sends = (inputs: unknown[]) =>
    inputs.flatMap((input) =>
      (parse(runtime.dispatch("f", "trigger", JSON.stringify(input), 0))?.componentEvents ?? [])
        .filter((e) => e.source === "f" && e.sourceHandle === "value")
        .map((e) => e.value),
    );
  const set = (port: string, value: unknown) => runtime.dispatch("f", port, JSON.stringify(value), 0);
  return { runtime, diagnostics, sends, set };
}

describe("a Function node before the engine is installed", () => {
  test("waits, says so, and runs once the engine is there", () => {
    const { runtime, diagnostics, sends } = rig("return input + {{k}};");
    expect(diagnostics()).toEqual([
      expect.objectContaining({ level: "warning", message: expect.stringContaining("still loading") }),
    ]);
    expect(sends([1])).toEqual([]);
    installFunctionEngine({ script: (code: string) => new FunctionScript(code) });
    // The slot value that came before the engine is kept.
    expect(sends([1])).toEqual([-2]);
    runtime.free();
  });
});

describe("a Function node in the engine module", () => {
  beforeAll(() => installFunctionEngine({ script: (code: string) => new FunctionScript(code) }));

  test("text with a line break or a quote is itself in the code", () => {
    expect(rig("return input.length;").sends(['a\n"b"\\'])).toEqual([6]);
  });

  test("a negative template value reads as a number", () => {
    expect(rig("return input -{{k}};").sends([1])).toEqual([4]);
  });

  test("a comment on the last line does not swallow the call", () => {
    expect(rig("return input + 1; // done").sends([1])).toEqual([2]);
  });

  test("refused code sends nothing and says why", () => {
    const { sends, diagnostics } = rig(
      "if (typeof seen === 'undefined') { seen = 0; } seen += 1; return seen + input;",
    );
    expect(sends([10, 20])).toEqual([]);
    expect(diagnostics()).toEqual([
      expect.objectContaining({ level: "error", message: expect.stringMatching(/^Line 1: `seen` isn't declared/) }),
    ]);
  });

  test("a template slot follows its variable", () => {
    const { sends, set } = rig("return input + {{k}};");
    expect(sends([1])).toEqual([-2]);
    set("k", 10);
    expect(sends([1])).toEqual([11]);
    set("k", "x");
    expect(sends([1])).toEqual(["1x"]);
  });

  test("an error in one trigger does not poison the next", () => {
    const { sends } = rig(
      "if (input === 1) throw new Error('no'); if (input === 2) { while (true) {} } return input * 2;",
    );
    expect(sends([5, 1, 6, 2, 7])).toEqual([10, 12, 14]);
  });

  test("objects and arrays come back as core makes them", () => {
    expect(rig("return [input, 'a', [true]];").sends([1])).toEqual([[1, "a", [true]]]);
    expect(rig("return { a: input };").sends([2])).toEqual(['{"a":2}']);
  });
});
