import type { FlowDocument, FlowEdge as DocEdge, FlowNode } from "@microflow/collab";
import type { FlowUpdate as CoreFlowUpdate } from "@/lib/bindings/FlowUpdate";
import type { HostState, NodeHostAdapter } from "@/nodes/_base/host-adapter";
import type { LlmProviderConfig } from "@/ai/llm-provider";
import type { MqttBrokerConfig } from "@/cloud/mqtt-broker";
import type { FlowSession } from "@/session";
import { edgeKey, type FlowSync } from "./flow-sync";
import type {
  DispatchedBroker,
  DispatchedProvider,
  FlowDispatch,
  FlowUpdateSender,
  SendResult,
} from "./flow-update-sender";

type CoreNode = CoreFlowUpdate["nodes"][number];
type CoreEdge = CoreFlowUpdate["edges"][number];

/** A whole flow in the core shape, with the infra config the desktop needs. */
export type FlowUpdate = CoreFlowUpdate & {
  brokers: DispatchedBroker[];
  providers: DispatchedProvider[];
};

/** Minimal shape the dispatcher needs from the (codegen'd) NODE_CATALOG:
 * lookup by instance name → optional host adapter. Injecting it instead of
 * importing the codegen module decouples the dispatcher from the generated
 * `catalog.generated.ts`, so tests can hand it a stub with exactly the
 * adapters they exercise. */
export type NodeAdapterRegistry = Record<string, { adapter?: NodeHostAdapter } | undefined>;

// =========================================================================
// Snapshot of host state the dispatcher needs at dispatch time
// =========================================================================

export type HostSnapshot = {
  brokers: MqttBrokerConfig[];
  providers: LlmProviderConfig[];
  figma: { uniqueId: string | null };
};

export type HostSnapshotProvider = () => HostSnapshot;

// =========================================================================
// Scheduler abstraction (injectable for tests)
// =========================================================================

export interface DispatchScheduler {
  schedule(callback: () => void): void;
  cancel(): void;
}

/**
 * Production scheduler for flow edits: the leading edge at once, then a
 * trailing window that coalesces a burst.
 *
 * The first request runs on the next microtask (not synchronously, so it
 * never runs inside the caller's render or Yjs transaction observer) and opens
 * a `windowMs` window. Requests inside the window replace one pending
 * callback; when the window closes the latest one runs and a new window
 * opens. A window that closes with nothing pending ends the burst.
 *
 * So a discrete edit reaches the runtime at once, typing or a slider drag
 * sends at most one update per window, and the final value always lands. A
 * steady stream of edits (a busy room) still dispatches once per window: no
 * request waits longer than `windowMs`.
 */
export class LeadingEdgeScheduler implements DispatchScheduler {
  private timer: ReturnType<typeof setTimeout> | null = null;
  private pending: (() => void) | null = null;
  /** A leading run is queued on the microtask queue. */
  private leadingQueued = false;
  /** Bumped by `cancel`, so a queued leading run that was cancelled does nothing. */
  private generation = 0;

  constructor(private readonly windowMs: number) {}

  schedule(callback: () => void): void {
    this.pending = callback;
    if (this.timer !== null || this.leadingQueued) return;
    this.leadingQueued = true;
    const generation = this.generation;
    queueMicrotask(() => {
      if (generation !== this.generation) return;
      this.leadingQueued = false;
      this.runPending();
      this.openWindow();
    });
  }

  cancel(): void {
    this.generation += 1;
    this.leadingQueued = false;
    if (this.timer !== null) {
      clearTimeout(this.timer);
      this.timer = null;
    }
    this.pending = null;
  }

  private openWindow(): void {
    this.timer = setTimeout(() => {
      this.timer = null;
      if (this.pending === null) return;
      this.runPending();
      this.openWindow();
    }, this.windowMs);
  }

  private runPending(): void {
    const callback = this.pending;
    this.pending = null;
    callback?.();
  }
}

/**
 * Debounce with a ceiling; paces the dispatcher's retries.
 *
 * A plain reset-on-every-call debounce never fires while requests keep
 * arriving. `maxWaitMs` bounds the starvation: once a run has been pending
 * that long, the next request runs instead of re-arming.
 */
export class DebounceScheduler implements DispatchScheduler {
  private timer: ReturnType<typeof setTimeout> | null = null;
  private pending: (() => void) | null = null;
  private firstRequestAt = 0;

  constructor(
    private readonly waitMs: number,
    private readonly maxWaitMs: number,
  ) {}

