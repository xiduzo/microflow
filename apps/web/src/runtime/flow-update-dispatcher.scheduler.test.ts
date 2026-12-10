import { describe, expect, test } from "bun:test";
import { FlowDocument, type FlowNode } from "@microflow/collab";
import {
  DebounceScheduler,
  FlowUpdateDispatcher,
  LeadingEdgeScheduler,
  ManualDispatchScheduler,
  type HostSnapshot,
  type NodeAdapterRegistry,
} from "./flow-update-dispatcher";
import type { FlowDispatch, FlowUpdateSender, SendResult } from "./flow-update-sender";
import type { FlowSession } from "@/session";

const EMPTY_REGISTRY: NodeAdapterRegistry = {};

const mkNode = (id: string, overrides: Partial<FlowNode> = {}): FlowNode => ({
  id,
  type: "Led",
  position: { x: 0, y: 0 },
  data: {},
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
  };
}

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

describe("DebounceScheduler", () => {
  test("coalesces a burst into one run", async () => {
    const scheduler = new DebounceScheduler(20, 10_000);
    let runs = 0;

    for (let i = 0; i < 10; i++) scheduler.schedule(() => runs++);
    expect(runs).toBe(0);

    await wait(40);
    expect(runs).toBe(1);
  });

  test("runs the most recent callback, not the first", async () => {
    const scheduler = new DebounceScheduler(15, 10_000);
    const seen: number[] = [];

    scheduler.schedule(() => seen.push(1));
    scheduler.schedule(() => seen.push(2));
    scheduler.schedule(() => seen.push(3));

    await wait(35);
    expect(seen).toEqual([3]);
  });

  test("fires despite continuous requests once the ceiling is reached", async () => {
    // Wait longer than the test's lifetime: without a ceiling this never runs.
    const scheduler = new DebounceScheduler(10_000, 30);
    let runs = 0;

    const started = Date.now();
    while (Date.now() - started < 60) {
      scheduler.schedule(() => runs++);
      await wait(5);
    }

    // A pure debounce would still be at zero — the runtime would have gone the
    // whole session without an update while somebody kept typing.
    expect(runs).toBeGreaterThan(0);
    scheduler.cancel();
  });

  test("cancel actually cancels", async () => {
    const scheduler = new DebounceScheduler(15, 10_000);
    let runs = 0;

    scheduler.schedule(() => runs++);
    scheduler.cancel();

    await wait(35);
    expect(runs).toBe(0);
  });
});

describe("FlowUpdateDispatcher ordering", () => {
  /** A sender whose sends resolve when the test says so, out of order. */
  class GatedSender implements FlowUpdateSender {
    readonly sent: FlowDispatch[] = [];
    private readonly gates: Array<() => void> = [];

    send(dispatch: FlowDispatch): Promise<SendResult> {
      this.sent.push(dispatch);
      return new Promise<SendResult>((resolve) => {
        this.gates.push(() => resolve({ ok: true }));
      });
    }

    /** Resolve the nth send (0-based). */
    release(index: number): void {
      this.gates[index]?.();
    }
  }

  test("a delta is built on one still in flight, and out-of-order answers change nothing", async () => {
    const doc = FlowDocument.createEmpty();
    const sender = new GatedSender();
    const scheduler = new ManualDispatchScheduler();
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      scheduler,
      EMPTY_REGISTRY,
    );

    // Send A: the empty flow, as a snapshot.
    scheduler.flush();
    expect(sender.sent).toHaveLength(1);

    // Send B: one node, on A's version. Overlaps A, and finishes first.
    doc.addNode(mkNode("n1"));
    scheduler.flush();
    expect(sender.sent).toHaveLength(2);

    sender.release(1); // B completes
    await Promise.resolve();
    sender.release(0); // A completes late
    await Promise.resolve();
    await Promise.resolve();

    // Going back to an empty flow is a change from B, and is sent as one.
    doc.removeNode("n1");
    scheduler.flush();
    await Promise.resolve();

    expect(sender.sent.map((d) => d.sync)).toEqual([
      { kind: "snapshot", version: 1, flow: { nodes: [], edges: [] } },
      {
        kind: "delta",
        base: 1,
        version: 2,
        nodes: [{ id: "n1", type: "Led", data: {}, position: { x: 0, y: 0 } }],
        removedNodes: [],
        edges: [],
        removedEdges: [],
      },
      { kind: "delta", base: 2, version: 3, nodes: [], removedNodes: ["n1"], edges: [], removedEdges: [] },
    ]);

    dispatcher.destroy();
  });
});

