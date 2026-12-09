import type { FlowDocument, FlowNode } from "@microflow/collab";
import { projectFlowStructure } from "@microflow/collab/schema";
import type { HostState, NodeHostAdapter } from "@/nodes/_base/host-adapter";
import type { LlmProviderConfig } from "@/ai/llm-provider";
import type { MqttBrokerConfig } from "@/cloud/mqtt-broker";
import type { FlowSession } from "@/session";
import type {
  DispatchedBroker,
  DispatchedProvider,
  FlowUpdate,
  FlowUpdateSender,
  SendResult,
} from "./flow-update-sender";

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
    const instance = node.data?.instance;
    if (typeof instance !== "string") return node;
    const adapter = registry[instance]?.adapter;
    if (!adapter) return node;

    let patched = node;
    const patch = adapter.prepareData?.(node, hostState);
    if (patch) {
      patched = { ...node, data: { ...node.data, ...patch } };
    }
    for (const id of adapter.brokerIds?.(patched) ?? []) {
      brokerIds.add(id);
    }
    return patched;
  });
  return { nodes, brokerIds };
}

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
 * Compose the helpers. Pure: same `(doc, snapshot, registry)` → same `FlowUpdate`.
 *
 * This is the single place the editor's collab shapes are projected into the
 * core `FlowUpdate` wire shape (visual-only fields dropped, optional handles
 * defaulted to `""` as core's `FlowEdge` requires) — both senders forward the
 * result untouched.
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
    nodes: nodes.map((node) => ({
      id: node.id,
      type: node.type ?? null,
      data: node.data,
      position: node.position,
    })),
    edges: doc.getEdges().map(toCoreEdge),
    brokers: gatherBrokers(brokerIds, snapshot.brokers),
    providers: gatherProviders(snapshot.providers),
  };
}

/**
 * A stable key over only the fields the runtime consumes: the Flow's
 * structural projection (see `projectFlowStructure` — node position,
 * selection and dimensions are stripped, nodes and edges sorted) plus the
 * brokers and providers the runtime needs credentials for. The dispatcher
 * uses this to skip scheduled dispatches that carry no runtime-relevant
 * change, which is what stops a node move from tearing down and rebuilding
 * every downstream MQTT/Figma subscription.
 */
export function runtimeRelevantKey(update: FlowUpdate): string {
  return JSON.stringify({
    structure: projectFlowStructure(update.nodes, update.edges),
    brokers: update.brokers,
    providers: update.providers,
  });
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
 * `DispatchScheduler` (production: `LeadingEdgeScheduler`), then builds and sends a
 * `FlowUpdate` payload through the injected `FlowUpdateSender`.
 *
 * Construction fires an immediate dispatch request so the runtime gets
 * the current flow on mount, matching the legacy `setupDocSync` behaviour.
 *
 * Lifecycle: `destroy()` unobserves the doc and cancels any pending
 * scheduled dispatch. Idempotent.
 */
export class FlowUpdateDispatcher {
  private unobserve: () => void;
  private destroyed = false;
  /** Key of the last successfully-sent update; lets the scheduled path skip
   *  dispatches with no runtime-relevant delta (e.g. a node was only moved). */
  private lastDispatchKey: string | null = null;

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

  /** Incremented per send, so a response that lands out of order can be
   *  recognised as stale rather than overwriting a newer key. */
  private dispatchSequence = 0;
  private latestDispatchSequence = 0;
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

  private dispatchCurrent(): void {
    if (this.destroyed) return;
    const update = buildFlowUpdate(this.session.doc, this.snapshotProvider(), this.registry);
    // Skip when nothing the runtime cares about changed — a pure node
    // move/selection must not churn downstream MQTT/Figma subscriptions.
    // Forced dispatches (`dispatchNow`) deliberately bypass this.
    // The key is computed once and handed to `send`: it is a full
    // JSON serialisation of the flow, and computing it again on the way out
    // doubled that cost on every accepted change from anyone in the room.
    // A failed send never records its key, so a retry is never skipped here.
    const key = runtimeRelevantKey(update);
    if (key === this.lastDispatchKey) return;
    void this.send(update, key);
  }

  /** Schedule a dispatch although the document did not change — for host
   *  state that feeds `buildFlowUpdate`, such as a new Bridge ID. */
  refresh(): void {
    this.requestDispatch();
  }

  /** Build and send a `FlowUpdate` immediately, bypassing the scheduler and the
   *  no-delta skip. */
  async dispatchNow(): Promise<SendResult> {
    if (this.destroyed) return { ok: false, error: "dispatcher destroyed" };
    return this.send(buildFlowUpdate(this.session.doc, this.snapshotProvider(), this.registry));
  }

  /**
   * Send one update; remember its key on success so the next scheduled
   * dispatch can detect a no-op.
   *
   * Sends are not serialised — `dispatchNow` can overlap the scheduled path —
   * so an older send completing last must not install its key as the latest.
   * That would make the *next* genuinely-different update look like a repeat
   * and skip it.
   */
  private async send(update: FlowUpdate, precomputedKey?: string): Promise<SendResult> {
    const sequence = ++this.dispatchSequence;
    const result = await this.sender.send(update);

    if (result.ok) {
      if (sequence > this.latestDispatchSequence) {
        this.latestDispatchSequence = sequence;
        this.lastDispatchKey = precomputedKey ?? runtimeRelevantKey(update);
        this.failedAttempts = 0;
        this.gaveUp = false;
      }
    } else {
      console.error("[FLOW-DISPATCH] failed:", result.error);
      // Only the newest send decides: an older one failing after a newer one
      // was issued has nothing left to retry.
      if (sequence === this.dispatchSequence) this.onSendFailed(result.error);
    }
    return result;
  }

  /**
   * A failed send used to leave the runtime on a stale flow until the next
   * edit, with only a console line to show for it. Retry the current doc until
   * `maxAttempts` consecutive sends have failed, then report once; after that
   * only doc changes try again, until one succeeds.
   */
  private onSendFailed(error: string): void {
    if (this.destroyed) return;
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
