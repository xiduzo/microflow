// The desktop Runtime Host outlives the flow route. These drive it the way the
// app does — start once, attach the route's document, detach it on navigation —
// over a fake Tauri event bus, with no React, Tauri or store in scope.

import { describe, expect, test } from "bun:test";
import type { ComponentEvent } from "@/lib/bindings/ComponentEvent";
import type { RuntimeCrash } from "@/lib/bindings/RuntimeCrash";
import type { LlmGenerate } from "@/ai/llm-performer";
import type { EdgeLike } from "@/runtime/ingest/edge-index";
import type { RuntimeStatus } from "@/lib/bindings/RuntimeStatus";
import {
  claimHost,
  DesktopRuntimeHost,
  type DesktopRuntimeHostDeps,
  type HostAudio,
  type HostDocument,
  type HostScope,
  type RuntimeEventChannel,
  type RuntimeEventMessage,
  type SubscribeRuntimeEvents,
  subscribeOverChannel,
} from "./desktop-runtime-host";

/** The runtime event channel: `emit` reaches whoever is subscribed right now. */
class FakeBus {
  private readonly handlers = new Set<(message: RuntimeEventMessage) => void>();

  subscribe: SubscribeRuntimeEvents = (onMessage) => {
    this.handlers.add(onMessage);
    return Promise.resolve(() => this.handlers.delete(onMessage));
  };

  emit<E extends RuntimeEventMessage["event"]>(
    event: E,
    payload: Extract<RuntimeEventMessage, { event: E }>["payload"],
  ): void {
    for (const handler of this.handlers) handler({ event, payload } as RuntimeEventMessage);
  }

  subscribers(): number {
    return this.handlers.size;
  }
}

/** A generation the test settles by hand — "the reply arrives later". */
function deferredGenerate() {
  let finish: (text: string) => void = () => {};
  let delta: (text: string) => void = () => {};
  const generate: LlmGenerate = (_provider, _input, _signal, onDelta) => {
    delta = onDelta;
    return new Promise<string>((resolve) => {
      finish = resolve;
    });
  };
  return { generate, finish: (text: string) => finish(text), delta: (text: string) => delta(text) };
}

function doc(edges: EdgeLike[], nodeIds: string[] = []): HostDocument {
  const fake = {
    getEdges: () => edges,
    onEdgesChange: () => () => {},
    getNode: () => undefined,
    getNodes: () => nodeIds.map((id) => ({ id })),
    onNodesChange: () => () => {},
  };
  return fake as unknown as HostDocument;
}

function rig(status: RuntimeStatus = { halted: false, crash: null }) {
  const bus = new FakeBus();
  const invoked: Array<{ command: string; args?: Record<string, unknown> }> = [];
  const ingested: Array<{ event: ComponentEvent; edges: ReadonlyArray<EdgeLike> }> = [];
  const crashes: Array<{ crash: RuntimeCrash; restart: () => Promise<void>; replayed: boolean }> = [];
  const retained: string[][] = [];
  let cleared = 0;
  const llm = deferredGenerate();
  const audio: HostAudio = {
    play: () => {},
    stop: () => {},
    retain: (ids) => retained.push(["a", "b", "c"].filter((id) => ids.has(id))),
    dispose: () => {},
  };
  const deps: DesktopRuntimeHostDeps = {
    subscribe: bus.subscribe,
    invoke: async (command, args) => {
      if (command === "runtime_status") return status;
      invoked.push({ command, args });
    },
    ingest: (event, edges) => ingested.push({ event, edges }),
    applyDiagnostic: () => {},
    clearDiagnostics: () => {
      cleared++;
    },
    resolveLlmProvider: () => ({ baseUrl: "http://llm.test", apiKey: "" }),
    generateLlm: llm.generate,
    createAudio: () => audio,
    dispatchPort: () => {},
    onCrash: (crash, restart, replayed) => crashes.push({ crash, restart, replayed }),
  };
  const host = new DesktopRuntimeHost(deps);
  return { bus, host, deps, invoked, ingested, crashes, retained, cleared: () => cleared, llm };
}

const event = (source: string): ComponentEvent =>
  ({ source, sourceHandle: "value", value: 1, sequence: 1 }) as unknown as ComponentEvent;

const llmRequest = {
  source: "llm",
  kind: "llmGenerate",
  providerId: "p",
  model: "m",
  system: null,
  prompt: "hi",
} as const;

const tick = () => new Promise((resolve) => setTimeout(resolve, 0));

