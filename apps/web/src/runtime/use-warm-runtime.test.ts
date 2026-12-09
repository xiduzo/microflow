import { describe, expect, test } from "bun:test";
import { shouldWarmRuntime } from "./use-warm-runtime";

describe("shouldWarmRuntime", () => {
  test("a browser with Web Serial warms the wasm", () => {
    expect(shouldWarmRuntime({ serial: {} }, false)).toBe(true);
    expect(shouldWarmRuntime({ serial: {}, connection: { saveData: false } }, false)).toBe(true);
  });

  test("a browser that cannot reach a board does not", () => {
    expect(shouldWarmRuntime({}, false)).toBe(false);
  });

  test("a connection that asked to save data does not", () => {
    expect(shouldWarmRuntime({ serial: {}, connection: { saveData: true } }, false)).toBe(false);
  });

  test("the desktop app, which runs the runtime natively, does not", () => {
    expect(shouldWarmRuntime({ serial: {} }, true)).toBe(false);
  });
});
