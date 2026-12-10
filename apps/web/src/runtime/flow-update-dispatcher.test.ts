import { describe, expect, test } from "bun:test";
import * as Y from "yjs";
import { FlowDocument, type FlowNode } from "@microflow/collab";
import {
  FlowUpdateDispatcher,
  ManualDispatchScheduler,
  applyHostAdapterPatches,
  buildFlowUpdate,
  gatherBrokers,
  gatherProviders,
  type HostSnapshot,
  type NodeAdapterRegistry,
} from "./flow-update-dispatcher";
import { RecordingFlowUpdateSender, type FlowDispatch } from "./flow-update-sender";
import type { FlowSession } from "@/session";

const EMPTY_REGISTRY: NodeAdapterRegistry = {};

/** The nodes one send carried (not the flow the runtime holds after it). */
const sentNodes = ({ sync }: FlowDispatch) => (sync.kind === "snapshot" ? sync.flow.nodes : sync.nodes);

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

// =========================================================================
// Pure helpers
// =========================================================================

describe("gatherBrokers", () => {
  test("filters allBrokers by referenced IDs", () => {
    const all = [
      { id: "a", name: "A", url: "mqtt://a", isDefault: false },
      { id: "b", name: "B", url: "mqtt://b", isDefault: false },
      { id: "c", name: "C", url: "mqtt://c", username: "u", password: "p", isDefault: false },
    ];
    const result = gatherBrokers(new Set(["a", "c"]), all);
    expect(result.map((b) => b.id)).toEqual(["a", "c"]);
    expect(result[1]).toEqual({
      id: "c",
      name: "C",
      url: "mqtt://c",
      username: "u",
      password: "p",
    });
  });

  test("empty ID set yields empty array", () => {
    expect(gatherBrokers(new Set(), [{ id: "a", name: "A", url: "x", isDefault: false }])).toEqual(
      [],
    );
  });
});

describe("gatherProviders", () => {
  test("projects to snake_case wire shape", () => {
    const result = gatherProviders([
      { id: "p1", name: "OpenAI", baseUrl: "https://api.openai.com", apiKey: "sk-x", isDefault: true },
    ]);
    expect(result).toEqual([
      { id: "p1", name: "OpenAI", base_url: "https://api.openai.com", api_key: "sk-x" },
    ]);
  });
});

describe("buildFlowUpdate", () => {
  test("composes nodes + edges + brokers + providers from doc and host snapshot", () => {
    const doc = FlowDocument.createEmpty();
    doc.addNode(mkNode("n1"));
    doc.addEdge({ id: "e1", source: "n1", sourceHandle: "out", target: "n2", targetHandle: "in" });

    const snapshot: HostSnapshot = {
      brokers: [],
      providers: [
        {
          id: "p1",
          name: "Local",
          baseUrl: "http://localhost:8080",
          apiKey: "",
          isDefault: true,
        },
      ],
      figma: { uniqueId: null },
    };

    const update = buildFlowUpdate(doc, snapshot, EMPTY_REGISTRY);
    expect(update.nodes.map((n) => n.id)).toEqual(["n1"]);
    expect(update.edges.map((e) => e.id)).toEqual(["e1"]);
    expect(update.brokers).toEqual([]);
    expect(update.providers).toEqual([
      { id: "p1", name: "Local", base_url: "http://localhost:8080", api_key: "" },
    ]);
  });

  test("nodes without an instance pass through unchanged", () => {
    const doc = FlowDocument.createEmpty();
    doc.addNode(mkNode("plain", { data: { value: 42 } }));
    const update = buildFlowUpdate(doc, emptySnapshot(), EMPTY_REGISTRY);
    expect(update.nodes[0]!.data).toEqual({ value: 42 });
  });
});

