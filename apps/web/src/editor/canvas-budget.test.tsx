/**
 * Canvas-budget tests: what moving around a large flow costs, asserted as
 * **counts** (see `runtime/render-budget.test.tsx` for why counts, not
 * timings).
 *
 * These mount the real `NODE_TYPES` inside a real `<ReactFlow>` and drive its
 * store the way a drag does, so they guard the seams the canvas depends on:
 *
 * - a node that is only being dragged does not render;
 * - mounting a flow does not force a handle re-measure per node;
 * - a config change that alters a node's handles still re-measures it, or its
 *   edges would keep pointing at where a handle used to be;
 * - one canvas render is one React Flow store write;
 * - a large selection does not mount a settings panel per node;
 * - an unselected node builds no Leva store;
 * - a Monitor that receives nothing schedules nothing.
 */

import { GlobalRegistrator } from "@happy-dom/global-registrator";

// Must register before React DOM is imported, so it sees a document.
GlobalRegistrator.register();
// React only permits `act` when the environment opts in.
(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

import { afterAll, afterEach, beforeEach, describe, expect, test } from "bun:test";
import { act, memo, type ComponentType, type FunctionComponent, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import {
  ReactFlow,
  ReactFlowProvider,
  useStoreApi,
  type NodeTypes,
  type ReactFlowState,
} from "@xyflow/react";
import type { FlowEdge, FlowNode } from "@microflow/collab";
import {
  FlowSessionProvider,
  PreviewFlowSessionProvider,
  createLocalSession,
  useFlowSession,
  useReactFlowBridge,
  type FlowSession,
} from "@/session";
import { NODE_TYPES } from "@/nodes/node-types.generated";
import { NODE_CATALOG } from "@/nodes/catalog.generated";
import { MAX_SETTINGS_PANELS, liveLevaStores } from "@/nodes/_base/_base";
import { nodeDataStore } from "@/nodes/live/node-data";
import { EDGE_TYPES } from "./edges/edges.constants";
import { SettingsPanel } from "./panels/settings-panel";
import { ReactFlowCanvas } from "./react-flow-canvas";

const oscillatorDefaults = NODE_CATALOG.Oscillator.defaults;
const smoothDefaults = NODE_CATALOG.Smooth.defaults;
const compareDefaults = NODE_CATALOG.Compare.defaults;
const servoDefaults = NODE_CATALOG.Servo.defaults;
const monitorDefaults = NODE_CATALOG.Monitor.defaults;

// ---------------------------------------------------------------------------
// Deterministic animation frames
// ---------------------------------------------------------------------------

let frameQueue: FrameRequestCallback[] = [];

/** Run every frame callback queued so far — one frame's worth of flushes. */
function frame(): void {
  const callbacks = frameQueue;
  frameQueue = [];
  act(() => {
    for (const callback of callbacks) callback(performance.now());
  });
}

/** Let timers and effects that are not frame-bound run (Leva reports its
 *  starting values from a task of its own). */
async function settle(): Promise<void> {
  await act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 20));
  });
}

let container: HTMLDivElement;
let root: Root;
let restoreSize: () => void = () => {};
let writable: FlowSession | null = null;
const silenced = { warn: console.warn, error: console.error };

beforeEach(() => {
  frameQueue = [];
  (globalThis as { requestAnimationFrame: typeof requestAnimationFrame }).requestAnimationFrame =
    ((callback: FrameRequestCallback) => {
      frameQueue.push(callback);
      return frameQueue.length;
    }) as typeof requestAnimationFrame;
  (globalThis as { cancelAnimationFrame: typeof cancelAnimationFrame }).cancelAnimationFrame =
    (() => {}) as typeof cancelAnimationFrame;

  // The canvas is mounted without a router or a sized viewport; both are
  // reported on every render and neither is what these tests are about.
  console.warn = () => {};
  console.error = () => {};

  nodeDataStore.clear();

  container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root.unmount());
  container.remove();
  restoreSize();
  restoreSize = () => {};
  writable?.destroy();
  writable = null;
  console.warn = silenced.warn;
  console.error = silenced.error;
});

// Bun runs every test file in one process. happy-dom's globals include a
// `WritableStream` without `getWriter`, so left registered they break every
// later file that opens a fake serial port (board-link, web-serial).
afterAll(async () => {
  await GlobalRegistrator.unregister();
});

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

const KINDS = [
  ["Oscillator", oscillatorDefaults],
  ["Smooth", smoothDefaults],
  ["Compare", compareDefaults],
] as const;

