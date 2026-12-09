import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { MAX_SIGNALS_PER_EDGE, SIGNAL_DURATION, signalStore } from "./signal";

const realNow = Date.now;
let now = 0;

beforeEach(() => {
  // Another test file may have left real-clock signals on "e1"; they would sit
  // "in the future" of this fake clock and block every new one.
  signalStore.clearSignals();
  now = 1_000_000;
  Date.now = () => now;
});

afterEach(() => {
  // Also stops the clock the signals armed.
  signalStore.clearSignals();
  Date.now = realNow;
});

const startTimes = (edgeId: string) =>
  signalStore.get(edgeId).signals.map((signal) => signal.startTime - 1_000_000);

describe("signals per edge", () => {
  test("a 60 Hz source puts at most MAX_SIGNALS_PER_EDGE dots on an edge", () => {
    // One signal a frame for the lifetime of a dot.
    for (; now < 1_000_000 + SIGNAL_DURATION; now += 1000 / 60) signalStore.addSignal("e1");

    expect(signalStore.get("e1").signals.length).toBe(MAX_SIGNALS_PER_EDGE);
  });

  test("the dots it keeps are evenly spaced, not bunched", () => {
    for (let ms = 0; ms < SIGNAL_DURATION; ms += 1) {
      now = 1_000_000 + ms;
      signalStore.addSignal("e1");
    }

    // Each kept dot is a third of the edge behind the one before, so every
    // one of them travels the whole edge.
    expect(startTimes("e1")).toEqual([0, 50, 100]);
  });

  test("signals in the same millisecond draw one dot", () => {
    signalStore.addSignal("e1");
    signalStore.addSignal("e1");
    signalStore.addSignal("e1");

    expect(signalStore.get("e1").signals.length).toBe(1);
  });

  test("a slow source loses nothing, and edges do not limit each other", () => {
    signalStore.addSignal("e1");
    signalStore.addSignal("e2");
    now += SIGNAL_DURATION / MAX_SIGNALS_PER_EDGE;
    signalStore.addSignal("e1");

    expect(startTimes("e1")).toEqual([0, 50]);
    expect(startTimes("e2")).toEqual([0]);
  });
});