  schedule(callback: () => void): void {
    this.pending = callback;
    const now = Date.now();
    if (this.timer === null) this.firstRequestAt = now;

    if (now - this.firstRequestAt >= this.maxWaitMs) {
      this.run();
      return;
    }

    if (this.timer !== null) clearTimeout(this.timer);
    this.timer = setTimeout(() => this.run(), this.waitMs);
  }

  cancel(): void {
    if (this.timer !== null) {
      clearTimeout(this.timer);
      this.timer = null;
    }
    this.pending = null;
  }

  private run(): void {
    if (this.timer !== null) {
      clearTimeout(this.timer);
      this.timer = null;
    }
    const callback = this.pending;
    this.pending = null;
    callback?.();
  }
}

/** Test scheduler. Stores the callback; `flush()` runs it synchronously. */
export class ManualDispatchScheduler implements DispatchScheduler {
  private pending: (() => void) | null = null;

  schedule(callback: () => void): void {
    this.pending = callback;
  }

  cancel(): void {
    this.pending = null;
  }

  /** Run the pending callback (no-op if none). */
  flush(): void {
    const fn = this.pending;
    this.pending = null;
    fn?.();
  }

  get hasPending(): boolean {
    return this.pending !== null;
  }
}

// =========================================================================
// Pure helpers — composable, independently testable
// =========================================================================

/**
 * Walk each node's `NodeHostAdapter` to apply `prepareData` patches and
 * collect broker IDs the runtime needs to know about.
 *
 * `registry` is the codegen'd `NODE_CATALOG` in production; tests pass a
 * minimal stub with only the adapters they exercise.
 */
export function applyHostAdapterPatches(
  rawNodes: FlowNode[],
  hostState: HostState,
  registry: NodeAdapterRegistry,
): { nodes: FlowNode[]; brokerIds: Set<string> } {
  const brokerIds = new Set<string>();
  const nodes = rawNodes.map((node) => {
    const patched = patchNode(node, hostState, registry);
    for (const id of patched.brokerIds) brokerIds.add(id);
    return patched.node;
  });
  return { nodes, brokerIds };
}

/** One node through its `NodeHostAdapter`: the `prepareData` patch applied,
 *  and the brokers it needs. */
function patchNode(
  node: FlowNode,
  hostState: HostState,
  registry: NodeAdapterRegistry,
): { node: FlowNode; brokerIds: readonly string[] } {
  const instance = node.data?.instance;
  if (typeof instance !== "string") return { node, brokerIds: NO_BROKERS };
  const adapter = registry[instance]?.adapter;
  if (!adapter) return { node, brokerIds: NO_BROKERS };

  let patched = node;
  const patch = adapter.prepareData?.(node, hostState);
  if (patch) {
    patched = { ...node, data: { ...node.data, ...patch } };
  }
  return { node: patched, brokerIds: adapter.brokerIds?.(patched) ?? NO_BROKERS };
}

const NO_BROKERS: readonly string[] = [];

/** Filter brokers by the set of IDs referenced by adapters; project to the
 * wire shape. */
export function gatherBrokers(
  brokerIds: Set<string>,
  allBrokers: MqttBrokerConfig[],
): DispatchedBroker[] {
  return allBrokers
    .filter((b) => brokerIds.has(b.id))
    .map((b) => ({
      id: b.id,
      name: b.name,
      url: b.url,
      username: b.username,
      password: b.password,
    }));
}

/** Project all LLM provider configs to the snake-case wire shape the
 * runtime expects. */
export function gatherProviders(allProviders: LlmProviderConfig[]): DispatchedProvider[] {
  return allProviders.map((p) => ({
    id: p.id,
    name: p.name,
    base_url: p.baseUrl,
    api_key: p.apiKey,
  }));
}

/**
 * An edge as a flow document holds it, in the shape core's `FlowEdge` requires:
 * visual-only fields dropped, and a handle the edge does not have given as
 * `""`, which names no Port and no Emit. Core refuses a whole flow over one
 * edge without a `sourceHandle` or `targetHandle`, so every edge handed to it
 * (a flow update for the runtime, a flow for sketch generation) goes through
 * here.
 */
export function toCoreEdge(edge: {
  id?: string | null;
  source: string;
  target: string;
  sourceHandle?: string | null;
  targetHandle?: string | null;
}): FlowUpdate["edges"][number] {
  return {
    id: edge.id ?? null,
    source: edge.source,
    target: edge.target,
    sourceHandle: edge.sourceHandle ?? "",
    targetHandle: edge.targetHandle ?? "",
  };
}