describe("flow sync — snapshot, then deltas (ADR-0005)", () => {
  /** A dispatcher on manual schedulers; `settle` runs every pending dispatch
   *  and retry, and lets each send land, until nothing is pending. */
  function rig(doc: FlowDocument, registry: NodeAdapterRegistry = EMPTY_REGISTRY) {
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    const retries = new ManualDispatchScheduler();
    let host: HostSnapshot = emptySnapshot();
    const dispatcher = new FlowUpdateDispatcher(makeSession(doc), () => host, sender, scheduler, registry, {
      scheduler: retries,
      maxAttempts: 1000,
      onGiveUp: () => {},
    });
    const settle = async () => {
      for (let i = 0; i < 20 && (scheduler.hasPending || retries.hasPending); i++) {
        scheduler.flush();
        retries.flush();
        for (let j = 0; j < 3; j++) await Promise.resolve();
      }
      for (let j = 0; j < 3; j++) await Promise.resolve();
    };
    const setHost = (next: HostSnapshot) => {
      host = next;
      dispatcher.refresh();
    };
    return { sender, dispatcher, settle, setHost };
  }

  const strip = (flow: { nodes: { id: string; type: string | null; data: unknown }[]; edges: unknown[] }) => ({
    nodes: flow.nodes.map(({ id, type, data }) => ({ id, type, data })),
    edges: flow.edges,
  });
  const docFlow = (doc: FlowDocument) => strip(buildFlowUpdate(doc, emptySnapshot(), EMPTY_REGISTRY));

  test("the first dispatch is the whole flow; an edit sends only what it changed", async () => {
    const doc = FlowDocument.createEmpty();
    doc.addNode(mkNode("n1", { data: { pin: 1 } }));
    doc.addNode(mkNode("n2", { data: { pin: 2 } }));
    doc.addEdge({ id: "e1", source: "n1", target: "n2", sourceHandle: "value", targetHandle: "in" });
    const { sender, dispatcher, settle } = rig(doc);
    await settle();
    expect(sender.sent[0]!.sync.kind).toBe("snapshot");

    doc.updateNodeData("n2", { pin: 3 });
    await settle();
    const edit = sender.sent[1]!.sync;
    expect(edit.kind === "delta" && edit.nodes.map((n) => n.id)).toEqual(["n2"]);

    doc.removeNode("n1");
    doc.removeEdge("e1");
    await settle();
    const removal = sender.sent[2]!.sync;
    expect(removal).toMatchObject({ kind: "delta", base: 2, version: 3, removedNodes: ["n1"], removedEdges: ["e1"] });
    expect(strip(sender.runtime.toUpdate())).toEqual(docFlow(doc));
    dispatcher.destroy();
  });

  test("a runtime on another version refuses the delta and is sent the whole flow", async () => {
    const doc = FlowDocument.createEmpty();
    doc.addNode(mkNode("n1"));
    const { sender, dispatcher, settle } = rig(doc);
    await settle();

    // The runtime was rebuilt behind the editor's back: it holds nothing.
    sender.runtime.apply({ kind: "snapshot", version: 99, flow: { nodes: [], edges: [] } });
    doc.updateNodeData("n1", { pin: 4 });
    await settle();

    expect(sender.sent.map((d) => d.sync.kind)).toEqual(["snapshot", "delta", "snapshot"]);
    expect(strip(sender.runtime.toUpdate())).toEqual(docFlow(doc));
    dispatcher.destroy();
  });

  test("after a failed send the next one is the whole flow", async () => {
    const doc = FlowDocument.createEmpty();
    doc.addNode(mkNode("n1"));
    const { sender, dispatcher, settle } = rig(doc);
    await settle();

    sender.scriptError("actor gone");
    doc.updateNodeData("n1", { pin: 4 });
    await settle();

    expect(sender.sent.map((d) => d.sync.kind)).toEqual(["snapshot", "delta", "snapshot"]);
    expect(strip(sender.runtime.toUpdate())).toEqual(docFlow(doc));
    dispatcher.destroy();
  });

  test("host state an adapter patches in is sent when it changes", async () => {
    const registry: NodeAdapterRegistry = {
      Figma: { adapter: { prepareData: (_node, host) => ({ uniqueId: host.figma.uniqueId }) } },
    };
    const doc = FlowDocument.createEmpty();
    doc.addNode(mkNode("f", { type: "Figma", data: { instance: "Figma" } }));
    doc.addNode(mkNode("led"));
    const { sender, dispatcher, settle, setHost } = rig(doc, registry);
    await settle();

    setHost({ ...emptySnapshot(), figma: { uniqueId: "bridge-2" } });
    await settle();

    const sync = sender.sent.at(-1)!.sync;
    expect(sync.kind === "delta" && sync.nodes.map((n) => [n.id, n.data.uniqueId])).toEqual([["f", "bridge-2"]]);
    dispatcher.destroy();
  });

  test("random edits, failures and runtime rebuilds: the runtime always ends on the document's flow", async () => {
    let seed = 7;
    const random = (n: number) => {
      seed = (seed * 1103515245 + 12345) % 2147483648;
      return seed % n;
    };
    const doc = FlowDocument.createEmpty();
    const { sender, dispatcher, settle } = rig(doc);
    let next = 0;
    const ids = () => doc.getNodes().map((n) => n.id);
    for (let step = 0; step < 300; step++) {
      for (let k = 0; k <= random(3); k++) {
        const nodes = ids();
        const edges = doc.getEdges();
        switch (random(9)) {
          case 0:
          case 1:
            doc.addNode(mkNode(`n${next++}`, { data: { pin: random(5) } }));
            break;
          case 2:
            if (nodes.length) doc.removeNode(nodes[random(nodes.length)]!);
            break;
          case 3:
            if (nodes.length) doc.updateNodeData(nodes[random(nodes.length)]!, { pin: random(5) });
            break;
          case 4:
            if (nodes.length) doc.updateNodePosition(nodes[random(nodes.length)]!, { x: random(99), y: 0 });
            break;
          case 5:
          case 6:
            if (nodes.length)
              doc.addEdge({
                id: `e${next++}`,
                source: nodes[random(nodes.length)]!,
                target: nodes[random(nodes.length)]!,
                sourceHandle: "value",
                targetHandle: ["in", "set"][random(2)]!,
              });
            break;
          case 7:
            if (edges.length) doc.removeEdge(edges[random(edges.length)]!.id);
            break;
          default:
            if (edges.length) doc.updateEdge(edges[random(edges.length)]!.id, { targetHandle: "reset" });
        }
      }
      if (random(15) === 0) sender.scriptError("transient");
      // The runtime is rebuilt on its flow but loses the version (as a
      // runtime that missed an update would): the next delta is refused.
      if (random(20) === 0) sender.runtime.apply({ kind: "snapshot", version: 0, flow: sender.runtime.toUpdate() });
      await settle();
      expect(strip(sender.runtime.toUpdate())).toEqual(docFlow(doc));
    }
    const kinds = sender.sent.map((d) => d.sync.kind);
    expect(kinds.filter((k) => k === "delta").length).toBeGreaterThan(kinds.filter((k) => k === "snapshot").length);
    dispatcher.destroy();
  });
});