function flow(count: number): { nodes: FlowNode[]; edges: FlowEdge[] } {
  const nodes = Array.from({ length: count }, (_, i) => {
    const [type, defaults] = KINDS[i % KINDS.length]!;
    return {
      id: `n${i}`,
      type,
      position: { x: (i % 20) * 400, y: Math.floor(i / 20) * 300 },
      data: { ...defaults },
    };
  }) as unknown as FlowNode[];
  const edges = Array.from({ length: count }, (_, i) => ({
    id: `e${i}`,
    source: `n${i}`,
    sourceHandle: "value",
    target: `n${(i * 7 + 1) % count}`,
    targetHandle: "value",
    type: "animated",
  })) as FlowEdge[];
  return { nodes, edges };
}

type MemoNode = { type: FunctionComponent<never>; compare?: (a: object, b: object) => boolean };

/**
 * `NODE_TYPES`, with each node counting its own renders. A memoised entry is
 * unwrapped and re-wrapped behind **its own comparator**, so the count is what
 * the real entry would render — a node type that is not memoised counts every
 * time React Flow renders it.
 */
function countedNodeTypes(renders: { count: number }): NodeTypes {
  const counted: Record<string, ComponentType<never>> = {};
  for (const [type, Component] of Object.entries(NODE_TYPES)) {
    const { type: Inner, compare } = Component as unknown as MemoNode;
    const Counting = (props: object) => {
      renders.count += 1;
      return <Inner {...(props as never)} />;
    };
    counted[type] = compare ? memo(Counting, compare) : Counting;
  }
  return counted as unknown as NodeTypes;
}

type Store = ReturnType<typeof useStoreApi>;

function Flow(props: {
  nodeTypes: NodeTypes;
  expose: (store: Store) => void;
  children?: ReactNode;
}) {
  const session = useFlowSession();
  const { nodes, edges, onNodesChange, onEdgesChange } = useReactFlowBridge(session.doc, {
    readOnly: session.readOnly,
  });
  return (
    <ReactFlow
      nodes={nodes}
      edges={edges}
      onNodesChange={onNodesChange}
      onEdgesChange={onEdgesChange}
      nodeTypes={props.nodeTypes}
      edgeTypes={EDGE_TYPES}
    >
      <Expose expose={props.expose} />
      {props.children}
    </ReactFlow>
  );
}

function Expose({ expose }: { expose: (store: Store) => void }) {
  expose(useStoreApi());
  return null;
}

/**
 * Mount `children` over a flow. Read-only by default, like a preview; pass
 * `editable` for a session whose document takes writes.
 */
async function mount(
  flowData: { nodes: FlowNode[]; edges: FlowEdge[] },
  children: (expose: (store: Store) => void) => ReactNode,
  options: { editable?: boolean } = {},
): Promise<{ store: Store; session: FlowSession | null }> {
  let store: Store | undefined;
  const tree = (
    <ReactFlowProvider>
      {children((s) => {
        store = s;
      })}
    </ReactFlowProvider>
  );
  if (options.editable) {
    writable = createLocalSession();
    writable.doc.setFlowData(flowData.nodes, flowData.edges);
    writable.doc.clearHistory();
  }
  const session = writable;
  await act(async () => {
    root.render(
      session ? (
        <FlowSessionProvider session={session}>{tree}</FlowSessionProvider>
      ) : (
        <PreviewFlowSessionProvider nodes={flowData.nodes} edges={flowData.edges}>
          {tree}
        </PreviewFlowSessionProvider>
      ),
    );
  });
  return { store: store!, session };
}

/** One frame of a drag: React Flow moves every dragged node in a single call. */
function dragFrame(store: Store, ids: string[], step: number): void {
  const moved = new Map();
  ids.forEach((id, index) => {
    const position = { x: index * 400 + step * 5, y: step * 5 };
    moved.set(id, {
      id,
      position,
      internals: { positionAbsolute: position },
      measured: { width: 320, height: 200 },
    });
  });
  act(() => {
    store.getState().updateNodePositions(moved, true);
  });
}

/** Count the forced handle re-measures the store is asked for, and for whom. */
function watchForcedMeasures(store: Store): { calls: number; ids: string[] } {
  const seen = { calls: 0, ids: [] as string[] };
  const original = store.getState().updateNodeInternals;
  const watched: ReactFlowState["updateNodeInternals"] = (updates, options) => {
    const forced = [...updates.values()].filter((update) => update.force);
    if (forced.length > 0) {
      seen.calls += 1;
      seen.ids.push(...forced.map((update) => update.id));
    }
    return original(updates, options);
  };
  store.setState({ updateNodeInternals: watched });
  return seen;
}