/**
 * The whole flow in the core `FlowUpdate` wire shape (visual-only fields
 * dropped, optional handles defaulted to `""` as core's `FlowEdge` requires),
 * with its brokers and providers. Pure: same `(doc, snapshot, registry)` →
 * same `FlowUpdate`. `FlowSyncBuilder` projects nodes and edges the same way,
 * one changed node at a time.
 */
export function buildFlowUpdate(
  doc: FlowDocument,
  snapshot: HostSnapshot,
  registry: NodeAdapterRegistry,
): FlowUpdate {
  const { nodes, brokerIds } = applyHostAdapterPatches(
    doc.getNodes(),
    { figma: snapshot.figma },
    registry,
  );
  return {
    nodes: nodes.map(toCoreNode),
    edges: doc.getEdges().map(toCoreEdge),
    brokers: gatherBrokers(brokerIds, snapshot.brokers),
    providers: gatherProviders(snapshot.providers),
  };
}

function toCoreNode(node: FlowNode): CoreNode {
  return { id: node.id, type: node.type ?? null, data: node.data, position: node.position };
}

/** One node as last projected: the document's node it came from (by
 *  identity) and the host state it was patched with, so an untouched node is
 *  not projected or serialised again. */
type NodeProjection = {
  raw: FlowNode;
  hostKey: string;
  core: CoreNode;
  /** What the runtime runs on — `type` and `data` — serialised; position is
   *  the editor's. */
  key: string;
  brokerIds: readonly string[];
};

type EdgeProjection = { core: CoreEdge; key: string; content: string };

/**
 * Turns the document into `FlowSync`s (ADR-0005): the whole flow when the
 * runtime's version is unknown, otherwise a delta of the nodes and edges whose
 * runtime-relevant content changed since the last sync built.
 *
 * Cost follows the change: a node the document did not touch keeps its object
 * identity (`FlowDocument`'s materialisation cache), so it is recognised by
 * identity and never projected or serialised again. A node only moved has a
 * new identity but the same `type` and `data`, so it is serialised once and
 * found unchanged: moves and selection send nothing. Host state that feeds
 * the adapters' `prepareData` (the Bridge ID) re-projects every node once
 * when it changes.
 *
 * Built syncs are assumed to land (`version` advances as they are built):
 * the dispatcher calls `resync()` whenever one may not have, and the next
 * build is a snapshot.
 */
export class FlowSyncBuilder {
  private readonly nodes = new Map<string, NodeProjection>();
  private readonly edges = new WeakMap<DocEdge, EdgeProjection>();
  /** What the runtime was last sent: node id → key, edge key → content. */
  private readonly sentNodes = new Map<string, string>();
  private readonly sentEdges = new Map<string, string>();
  private version = 0;
  private snapshotNext = true;

  /** The next build sends the whole flow. */
  resync(): void {
    this.snapshotNext = true;
  }

