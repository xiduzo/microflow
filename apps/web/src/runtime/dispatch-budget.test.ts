/**
 * Dispatch-budget tests: how much work a canvas edit costs on its way into the
 * runtime, counted rather than timed.
 *
 * `FlowUpdateDispatcher` is the canvas's only channel into the flow engine —
 * every edit funnels through it and comes out as one `FlowSync` crossing into
 * Rust (Tauri IPC on the desktop, a wasm call in the browser). Two budgets
 * matter, and both are exact integers:
 *
 * 1. **Crossings.** How many times an edit actually reaches the runtime. A node
 *    the user merely dragged must not, or every drag tears down and rebuilds the
 *    flow's MQTT and Figma subscriptions.
 * 2. **Serialisations.** How much work is spent deciding what to cross. Only
 *    the nodes an edit touched are serialised (to compare against what the
 *    runtime was sent), so the count must not grow with the flow.
 *
 * Counting `JSON.stringify` calls is a crude instrument, but it is a *stable*
 * one: it does not care how fast the machine is, and it fails loudly if someone
 * reintroduces a serialisation of the whole flow.
 */

import { afterEach, beforeEach, describe, expect, test } from "bun:test";
import { FlowDocument, type FlowNode } from "@microflow/collab";
import {
  FlowUpdateDispatcher,
  ManualDispatchScheduler,
  type HostSnapshot,
  type NodeAdapterRegistry,
} from "./flow-update-dispatcher";
import { RecordingFlowUpdateSender } from "./flow-update-sender";
import type { FlowSession } from "@/session";

const EMPTY_REGISTRY: NodeAdapterRegistry = {};

const mkNode = (id: string, overrides: Partial<FlowNode> = {}): FlowNode => ({
  id,
  type: "Led",
  position: { x: 0, y: 0 },
  data: { instance: "Led", pin: 13 },
  ...overrides,
});

const emptySnapshot = (): HostSnapshot => ({
  brokers: [],
  providers: [],
  figma: { uniqueId: null },
});

function makeSession(doc: FlowDocument): FlowSession {
  return {
    flowId: "test",
    mode: "local",
    readOnly: false,
    doc,
    sync: { kind: "local", destroy: () => {} },
    destroy: () => {},
  } as FlowSession;
}

// ---------------------------------------------------------------------------
// JSON.stringify counter
// ---------------------------------------------------------------------------

const realStringify = JSON.stringify;
let stringifyCalls = 0;

beforeEach(() => {
  stringifyCalls = 0;
  JSON.stringify = ((...args: Parameters<typeof realStringify>) => {
    stringifyCalls += 1;
    return realStringify(...args);
  }) as typeof JSON.stringify;
});

afterEach(() => {
  JSON.stringify = realStringify;
});

/** A dispatcher wired to a manual scheduler, so a "frame" is `flush()`. */
async function setup(nodeCount = 25) {
  const doc = FlowDocument.createEmpty();
  for (let i = 0; i < nodeCount; i++) doc.addNode(mkNode(`n${i}`));

  const sender = new RecordingFlowUpdateSender();
  const scheduler = new ManualDispatchScheduler();
  const dispatcher = new FlowUpdateDispatcher(
    makeSession(doc),
    emptySnapshot,
    sender,
    scheduler,
    EMPTY_REGISTRY,
  );
  // Construction requests the initial dispatch; run it — and let it settle —
  // and the tests below start from a runtime that already holds the current
  // flow.
  scheduler.flush();
  await Promise.resolve();
  return { doc, sender, scheduler, dispatcher };
}

describe("dispatch budget — crossings into the runtime", () => {
  test("moving a node does not reach the runtime at all", async () => {
    const { doc, sender, scheduler } = await setup();
    const before = sender.sent.length;

    for (let i = 0; i < 20; i++) {
      doc.updateNode("n3", { position: { x: i, y: i } });
      scheduler.flush();
      await Promise.resolve();
    }

    // Position is not runtime-relevant. If this ever becomes non-zero, every
    // drag re-subscribes the flow's brokers.
    expect(sender.sent.length - before).toBe(0);
  });

  test("a real data change reaches the runtime exactly once", async () => {
    const { doc, sender, scheduler } = await setup();
    const before = sender.sent.length;

    doc.updateNodeData("n3", { instance: "Led", pin: 9 });
    scheduler.flush();
    await Promise.resolve();

    expect(sender.sent.length - before).toBe(1);
  });

  test("re-applying the same data is a no-op crossing", async () => {
    const { doc, sender, scheduler } = await setup();
    doc.updateNodeData("n3", { instance: "Led", pin: 9 });
    scheduler.flush();
    await Promise.resolve();
    const after = sender.sent.length;

    doc.updateNodeData("n3", { instance: "Led", pin: 9 });
    scheduler.flush();
    await Promise.resolve();

    expect(sender.sent.length - after).toBe(0);
  });
});

describe("dispatch budget — serialisations per dispatch", () => {
  /** `JSON.stringify` calls for one edit, on a flow of `nodeCount` nodes. */
  async function serialisationsFor(nodeCount: number, edit: (doc: FlowDocument) => void) {
    const { doc, scheduler } = await setup(nodeCount);
    edit(doc);
    stringifyCalls = 0;
    scheduler.flush();
    await Promise.resolve();
    return stringifyCalls;
  }

  test("a dispatch that crosses serialises what changed, not the flow", async () => {
    const edit = (doc: FlowDocument) => doc.updateNodeData("n3", { instance: "Led", pin: 9 });
    const small = await serialisationsFor(25, edit);
    const large = await serialisationsFor(250, edit);
    // The changed node, the host state its adapter reads, and the brokers and
    // providers the sync travels with.
    expect(small).toBeLessThanOrEqual(3);
    expect(large).toBe(small);
  });

  test("a move serialises the moved node and stops", async () => {
    const edit = (doc: FlowDocument) => doc.updateNode("n3", { position: { x: 99, y: 99 } });
    const small = await serialisationsFor(25, edit);
    const large = await serialisationsFor(250, edit);
    expect(small).toBeLessThanOrEqual(3);
    expect(large).toBe(small);
  });
});