describe("applyHostAdapterPatches", () => {
  test("adapter.prepareData merges into node data", () => {
    const registry: NodeAdapterRegistry = {
      Figma: {
        adapter: {
          prepareData: (_node, hosts) =>
            hosts.figma.uniqueId ? { uniqueId: hosts.figma.uniqueId } : undefined,
        },
      },
    };
    const nodes = [mkNode("n1", { data: { instance: "Figma" } })];
    const { nodes: patched } = applyHostAdapterPatches(
      nodes,
      { figma: { uniqueId: "u-123" } },
      registry,
    );
    expect(patched[0]!.data.uniqueId).toBe("u-123");
  });

  test("adapter.brokerIds is collected across nodes", () => {
    const registry: NodeAdapterRegistry = {
      Mqtt: {
        adapter: {
          brokerIds: (node) => (node.data.brokerId ? [String(node.data.brokerId)] : []),
        },
      },
    };
    const nodes = [
      mkNode("a", { data: { instance: "Mqtt", brokerId: "broker-1" } }),
      mkNode("b", { data: { instance: "Mqtt", brokerId: "broker-2" } }),
      mkNode("c", { data: { instance: "Mqtt", brokerId: "broker-1" } }),
    ];
    const { brokerIds } = applyHostAdapterPatches(
      nodes,
      { figma: { uniqueId: null } },
      registry,
    );
    expect([...brokerIds].sort()).toEqual(["broker-1", "broker-2"]);
  });

  test("unknown instance falls through unchanged, no broker collection", () => {
    const { nodes, brokerIds } = applyHostAdapterPatches(
      [mkNode("n1", { data: { instance: "Unknown" } })],
      { figma: { uniqueId: null } },
      {},
    );
    expect(nodes[0]!.data).toEqual({ instance: "Unknown" });
    expect(brokerIds.size).toBe(0);
  });
});