describe("LeadingEdgeScheduler", () => {
  test("runs the first request at once, without waiting out the window", async () => {
    const scheduler = new LeadingEdgeScheduler(10_000);
    let runs = 0;

    scheduler.schedule(() => runs++);
    await Promise.resolve();

    expect(runs).toBe(1);
    scheduler.cancel();
  });

  test("a burst inside the window runs once more, with the latest callback", async () => {
    const scheduler = new LeadingEdgeScheduler(20);
    const seen: number[] = [];

    scheduler.schedule(() => seen.push(1));
    await Promise.resolve();
    scheduler.schedule(() => seen.push(2));
    scheduler.schedule(() => seen.push(3));
    expect(seen).toEqual([1]);

    await wait(60);
    expect(seen).toEqual([1, 3]);
  });

  test("keeps running once per window under continuous requests", async () => {
    const scheduler = new LeadingEdgeScheduler(10);
    let runs = 0;

    const started = Date.now();
    while (Date.now() - started < 80) {
      scheduler.schedule(() => runs++);
      await wait(2);
    }

    expect(runs).toBeGreaterThan(2);
    scheduler.cancel();
  });

  test("cancel drops a queued leading run and a pending trailing one", async () => {
    const scheduler = new LeadingEdgeScheduler(15);
    let runs = 0;

    scheduler.schedule(() => runs++);
    scheduler.cancel();
    await wait(35);
    expect(runs).toBe(0);

    scheduler.schedule(() => runs++);
    await Promise.resolve();
    scheduler.schedule(() => runs++);
    scheduler.cancel();
    await wait(35);
    expect(runs).toBe(1);
  });
});

describe("FlowUpdateDispatcher with the leading-edge scheduler", () => {
  class RecordingSender implements FlowUpdateSender {
    readonly sent: FlowDispatch[] = [];
    async send(dispatch: FlowDispatch): Promise<SendResult> {
      this.sent.push(dispatch);
      return { ok: true };
    }
  }

  const WINDOW_MS = 100;
  const nameOf = ({ sync }: FlowDispatch) =>
    ((sync.kind === "snapshot" ? sync.flow.nodes : sync.nodes)[0]?.data as { name?: string })?.name;

  /** A dispatcher whose mount dispatch has landed and whose window has closed. */
  async function settled(doc: FlowDocument) {
    const sender = new RecordingSender();
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      new LeadingEdgeScheduler(WINDOW_MS),
      EMPTY_REGISTRY,
    );
    await wait(WINDOW_MS + 30);
    sender.sent.length = 0;
    return { sender, dispatcher };
  }

  test("a discrete edit reaches the runtime at once", async () => {
    const doc = FlowDocument.createEmpty();
    doc.addNode(mkNode("n1", { data: { name: "a" } }));
    const { sender, dispatcher } = await settled(doc);

    doc.updateNodeData("n1", { name: "b" });
    await Promise.resolve();
    await Promise.resolve();

    expect(sender.sent.map(nameOf)).toEqual(["b"]);
    dispatcher.destroy();
  });

  test("a burst sends the leading edit and one trailing update with the final state", async () => {
    const doc = FlowDocument.createEmpty();
    doc.addNode(mkNode("n1", { data: { name: "a" } }));
    const { sender, dispatcher } = await settled(doc);

    doc.updateNodeData("n1", { name: "b" });
    await Promise.resolve();
    for (const name of ["bu", "bur", "burs", "burst"]) {
      await wait(5);
      doc.updateNodeData("n1", { name });
    }
    expect(sender.sent.map(nameOf)).toEqual(["b"]);

    await wait(WINDOW_MS + 30);
    expect(sender.sent.map(nameOf)).toEqual(["b", "burst"]);

    await wait(WINDOW_MS + 30);
    expect(sender.sent).toHaveLength(2);
    dispatcher.destroy();
  });

  test("moving a node sends nothing", async () => {
    const doc = FlowDocument.createEmpty();
    doc.addNode(mkNode("n1", { data: { name: "a" } }));
    const { sender, dispatcher } = await settled(doc);

    doc.updateNodePosition("n1", { x: 40, y: 80 });
    await wait(WINDOW_MS + 30);

    expect(sender.sent).toHaveLength(0);
    dispatcher.destroy();
  });
});
