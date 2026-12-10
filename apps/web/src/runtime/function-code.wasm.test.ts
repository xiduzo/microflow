// The Function code check runs in the compiled engine module — the module the
// node's code runs in — so the editor's marker and the node's badge cannot
// disagree.
//
// Needs the generated module: `bun run build:wasm:js`.

import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import { initSync } from "./function-engine/generated/microflow_js_wasm.js";
import { checkFunctionCode } from "./function-code";

initSync({
  module: readFileSync(
    new URL("./function-engine/generated/microflow_js_wasm_bg.wasm", import.meta.url),
  ),
});

describe("wasm checkFunctionCode", () => {
  test("code the node runs has no problem", async () => {
    expect(await checkFunctionCode("return {{count}} * {{gain}};")).toBeNull();
    expect(await checkFunctionCode("const m = new Map(); m.set('a', input); return m.size;")).toBeNull();
  });

  test("refused code says why and where", async () => {
    expect(await checkFunctionCode("const a = 1;\nreturn globalThis;")).toEqual({
      message: expect.stringContaining("`globalThis` isn't available"),
      startLine: 2,
      startColumn: 8,
      endLine: 2,
      endColumn: 18,
    });
  });
});
