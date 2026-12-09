// The circuit is built on demand: nothing is built, and no tscircuit worker
// made, until the circuit is wanted. These flows have no component to draw, so
// a build ends without a worker.

import { beforeEach, describe, expect, test } from "bun:test";
import { useCircuitStore } from "./circuit-store";

const store = () => useCircuitStore.getState();

beforeEach(() => {
  useCircuitStore.setState({ wanted: false });
  store().reset();
});

describe("circuit on demand", () => {
  test("a flow that is handed in before the circuit is wanted is not built", async () => {
    await store().buildCircuit([], []);
    expect(store().isPending).toBe(false);
    expect(store().wanted).toBe(false);
  });

  test("wanting the circuit builds the flow that was handed in", async () => {
    await store().buildCircuit([], []);
    store().want();
    expect(store().wanted).toBe(true);
    await Promise.resolve();
    expect(store().isPending).toBe(false);
  });

  test("a circuit that is wanted before a flow is handed in is pending until one is", async () => {
    store().want();
    expect(store().isPending).toBe(true);
    await store().buildCircuit([], []);
    expect(store().isPending).toBe(false);
  });

  test("it stays wanted over a reset, and pending for the next flow", () => {
    store().want();
    store().reset();
    expect(store().wanted).toBe(true);
    expect(store().isPending).toBe(true);
  });
});