// =========================================================================
// Dispatcher integration
// =========================================================================

describe("FlowUpdateDispatcher", () => {
  test("fires immediate dispatch on construction (initial sync)", async () => {
    const doc = FlowDocument.createEmpty();
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      scheduler,
      EMPTY_REGISTRY,
    );

    expect(scheduler.hasPending).toBe(true);
    scheduler.flush();
    await Promise.resolve();
    expect(sender.sent).toHaveLength(1);
    expect(sender.sent[0]!.nodes).toEqual([]);

    dispatcher.destroy();
  });

  test("doc mutation schedules a dispatch", async () => {
    const doc = FlowDocument.createEmpty();
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      scheduler,
      EMPTY_REGISTRY,
    );

    scheduler.flush(); // initial
    await Promise.resolve();

    doc.addNode(mkNode("n1"));
    expect(scheduler.hasPending).toBe(true);
    scheduler.flush();
    await Promise.resolve();

    expect(sender.sent).toHaveLength(2);
    expect(sender.sent[1]!.nodes.map((n) => n.id)).toEqual(["n1"]);

    dispatcher.destroy();
  });

  test("multiple mutations between flushes coalesce into one dispatch", async () => {
    const doc = FlowDocument.createEmpty();
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      scheduler,
      EMPTY_REGISTRY,
    );

    scheduler.flush(); // initial
    await Promise.resolve();
    sender.sent.length = 0;

    doc.addNode(mkNode("a"));
    doc.addNode(mkNode("b"));
    doc.addNode(mkNode("c"));
    scheduler.flush();
    await Promise.resolve();

    expect(sender.sent).toHaveLength(1);
    expect(sender.sent[0]!.nodes.map((n) => n.id).sort()).toEqual(["a", "b", "c"]);

    dispatcher.destroy();
  });

  test("snapshot provider re-read on every dispatch (credential rotation)", async () => {
    const doc = FlowDocument.createEmpty();
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    let key = "sk-old";
    const provider = (): HostSnapshot => ({
      brokers: [],
      providers: [
        { id: "p", name: "L", baseUrl: "http://x", apiKey: key, isDefault: false },
      ],
      figma: { uniqueId: null },
    });

    const dispatcher = new FlowUpdateDispatcher(makeSession(doc), provider, sender, scheduler, EMPTY_REGISTRY);
    scheduler.flush();
    await Promise.resolve();
    expect(sender.sent[0]!.providers[0]!.api_key).toBe("sk-old");

    key = "sk-new";
    doc.addNode(mkNode("n1"));
    scheduler.flush();
    await Promise.resolve();
    expect(sender.sent[1]!.providers[0]!.api_key).toBe("sk-new");

    dispatcher.destroy();
  });

  test("scripted sender error is surfaced but does not crash", async () => {
    const doc = FlowDocument.createEmpty();
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      scheduler,
      EMPTY_REGISTRY,
    );

    // Drain the initial dispatch fired by construction.
    scheduler.flush();
    await Promise.resolve();

    sender.scriptError("backend down");
    const result = await dispatcher.dispatchNow();
    expect(result.ok).toBe(false);
    if (!result.ok) expect(result.error).toBe("backend down");

    dispatcher.destroy();
  });

  test("a failed send is retried with the current doc, then reported once", async () => {
    const doc = FlowDocument.createEmpty();
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    const retry = new ManualDispatchScheduler();
    const reported: string[] = [];
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      scheduler,
      EMPTY_REGISTRY,
      { scheduler: retry, maxAttempts: 3, onGiveUp: (error) => reported.push(error) },
    );

    sender.scriptError("down 1");
    scheduler.flush();
    await Promise.resolve();
    expect(retry.hasPending).toBe(true);

    // The doc changes between attempts: the retry sends it as it is now.
    doc.addNode(mkNode("n1"));
    sender.scriptError("down 2");
    retry.flush(); // superseded by the change: nothing pending here
    scheduler.flush();
    await Promise.resolve();
    expect(sender.sent).toHaveLength(2);
    expect(sentNodes(sender.sent[1]!).map((n) => n.id)).toEqual(["n1"]);
    expect(reported).toEqual([]);

    // With the doc unchanged, the retry scheduler alone drives the next attempt
    // — and it too sends the current doc, not the update that first failed.
    expect(retry.hasPending).toBe(true);
    sender.scriptError("down 3");
    retry.flush();
    await Promise.resolve();
    expect(sender.sent).toHaveLength(3);
    expect(sentNodes(sender.sent[2]!).map((n) => n.id)).toEqual(["n1"]);
    expect(reported).toEqual(["down 3"]);
    expect(retry.hasPending).toBe(false);

    dispatcher.destroy();
  });

  test("in a busy room, failures still add up to one report", async () => {
    // Every remote edit schedules a dispatch. Those must not reset the failure
    // count, or a runtime that never accepts an update is never reported.
    const doc = FlowDocument.createEmpty();
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    const retry = new ManualDispatchScheduler();
    const reported: string[] = [];
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      scheduler,
      EMPTY_REGISTRY,
      { scheduler: retry, maxAttempts: 3, onGiveUp: (error) => reported.push(error) },
    );

    for (let i = 0; i < 6; i++) {
      sender.scriptError(`down ${i}`);
      doc.addNode(mkNode(`n${i}`));
      scheduler.flush();
      await Promise.resolve();
    }
    expect(sender.sent.length).toBeGreaterThanOrEqual(6);
    expect(reported).toEqual(["down 2"]);

    // A success resets it: the next run of failures is reported again.
    doc.addNode(mkNode("ok"));
    scheduler.flush();
    await Promise.resolve();
    for (let i = 0; i < 3; i++) {
      sender.scriptError(`again ${i}`);
      doc.addNode(mkNode(`m${i}`));
      scheduler.flush();
      await Promise.resolve();
    }
    expect(reported).toEqual(["down 2", "again 2"]);

    dispatcher.destroy();
  });

  test("a retry that succeeds stops retrying and is remembered", async () => {
    const doc = FlowDocument.createEmpty();
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    const retry = new ManualDispatchScheduler();
    const reported: string[] = [];
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      scheduler,
      EMPTY_REGISTRY,
      { scheduler: retry, maxAttempts: 3, onGiveUp: (error) => reported.push(error) },
    );

    sender.scriptError("blip");
    scheduler.flush();
    await Promise.resolve();
    retry.flush();
    await Promise.resolve();
    expect(sender.sent).toHaveLength(2);
    expect(retry.hasPending).toBe(false);

    // Delivered: an unchanged doc is not sent again.
    dispatcher.refresh();
    scheduler.flush();
    await Promise.resolve();
    expect(sender.sent).toHaveLength(2);
    expect(reported).toEqual([]);

    dispatcher.destroy();
  });

  test("a document change supersedes a pending retry", async () => {
    const doc = FlowDocument.createEmpty();
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    const retry = new ManualDispatchScheduler();
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      scheduler,
      EMPTY_REGISTRY,
      { scheduler: retry, maxAttempts: 3, onGiveUp: () => {} },
    );

    sender.scriptError("down");
    scheduler.flush();
    await Promise.resolve();
    expect(retry.hasPending).toBe(true);

    doc.addNode(mkNode("n1"));
    expect(retry.hasPending).toBe(false);
    scheduler.flush();
    await Promise.resolve();
    expect(sender.sent.at(-1)!.nodes.map((n) => n.id)).toEqual(["n1"]);

    dispatcher.destroy();
  });

  test("destroy unobserves doc and cancels pending dispatch", async () => {
    const doc = FlowDocument.createEmpty();
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      scheduler,
      EMPTY_REGISTRY,
    );

    scheduler.flush(); // initial
    await Promise.resolve();
    sender.sent.length = 0;

    dispatcher.destroy();
    doc.addNode(mkNode("after-destroy"));

    expect(scheduler.hasPending).toBe(false);
    expect(sender.sent).toHaveLength(0);
  });

  test("destroy is idempotent", () => {
    const doc = FlowDocument.createEmpty();
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      scheduler,
      EMPTY_REGISTRY,
    );
    dispatcher.destroy();
    expect(() => dispatcher.destroy()).not.toThrow();
  });

  test("dispatchNow after destroy returns error result", async () => {
    const doc = FlowDocument.createEmpty();
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      scheduler,
      EMPTY_REGISTRY,
    );
    dispatcher.destroy();
    const result = await dispatcher.dispatchNow();
    expect(result.ok).toBe(false);
  });

  test("remote-origin updates also schedule dispatch (collab parity)", async () => {
    const doc = FlowDocument.createEmpty();
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      scheduler,
      EMPTY_REGISTRY,
    );

    scheduler.flush();
    await Promise.resolve();
    sender.sent.length = 0;

    // A real remote update: another client's document state, applied with a
    // remote origin. Writing into `doc.nodes` by hand would bypass the storage
    // shape the document owns (ADR-0019) rather than simulating a peer.
    const peer = FlowDocument.createEmpty();
    peer.addNode(mkNode("remote-n"));
    Y.applyUpdate(doc.doc, Y.encodeStateAsUpdate(peer.doc), "remote");

    expect(scheduler.hasPending).toBe(true);
    scheduler.flush();
    await Promise.resolve();
    expect(sender.sent).toHaveLength(1);
    expect(sender.sent[0]!.nodes.map((n) => n.id)).toEqual(["remote-n"]);

    dispatcher.destroy();
  });

  test("position-only change does not re-dispatch (no runtime delta)", async () => {
    const doc = FlowDocument.createEmpty();
    doc.addNode(mkNode("n1"));
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      scheduler,
      EMPTY_REGISTRY,
    );

    scheduler.flush(); // initial dispatch (n1)
    await Promise.resolve();
    sender.sent.length = 0;

    doc.updateNodePosition("n1", { x: 123, y: 456 });
    expect(scheduler.hasPending).toBe(true);
    scheduler.flush();
    await Promise.resolve();
    expect(sender.sent).toHaveLength(0);

    // A real data change still dispatches.
    doc.updateNodeData("n1", { value: 7 });
    scheduler.flush();
    await Promise.resolve();
    expect(sender.sent).toHaveLength(1);

    dispatcher.destroy();
  });

  test("dispatchNow forces a send even with no runtime delta", async () => {
    const doc = FlowDocument.createEmpty();
    doc.addNode(mkNode("n1"));
    const sender = new RecordingFlowUpdateSender();
    const scheduler = new ManualDispatchScheduler();
    const dispatcher = new FlowUpdateDispatcher(
      makeSession(doc),
      emptySnapshot,
      sender,
      scheduler,
      EMPTY_REGISTRY,
    );

    scheduler.flush(); // initial
    await Promise.resolve();
    sender.sent.length = 0;

    await dispatcher.dispatchNow();
    expect(sender.sent).toHaveLength(1);

    dispatcher.destroy();
  });
});