  /**
   * The sync that brings the runtime onto `doc` (`null` when nothing the
   * runtime runs on changed), with the brokers the flow's nodes need. `force`
   * builds a snapshot.
   */
  build(
    doc: FlowDocument,
    snapshot: HostSnapshot,
    registry: NodeAdapterRegistry,
    force = false,
  ): { sync: FlowSync | null; brokers: DispatchedBroker[] } {
    const hostState: HostState = { figma: snapshot.figma };
    const hostKey = JSON.stringify(hostState);
    const brokerIds = new Set<string>();
    const coreNodes: CoreNode[] = [];
    const changedNodes: CoreNode[] = [];
    const present = new Set<string>();
    const full = force || this.snapshotNext;

    for (const raw of doc.getNodes()) {
      let projection = this.nodes.get(raw.id);
      if (projection === undefined || projection.raw !== raw || projection.hostKey !== hostKey) {
        const patched = patchNode(raw, hostState, registry);
        const core = toCoreNode(patched.node);
        projection = {
          raw,
          hostKey,
          core,
          key: JSON.stringify([core.type, core.data]),
          brokerIds: patched.brokerIds,
        };
        this.nodes.set(raw.id, projection);
      }
      present.add(raw.id);
      for (const id of projection.brokerIds) brokerIds.add(id);
      if (full) coreNodes.push(projection.core);
      else if (this.sentNodes.get(raw.id) !== projection.key) changedNodes.push(projection.core);
    }

    const coreEdges: CoreEdge[] = [];
    const changedEdges: CoreEdge[] = [];
    const presentEdges = new Set<string>();
    for (const raw of doc.getEdges()) {
      let projection = this.edges.get(raw);
      if (projection === undefined) {
        const core = toCoreEdge(raw);
        projection = {
          core,
          key: edgeKey(core),
          content: `${core.source}\u0000${core.sourceHandle}\u0000${core.target}\u0000${core.targetHandle}`,
        };
        this.edges.set(raw, projection);
      }
      presentEdges.add(projection.key);
      if (full) coreEdges.push(projection.core);
      else if (this.sentEdges.get(projection.key) !== projection.content) {
        changedEdges.push(projection.core);
      }
    }

    // Nodes and edges that left the document.
    const removedNodes: string[] = [];
    for (const id of this.nodes.keys()) {
      if (!present.has(id)) this.nodes.delete(id);
    }
    const removedEdges: string[] = [];
    if (!full) {
      for (const id of this.sentNodes.keys()) if (!present.has(id)) removedNodes.push(id);
      for (const key of this.sentEdges.keys()) if (!presentEdges.has(key)) removedEdges.push(key);
    }

    const brokers = gatherBrokers(brokerIds, snapshot.brokers);
    if (full) {
      this.sentNodes.clear();
      this.sentEdges.clear();
      for (const id of present) this.sentNodes.set(id, this.nodes.get(id)!.key);
      for (const raw of doc.getEdges()) {
        const projection = this.edges.get(raw)!;
        this.sentEdges.set(projection.key, projection.content);
      }
      this.snapshotNext = false;
      this.version += 1;
      return {
        sync: {
          kind: "snapshot",
          version: this.version,
          flow: { nodes: coreNodes, edges: coreEdges },
        },
        brokers,
      };
    }

    const empty =
      changedNodes.length === 0 &&
      removedNodes.length === 0 &&
      changedEdges.length === 0 &&
      removedEdges.length === 0;
    if (empty) return { sync: null, brokers };

    for (const node of changedNodes) this.sentNodes.set(node.id, this.nodes.get(node.id)!.key);
    for (const id of removedNodes) this.sentNodes.delete(id);
    for (const edge of changedEdges) {
      const key = edgeKey(edge);
      this.sentEdges.set(
        key,
        `${edge.source}\u0000${edge.sourceHandle}\u0000${edge.target}\u0000${edge.targetHandle}`,
      );
    }
    for (const key of removedEdges) this.sentEdges.delete(key);
    const base = this.version;
    this.version += 1;
    return {
      sync: {
        kind: "delta",
        base,
        version: this.version,
        nodes: changedNodes,
        removedNodes,
        edges: changedEdges,
        removedEdges,
      },
      brokers,
    };
  }

  /** An empty delta: the flow as it is, for when only the infra config the
   *  sync travels with changed (a rotated broker password). */
  touch(): FlowSync {
    const base = this.version;
    this.version += 1;
    return { kind: "delta", base, version: this.version, nodes: [], removedNodes: [], edges: [], removedEdges: [] };
  }
}

// =========================================================================
// FlowUpdateDispatcher class — desktop-only observer + scheduler + sender
// =========================================================================

/** What the dispatcher does when a send fails. */
export type DispatchRetryPolicy = {
  /** Paces the retries; production waits a fixed delay, tests flush by hand. */
  scheduler: DispatchScheduler;
  /** Consecutive failed sends after which the dispatcher stops retrying and
   *  reports the failure. The next document change or `refresh` tries again. */
  maxAttempts: number;
  /** Called once per run of failures that exhausts `maxAttempts`. */
  onGiveUp: (error: string) => void;
};

/** No retries and nowhere to report — the dispatcher's behaviour before
 *  retries existed, kept as the default so tests opt in explicitly. */
const NO_RETRY: DispatchRetryPolicy = {
  scheduler: { schedule: () => {}, cancel: () => {} },
  maxAttempts: 1,
  onGiveUp: () => {},
};

/**
 * Observes the `FlowSession`'s doc for any Y-update (local edits AND
 * remote sync arrivals), schedules a dispatch via the injected
 * `DispatchScheduler` (production: `LeadingEdgeScheduler`), then builds a
 * `FlowSync` (`FlowSyncBuilder`) and sends it through the injected
 * `FlowUpdateSender`.
 *
 * **Snapshot or delta (ADR-0005).** The first dispatch sends the whole flow;
 * after that each dispatch sends what changed since the last one, on the
 * version that one brought the runtime to. The whole flow goes again after
 * any failed send (the runtime may have missed a delta), when the runtime
 * refuses a delta built on another version (`resync` — it was rebuilt, or a
 * delta before it was dropped), and on `dispatchNow`. A dispatch with nothing
 * the runtime runs on changed — a node moved or selected — sends nothing,
 * unless the brokers or providers the flow travels with changed.
 *
 * Construction fires an immediate dispatch request so the runtime gets the
 * current flow on mount.
 *
 * Lifecycle: `destroy()` unobserves the doc and cancels any pending
 * scheduled dispatch. Idempotent.
 */
