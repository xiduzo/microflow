// The stand-in client of a link whose `mqtt.js` is still being fetched
// (`opening` in `mqtt-client.ts`), with a `load` the test settles by hand.

import { describe, expect, test } from "bun:test";
import { FakeTimers } from "@/lib/fake-timers";
import { LOAD_RETRY_MS, opening, type MqttClientLike } from "./mqtt-client";
import type { Mqtt } from "./mqtt-loader";

/** The module `load` gives. `open` is a stub here, so it is never looked into. */
const MODULE = {} as Mqtt;

/** A `load` whose every call waits for the test to settle it. */
function manualLoad() {
  const calls: Array<{ resolve: (mqtt: Mqtt) => void; reject: (error: unknown) => void }> = [];
  const load = () =>
    new Promise<Mqtt>((resolve, reject) => {
      calls.push({ resolve, reject });
    });
  return { load, calls };
}

/** A real client that records what it is told, in order. */
function recordingClient() {
  const told: string[] = [];
  const client: MqttClientLike = {
    connected: true,
    subscriptionIds: true,
    on: (event: string) => void told.push(`on ${event}`),
    subscribe: (topic) => void told.push(`subscribe ${topic}`),
    unsubscribe: (topic) => void told.push(`unsubscribe ${topic}`),
    publish: (topic, message) => void told.push(`publish ${topic} ${message}`),
    end: (force, done) => {
      told.push(`end ${force === true}`);
      done?.();
    },
  };
  return { client, told };
}

/** Let the promise reactions of a settled `load` run. */
const settled = () => new Promise<void>((resolve) => setTimeout(resolve, 0));

describe("a client whose mqtt.js is still being fetched", () => {
  test("a fetch that fails is tried again until it works, and the client then opens", async () => {
    const { load, calls } = manualLoad();
    const { client: real, told } = recordingClient();
    const timers = new FakeTimers();
    let opened = 0;
    const client = opening(load, () => (opened++, real), timers);
    const errors: unknown[] = [];
    client.on("error", (error) => errors.push(error));
    client.subscribe("a/b", 1, () => {});

    calls[0]!.reject(new Error("chunk gone"));
    await settled();
    expect(errors).toHaveLength(1);
    expect(client.connected).toBe(false);
    // Not before the pause is over.
    timers.advance(LOAD_RETRY_MS - 1);
    expect(calls).toHaveLength(1);
    timers.advance(1);
    expect(calls).toHaveLength(2);

    calls[1]!.reject(new Error("chunk gone"));
    await settled();
    timers.advance(LOAD_RETRY_MS);
    expect(calls).toHaveLength(3);

    calls[2]!.resolve(MODULE);
    await settled();
    expect(opened).toBe(1);
    expect(client.connected).toBe(true);
    expect(told).toEqual(["on error", "subscribe a/b"]);
    expect(timers.waiting).toBe(0);
  });

  test("ended while the fetch is being retried, it stops asking", async () => {
    const { load, calls } = manualLoad();
    const timers = new FakeTimers();
    let opened = 0;
    const client = opening(load, () => (opened++, recordingClient().client), timers);
    calls[0]!.reject(new Error("chunk gone"));
    await settled();
    expect(timers.waiting).toBe(1);

    client.end(true);
    expect(timers.waiting).toBe(0);
    timers.advance(LOAD_RETRY_MS * 3);
    expect(calls).toHaveLength(1);
    expect(opened).toBe(0);
  });

  test("ended before the module is there, it opens nothing", async () => {
    const { load, calls } = manualLoad();
    let opened = 0;
    const client = opening(load, () => (opened++, recordingClient().client), new FakeTimers());
    client.subscribe("a/b", 1, () => {});
    let done = 0;
    client.end(false, () => done++);

    calls[0]!.resolve(MODULE);
    await settled();
    expect(opened).toBe(0);
    expect(done).toBe(1);
    expect(client.connected).toBe(false);
  });

  test("what it was told is told to the real client once, in order", async () => {
    const { load, calls } = manualLoad();
    const { client: real, told } = recordingClient();
    const client = opening(load, () => real, new FakeTimers());
    client.on("connect", () => {});
    client.subscribe("first", 1, () => {});
    client.publish("will/topic", "goodbye", { retain: true });
    client.subscribe("second", 2, () => {});
    client.unsubscribe("first");
    client.publish("state", "on", { retain: false });

    calls[0]!.resolve(MODULE);
    await settled();
    const replayed = [
      "on connect",
      "subscribe first",
      "publish will/topic goodbye",
      "subscribe second",
      "unsubscribe first",
      "publish state on",
    ];
    expect(told).toEqual(replayed);

    // From here on it is the real client, told at once and nothing twice.
    client.publish("state", "off", { retain: false });
    expect(told).toEqual([...replayed, "publish state off"]);
  });

  test("published on and then ended, it opens, sends the publish, and ends", async () => {
    const { load, calls } = manualLoad();
    const { client: real, told } = recordingClient();
    let opened = 0;
    const client = opening(load, () => (opened++, real), new FakeTimers());
    client.publish("state", "on", { retain: false });
    let done = 0;
    client.end(false, () => done++);
    expect(done).toBe(0);

    calls[0]!.resolve(MODULE);
    await settled();
    expect(opened).toBe(1);
    expect(told).toEqual(["publish state on", "end false"]);
    expect(done).toBe(1);
  });

  test("published on and then cut, it opens nothing", async () => {
    const { load, calls } = manualLoad();
    let opened = 0;
    const client = opening(load, () => (opened++, recordingClient().client), new FakeTimers());
    client.publish("state", "on", { retain: false });
    client.end(true);

    calls[0]!.resolve(MODULE);
    await settled();
    expect(opened).toBe(0);
  });
});