/**
 * happy-dom lays nothing out, and React Flow skips the measurement of an
 * element with no size. Give every element one, so a measure goes through.
 */
function giveElementsASize(): () => void {
  const prototype = HTMLElement.prototype;
  const width = Object.getOwnPropertyDescriptor(prototype, "offsetWidth");
  const height = Object.getOwnPropertyDescriptor(prototype, "offsetHeight");
  Object.defineProperty(prototype, "offsetWidth", { configurable: true, get: () => 320 });
  Object.defineProperty(prototype, "offsetHeight", { configurable: true, get: () => 200 });
  return () => {
    if (width) Object.defineProperty(prototype, "offsetWidth", width);
    if (height) Object.defineProperty(prototype, "offsetHeight", height);
  };
}

function measuredHandles(store: Store, id: string): { target: string[]; source: string[] } {
  const bounds = store.getState().nodeLookup.get(id)?.internals.handleBounds;
  const ids = (handles: { id?: string | null }[] | null | undefined) =>
    (handles ?? []).map((handle) => String(handle.id)).sort();
  return { target: ids(bounds?.target), source: ids(bounds?.source) };
}

// ---------------------------------------------------------------------------

describe("node render budget on the canvas", () => {
  test("every node type is memoised on the props a node reads", () => {
    for (const [type, Component] of Object.entries(NODE_TYPES)) {
      expect({ type, memoised: typeof (Component as unknown as MemoNode).compare }).toEqual({
        type,
        memoised: "function",
      });
    }
  });

  test("a frame of a 50-node group drag renders no node", async () => {
    const renders = { count: 0 };
    const nodeTypes = countedNodeTypes(renders);
    const { store } = await mount(flow(60), (expose) => (
      <Flow nodeTypes={nodeTypes} expose={expose} />
    ));
    await settle();
    frame();
    expect(renders.count).toBeGreaterThanOrEqual(60);

    const dragged = Array.from({ length: 50 }, (_, i) => `n${i}`);
    renders.count = 0;
    for (let step = 1; step <= 10; step++) dragFrame(store, dragged, step);

    // React Flow hands each dragged node a new `positionAbsoluteX/Y` and
    // `dragging` every frame. Unmemoised that is 50 node renders a frame —
    // 500 here — each one re-rendering its whole subtree.
    expect(renders.count).toBe(0);
  });

  test("selecting a node still renders that node, and only it", async () => {
    const renders = { count: 0 };
    const nodeTypes = countedNodeTypes(renders);
    const { store } = await mount(flow(30), (expose) => (
      <Flow nodeTypes={nodeTypes} expose={expose} />
    ));
    await settle();
    frame();

    renders.count = 0;
    act(() => {
      store.getState().triggerNodeChanges([{ id: "n1", type: "select", selected: true }]);
    });

    // The comparator must not swallow a prop a node does read.
    expect(renders.count).toBe(1);
  });
});