export class FlowUpdateDispatcher {
  private unobserve: () => void;
  private destroyed = false;
  private readonly builder = new FlowSyncBuilder();
  /** The brokers and providers last sent, serialised: a change to them alone
   *  (a rotated password) is sent on an empty delta. */
  private lastInfraKey: string | null = null;

  constructor(
    private readonly session: FlowSession,
    private readonly snapshotProvider: HostSnapshotProvider,
    private readonly sender: FlowUpdateSender,
    private readonly scheduler: DispatchScheduler,
    private readonly registry: NodeAdapterRegistry,
    private readonly retry: DispatchRetryPolicy = NO_RETRY,
  ) {
    this.unobserve = session.doc.onAnyChange(() => this.requestDispatch());
    // Fire once on mount so the runtime sees the current flow.
    this.requestDispatch();
  }

  /** Incremented per send, so only the newest send's failure is retried. */
  private dispatchSequence = 0;
  /** Consecutive failed sends, whatever triggered them; reset only by a
   *  success. A doc change does not reset it: in a busy room every remote edit
   *  would, and a runtime that never accepts an update would never be reported. */
  private failedAttempts = 0;
  /** Set once a run of failures has been reported; cleared by a success. */
  private gaveUp = false;

  private requestDispatch(): void {
    if (this.destroyed) return;
    // A fresh request supersedes a pending retry: it sends the current doc.
    this.retry.scheduler.cancel();
    this.scheduler.schedule(() => this.dispatchCurrent());
  }

  private dispatchCurrent(force = false): Promise<SendResult> | null {
    if (this.destroyed) return null;
    const snapshot = this.snapshotProvider();
    const built = this.builder.build(this.session.doc, snapshot, this.registry, force);
    const providers = gatherProviders(snapshot.providers);
    const infraKey = JSON.stringify([built.brokers, providers]);
    if (built.sync === null && infraKey === this.lastInfraKey) return null;
    const sync = built.sync ?? this.builder.touch();
    this.lastInfraKey = infraKey;
    return this.send({ sync, brokers: built.brokers, providers });
  }

  /** Schedule a dispatch although the document did not change — for host
   *  state that feeds the sync, such as a new Bridge ID. */
  refresh(): void {
    this.requestDispatch();
  }

  /** Send the whole flow immediately, bypassing the scheduler and the
   *  no-change skip. */
  async dispatchNow(): Promise<SendResult> {
    if (this.destroyed) return { ok: false, error: "dispatcher destroyed" };
    return this.dispatchCurrent(true) ?? { ok: false, error: "dispatcher destroyed" };
  }

  /**
   * Send one sync. Sends are not serialised — `dispatchNow` can overlap the
   * scheduled path — so a delta can be in flight while the next is built on
   * it. Any failure means the runtime may have missed a delta: the next sync
   * is the whole flow.
   */
  private async send(dispatch: FlowDispatch): Promise<SendResult> {
    const sequence = ++this.dispatchSequence;
    const result = await this.sender.send(dispatch);

    if (result.ok) {
      this.failedAttempts = 0;
      this.gaveUp = false;
      return result;
    }
    this.builder.resync();
    this.lastInfraKey = null;
    if (this.destroyed) return result;
    if (result.resync) {
      // Not a failure: the runtime holds another version. Send it the flow.
      if (sequence === this.dispatchSequence) this.requestDispatch();
      return result;
    }
    console.error("[FLOW-DISPATCH] failed:", result.error);
    // Only the newest send decides: an older one failing after a newer one
    // was issued has nothing left to retry.
    if (sequence === this.dispatchSequence) this.onSendFailed(result.error);
    return result;
  }

  /**
   * A failed send would leave the runtime on a stale flow until the next
   * edit. Retry the current doc until `maxAttempts` consecutive sends have
   * failed, then report once; after that only doc changes try again, until
   * one succeeds.
   */
  private onSendFailed(error: string): void {
    this.failedAttempts += 1;
    if (this.failedAttempts < this.retry.maxAttempts) {
      this.retry.scheduler.schedule(() => this.dispatchCurrent());
      return;
    }
    if (this.gaveUp) return;
    this.gaveUp = true;
    this.retry.onGiveUp(error);
  }

  destroy(): void {
    if (this.destroyed) return;
    this.destroyed = true;
    this.unobserve();
    this.scheduler.cancel();
    this.retry.scheduler.cancel();
  }
}