describe("DesktopRuntimeHost", () => {
  test("keeps applying runtime events after the flow route unmounts", () => {
    const { bus, host, ingested } = rig();
    host.start();
    const edges: EdgeLike[] = [{ id: "e", source: "a", sourceHandle: "value", target: "b", targetHandle: "x" }];

    const detach = host.attach(doc(edges));
    bus.emit("component-events", [event("a")]);
    expect(ingested.at(-1)?.edges).toBe(edges);

    detach(); // navigate away: the route's effects clean up
    bus.emit("component-events", [event("a")]);
    expect(ingested).toHaveLength(2);
    expect(ingested.at(-1)?.edges).toEqual([]);
    expect(bus.subscribers()).toBe(1);
  });

  test("a message holding several turns is applied event by event, in order", () => {
    // The actor sends at most one `component-events` message per frame: the
    // array is every event of the turns since the last one, oldest first.
    const { bus, host, ingested } = rig();
    host.start();
    host.attach(doc([]));

    bus.emit("component-events", [event("a"), event("b"), event("a"), event("c")]);

    expect(ingested.map(({ event }) => event.source)).toEqual(["a", "b", "a", "c"]);
  });

  test("every event kind is handled in the order the channel delivers it", () => {
    const diagnostics: string[] = [];
    const order: string[] = [];
    const r = rig();
    const host = new DesktopRuntimeHost({
      ...r.deps,
      ingest: (e) => order.push(`event:${e.source}`),
      applyDiagnostic: (d) => {
        diagnostics.push(d.nodeId);
        order.push(`diagnostic:${d.nodeId}`);
      },
      clearDiagnostics: () => order.push("clear"),
      onCrash: () => order.push("crash"),
    });
    host.start();

    r.bus.emit("component-events", [event("a"), event("b")]);
    r.bus.emit("node-diagnostic", { nodeId: "b", severity: "warning", message: "m" } as never);
    r.bus.emit("component-events", [event("c")]);
    r.bus.emit("runtime-crashed", { fingerprint: "f", op: "dispatch", location: "l", recovered: true, crashes: 1 });

    expect(order).toEqual(["event:a", "event:b", "diagnostic:b", "event:c", "clear", "crash"]);
  });

  test("an LLM reply that arrives after navigation is still delivered", async () => {
    const { bus, host, invoked, llm } = rig();
    host.start();
    const detach = host.attach(doc([]));

    bus.emit("llm-request", llmRequest);
    await tick();
    llm.delta("he");
    detach(); // the user leaves the flow while the model is still writing
    llm.finish("hello");
    await tick();

    expect(invoked.map((call) => [call.args?.handle, call.args?.value])).toEqual([
      ["value", "he"],
      ["thinking", false],
      ["value", "hello"],
      ["done", true],
    ]);
    expect(invoked.every((call) => call.command === "llm_result" && call.args?.source === "llm")).toBe(true);
  });

  test("a request emitted while no flow is open is still performed", async () => {
    const { bus, host, invoked, llm } = rig();
    host.start();
    host.attach(doc([]))(); // visited a flow, then left it

    bus.emit("llm-request", llmRequest);
    await tick();
    llm.finish("ok");
    await tick();
    expect(invoked.at(-1)?.args).toEqual({ source: "llm", handle: "done", value: true });
  });

  test("a later document replaces the earlier one; the earlier detach leaves it alone", () => {
    const { bus, host, ingested, retained } = rig();
    host.start();
    const first = doc([], ["a"]);
    const secondEdges: EdgeLike[] = [{ id: "e2", source: "c", sourceHandle: "value", target: "d", targetHandle: "x" }];
    const detachFirst = host.attach(first);
    host.attach(doc(secondEdges, ["c"]));
    detachFirst(); // the old route unmounts after the new one mounted

    bus.emit("component-events", [event("c")]);
    expect(ingested.at(-1)?.edges).toBe(secondEdges);
    // Music nodes not in the open flow stop.
    expect(retained.at(-1)).toEqual(["c"]);
  });

  test("start is idempotent: one subscription however often it mounts", async () => {
    const { bus, host } = rig();
    host.start();
    host.start();
    expect(bus.subscribers()).toBe(1);
    host.stop();
    await tick(); // the unsubscribe resolves asynchronously
    expect(bus.subscribers()).toBe(0);
  });

  test("a runtime crash clears stale badges, surfaces, and can restart the runtime", async () => {
    const { bus, host, crashes, invoked, cleared } = rig();
    host.start();
    const crash: RuntimeCrash = {
      fingerprint: "0badf00d",
      op: "dispatch",
      location: "microflow-core/src/nodes/x.rs:1",
      recovered: false,
      crashes: 3,
    };

    bus.emit("runtime-crashed", crash);
    expect(cleared()).toBe(1);
    expect(crashes.map((c) => c.crash)).toEqual([crash]);
    expect(crashes[0]!.replayed).toBe(false);

    await crashes[0]!.restart();
    expect(invoked.at(-1)?.command).toBe("runtime_restart");
  });

  test("a halt found on start is shown again, not restarted", async () => {
    // The webview reloaded (or the error was dismissed) while the actor stayed
    // halted: the host asks, and surfaces the halt as a replay.
    const crash: RuntimeCrash = {
      fingerprint: "0badf00d",
      op: "dispatch",
      location: "microflow-core/src/nodes/x.rs:1",
      recovered: false,
      crashes: 3,
    };
    const { host, crashes, invoked } = rig({ halted: true, crash });
    host.start();
    await tick();

    expect(crashes.map((c) => [c.crash, c.replayed])).toEqual([[crash, true]]);
    expect(invoked.map((c) => c.command)).not.toContain("runtime_restart");
  });

  test("a running runtime found on start shows nothing", async () => {
    const { host, crashes } = rig();
    host.start();
    await tick();
    expect(crashes).toEqual([]);
  });

  test("claimHost keeps one host: a re-evaluated module retires the last one", async () => {
    // Two module evaluations (a hot reload) each create a host; the scope is
    // what they share. Every `llm-request` must still run once.
    const first = rig();
    const scope: HostScope = {};
    const edges: EdgeLike[] = [{ id: "e", source: "a", sourceHandle: "value", target: "b", targetHandle: "x" }];
    const one = claimHost(scope, () => first.host);
    one.start();
    one.attach(doc(edges));

    const second = new DesktopRuntimeHost({ ...first.deps });
    const two = claimHost(scope, () => second);
    await tick(); // the retired host's unsubscribe resolves
    expect(two).toBe(second);
    expect(first.bus.subscribers()).toBe(1);

    first.bus.emit("llm-request", llmRequest);
    await tick();
    first.llm.finish("once");
    await tick();
    const done = first.invoked.filter((call) => call.args?.handle === "done");
    expect(done).toHaveLength(1);

    // The running state carried over: started, and the open flow's edges.
    first.bus.emit("component-events", [event("a")]);
    expect(first.ingested.at(-1)?.edges).toBe(edges);
  });
});