describe("handle measurement budget", () => {
  test("mounting a flow forces at most one re-measure, not one per node", async () => {
    const { store } = await mount(flow(60), (expose) => (
      <Flow nodeTypes={NODE_TYPES} expose={expose} />
    ));
    const measures = watchForcedMeasures(store);

    await settle();
    frame();
    frame();

    // React Flow measures a node itself when it mounts. Asking again from each
    // node's effects was two forced measures per node (more than 120 here),
    // each a store write that every handle's selector then ran against.
    expect(measures.calls).toBeLessThanOrEqual(1);
  });

  test("a config change that changes a node's handles re-measures it", async () => {
    restoreSize = giveElementsASize();
    const servo = {
      id: "servo",
      type: "Servo",
      position: { x: 0, y: 0 },
      data: { ...servoDefaults, type: "standard" },
    } as unknown as FlowNode;
    const { store, session } = await mount({ nodes: [servo], edges: [] }, (expose) => (
      <Flow nodeTypes={NODE_TYPES} expose={expose} />
    ), { editable: true });
    await settle();
    frame();
    const measures = watchForcedMeasures(store);

    // Standard → continuous: `min` and `max` go, `stop` arrives, and `value`
    // moves up half a slot.
    act(() => {
      session!.doc.updateNodeData("servo", { type: "continuous" });
    });
    await settle();
    expect(
      [...container.querySelectorAll(".react-flow__handle.target")]
        .map((handle) => handle.getAttribute("data-handleid"))
        .sort(),
    ).toEqual(["stop", "value"]);

    frame();

    // Without this the store keeps the old handle bounds and every edge into
    // the node stays anchored where its handle used to be.
    expect(measures.ids).toContain("servo");
    expect(measuredHandles(store, "servo")).toEqual({
      target: ["stop", "value"],
      source: ["value"],
    });

    // And back, which restores a handle rather than adding a new one.
    measures.ids.length = 0;
    act(() => {
      session!.doc.updateNodeData("servo", { type: "standard" });
    });
    await settle();
    frame();

    expect(measures.ids).toContain("servo");
    expect(measuredHandles(store, "servo")).toEqual({
      target: ["max", "min", "value"],
      source: ["value"],
    });
  });

  test("nodes that change in the same frame share one re-measure", async () => {
    restoreSize = giveElementsASize();
    const servos = Array.from({ length: 8 }, (_, i) => ({
      id: `servo${i}`,
      type: "Servo",
      position: { x: i * 400, y: 0 },
      data: { ...servoDefaults, type: "standard" },
    })) as unknown as FlowNode[];
    const { store, session } = await mount({ nodes: servos, edges: [] }, (expose) => (
      <Flow nodeTypes={NODE_TYPES} expose={expose} />
    ), { editable: true });
    await settle();
    frame();
    const measures = watchForcedMeasures(store);

    act(() => {
      for (const node of servos) session!.doc.updateNodeData(node.id, { type: "continuous" });
    });
    await settle();
    frame();

    expect(measures.calls).toBe(1);
    expect(measures.ids.toSorted()).toEqual(servos.map((node) => node.id).toSorted());
  });
});

describe("React Flow store budget", () => {
  test("a canvas render writes the React Flow store once", async () => {
    const { store } = await mount(flow(12), (expose) => (
      <>
        <ReactFlowCanvas />
        <Expose expose={expose} />
      </>
    ));
    await settle();
    frame();

    let writes = 0;
    const unsubscribe = store.subscribe(() => {
      writes += 1;
    });
    const frames = 10;
    for (let step = 1; step <= frames; step++) dragFrame(store, ["n0"], step);
    unsubscribe();

    // A drag frame gives the canvas new `nodes`, which React Flow copies into
    // its store: one write. A prop that is a fresh object each render (an
    // inline `fitViewOptions`) is a second write per frame, and every handle
    // and edge selector on the canvas runs once per write.
    expect(writes).toBe(frames);
  });
});

describe("settings panel budget", () => {
  /** The panels the selected nodes have portalled into the sidebar slot. */
  const panels = () =>
    [...document.getElementById("settings-panels")!.children].filter(
      (child) => child.getAttribute("data-testid") !== "settings-panels-overflow",
    ).length;
  const overflow = () =>
    document.querySelector('[data-testid="settings-panels-overflow"]')?.textContent ?? null;

  function select(store: Store, count: number, total: number): void {
    act(() => {
      store.getState().triggerNodeChanges(
        Array.from({ length: total }, (_, i) => ({
          id: `n${i}`,
          type: "select" as const,
          selected: i < count,
        })),
      );
    });
  }

  test("a selection mounts at most MAX_SETTINGS_PANELS settings panels", async () => {
    const total = 30;
    const { store } = await mount(flow(total), (expose) => (
      <Flow nodeTypes={NODE_TYPES} expose={expose}>
        <SettingsPanel />
      </Flow>
    ));
    await settle();
    frame();
    expect(panels()).toBe(0);

    select(store, 1, total);
    const perNode = panels();
    expect(perNode).toBeGreaterThan(0);
    expect(overflow()).toBeNull();

    select(store, MAX_SETTINGS_PANELS, total);
    expect(panels()).toBe(MAX_SETTINGS_PANELS * perNode);
    expect(overflow()).toBeNull();

    // One more than fits: no panel at all, and the count in their place. A
    // panel is a whole Leva tree, so select-all used to mount one per node.
    select(store, MAX_SETTINGS_PANELS + 1, total);
    expect(panels()).toBe(0);
    expect(overflow()).toContain(`${MAX_SETTINGS_PANELS + 1} nodes selected`);

    select(store, total, total);
    expect(panels()).toBe(0);
    expect(overflow()).toContain(`${total} nodes selected`);

    // Narrowing the selection brings the panels back.
    select(store, 2, total);
    expect(panels()).toBe(2 * perNode);
    expect(overflow()).toBeNull();
  });
});