/** A stand-in for `@tauri-apps/api/core`'s `Channel`: the test plays Rust. */
function fakeChannel(id: number): RuntimeEventChannel & { send(message: RuntimeEventMessage): void } {
  const channel = {
    id,
    onmessage: (_message: RuntimeEventMessage) => {},
    send: (message: RuntimeEventMessage) => channel.onmessage(message),
  };
  return channel;
}

describe("subscribeOverChannel", () => {
  test("attaches a channel and delivers its messages in order", async () => {
    const calls: Array<{ command: string; args?: Record<string, unknown> }> = [];
    const channel = fakeChannel(7);
    const subscribe = subscribeOverChannel(async (command, args) => {
      calls.push({ command, args });
    }, () => channel);
    const got: string[] = [];

    await subscribe((message) => got.push(message.event));
    channel.send({ event: "component-events", payload: [] });
    channel.send({ event: "llm-request", payload: llmRequest as never });

    expect(calls).toEqual([{ command: "runtime_events_attach", args: { channel } }]);
    expect(got).toEqual(["component-events", "llm-request"]);
  });

  test("the unsubscribe silences the channel at once and detaches it by id", async () => {
    const calls: Array<{ command: string; args?: Record<string, unknown> }> = [];
    const channel = fakeChannel(42);
    const subscribe = subscribeOverChannel(async (command, args) => {
      calls.push({ command, args });
    }, () => channel);
    const got: string[] = [];

    const unsubscribe = await subscribe((message) => got.push(message.event));
    unsubscribe();
    // Rust may still send before the detach lands: nothing reaches the host.
    channel.send({ event: "component-events", payload: [] });

    expect(got).toEqual([]);
    expect(calls.at(-1)).toEqual({ command: "runtime_events_detach", args: { id: 42 } });
  });

  test("a failed attach rejects the subscription", async () => {
    const subscribe = subscribeOverChannel(
      () => Promise.reject(new Error("no actor")),
      () => fakeChannel(1),
    );
    await expect(subscribe(() => {})).rejects.toThrow("no actor");
  });
});