describe("Leva store budget", () => {
  /** Let the lazily loaded settings panel resolve and mount. */
  async function loadPanels(): Promise<void> {
    for (let i = 0; i < 5; i++) await settle();
    frame();
  }

  test("mounting a flow of unselected nodes creates no Leva store", async () => {
    const total = 120;
    const { store } = await mount(flow(total), (expose) => (
      <Flow nodeTypes={NODE_TYPES} expose={expose}>
        <SettingsPanel />
      </Flow>
    ));
    await loadPanels();

    // A Leva store per node was ~0.13 ms of mount each, for a panel nobody
    // could see. Only a selected node's panel builds one.
    expect(liveLevaStores()).toBe(0);

    act(() => {
      store.getState().triggerNodeChanges([{ id: "n0", type: "select", selected: true }]);
    });
    await loadPanels();
    expect(liveLevaStores()).toBe(1);

    act(() => {
      store.getState().triggerNodeChanges([{ id: "n0", type: "select", selected: false }]);
    });
    await loadPanels();
    expect(liveLevaStores()).toBe(0);
  });

  test("opening a node's settings writes nothing; a doc edit reaches the open panel", async () => {
    const total = 3;
    const { store, session } = await mount(
      flow(total),
      (expose) => (
        <Flow nodeTypes={NODE_TYPES} expose={expose}>
          <SettingsPanel />
        </Flow>
      ),
      { editable: true },
    );
    await loadPanels();
    let writes = 0;
    const unsubscribe = session!.doc.onAnyChange(() => {
      writes += 1;
    });

    act(() => {
      store.getState().triggerNodeChanges([{ id: "n0", type: "select", selected: true }]);
    });
    await loadPanels();
    frame();
    expect(liveLevaStores()).toBe(1);
    expect(writes).toBe(0);

    // A remote edit (or undo) while the panel is open replays into its
    // controls, and the replay is not written back.
    act(() => {
      session!.doc.updateNodeData("n0", { period: 4321 });
    });
    await loadPanels();
    frame();
    unsubscribe();
    expect(writes).toBe(1);
    const panel = document.querySelector('[data-node-settings="n0"]')!;
    const values = [...panel.querySelectorAll("input")].map((input) => input.value);
    expect(values).toContain("4321");
  });
});

describe("monitor budget", () => {
  test("an idle Monitor schedules no timers and no frames", async () => {
    // Count every timer callback that fires and every timer or frame that is
    // requested, from before the node mounts: an interval started at mount
    // shows up as ticks, not as new requests.
    const real = { setInterval: globalThis.setInterval, setTimeout: globalThis.setTimeout };
    const wait = (ms: number) =>
      act(async () => {
        await new Promise((resolve) => real.setTimeout(resolve, ms));
      });
    let activity = 0;
    const counting =
      (schedule: (callback: () => void, ms?: number) => unknown) =>
      (callback: (...args: unknown[]) => void, ms?: number, ...args: unknown[]) => {
        activity += 1;
        return schedule(() => {
          activity += 1;
          callback(...args);
        }, ms);
      };
    globalThis.setInterval = counting(real.setInterval) as unknown as typeof setInterval;
    globalThis.setTimeout = counting(real.setTimeout) as unknown as typeof setTimeout;

    try {
      const monitor = {
        id: "monitor",
        type: "Monitor",
        position: { x: 0, y: 0 },
        data: { ...monitorDefaults, type: "graph" },
      } as unknown as FlowNode;
      await mount({ nodes: [monitor], edges: [] }, (expose) => (
        <Flow nodeTypes={NODE_TYPES} expose={expose} />
      ));
      await wait(50);
      frame();
      frame();
      await wait(50);
      expect(container.querySelector("canvas")).not.toBeNull();

      activity = 0;
      frameQueue = [];
      await wait(150);

      // A graph polled on a 60 Hz interval ticks about nine times in this
      // window, for every Monitor on the canvas, whether or not anything flows.
      expect({ activity, frames: frameQueue.length }).toEqual({ activity: 0, frames: 0 });

      // A value costs the one frame the node-data store publishes it on, and
      // the graph asks for none of its own.
      act(() => {
        nodeDataStore.update("monitor", 0.5);
      });
      expect(frameQueue.length).toBe(1);
      frame();
      expect({ activity, frames: frameQueue.length }).toEqual({ activity: 0, frames: 0 });
    } finally {
      globalThis.setInterval = real.setInterval;
      globalThis.setTimeout = real.setTimeout;
    }
  });
});
