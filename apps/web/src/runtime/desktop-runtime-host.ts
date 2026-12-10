// The desktop Runtime Host's webview half, for the lifetime of the app.
//
// The flow runtime runs in the Rust actor (`src-tauri/src/runtime/host.rs`), an
// app-lifetime thread that keeps running the last flow whatever page is open.
// Its webview half — applying component events and node diagnostics, playing
// audio, performing LLM generations, surfacing a runtime crash — used to be a
// set of hooks mounted on the flow route, so navigating away unmounted them
// while the actor kept emitting: events went unapplied, and an in-flight LLM
// generation was aborted with its reply dropped.
//
// This module is that half as one object, started once at the root and never
// torn down by navigation. The flow route only *attaches* its document, which
// supplies what an event needs from the flow (edges for wire animation, a Music
// node's audio files); with no document attached the host keeps working on
// what it has.
//
// The actor's events arrive on one `tauri::ipc::Channel` the host attaches on
// start (`runtime_events_attach`, `src-tauri/src/runtime/webview_events.rs`),
// as `{ event, payload }` messages in the order the actor sent them.
//
// Every platform touch is an injected dependency, so the host unit-tests with
// a fake event bus and no Tauri, React or store (`desktop-runtime-host.test.ts`).
// The production wiring is `use-desktop-runtime-host.ts`.

import type { ComponentEvent } from "@/lib/bindings/ComponentEvent";
import type { CloudRequest } from "@/lib/bindings/CloudRequest";
import type { RuntimeCrash } from "@/lib/bindings/RuntimeCrash";
import type { RuntimeStatus } from "@/lib/bindings/RuntimeStatus";
import type { NodeDiagnostic } from "@/runtime/effects-sink";
import type { EdgeLike } from "@/runtime/ingest/edge-index";
import type { AudioEnded, AudioSrcResolver } from "@/runtime/audio/audio-performer";
import { audioSourcesOf } from "@/runtime/audio/audio-performer";
import { LlmPerformer, type LlmGenerate, type LlmProviderResolver } from "@/ai/llm-performer";
import type { FlowSession } from "@/session";

/** What the host reads from the active flow document. */
export type HostDocument = Pick<
  FlowSession["doc"],
  "getEdges" | "onEdgesChange" | "getNode" | "getNodes" | "onNodesChange"
>;

/** The audio output the host drives (an `AudioPerformer`). */
export type HostAudio = {
  play(nodeId: string, track: number, volume: number, loop: boolean): void;
  stop(nodeId: string): void;
  retain(nodeIds: { has(nodeId: string): boolean }): void;
  dispose(): void;
};

/** One message on the runtime event channel (`webview_events::Message`). */
export type RuntimeEventMessage =
  | { event: "component-events"; payload: ComponentEvent[] }
  | { event: "node-diagnostic"; payload: NodeDiagnostic }
  | { event: "audio-request"; payload: CloudRequest }
  | { event: "llm-request"; payload: CloudRequest }
  | { event: "runtime-crashed"; payload: RuntimeCrash };

/** Receive the actor's events, in order; resolves to the unsubscribe. */
export type SubscribeRuntimeEvents = (onMessage: (message: RuntimeEventMessage) => void) => Promise<() => void>;

/** The part of `@tauri-apps/api/core`'s `Channel` the adapter uses. */
export type RuntimeEventChannel = { readonly id: number; onmessage: (message: RuntimeEventMessage) => void };

/**
 * The production {@link SubscribeRuntimeEvents}: a channel attached with
 * `runtime_events_attach`. The unsubscribe silences the channel at once and
 * detaches it by id, so a detach that lands after a successor attached leaves
 * the successor's channel in place.
 */
export function subscribeOverChannel(
  invoke: DesktopRuntimeHostDeps["invoke"],
  createChannel: () => RuntimeEventChannel,
): SubscribeRuntimeEvents {
  return async (onMessage) => {
    const channel = createChannel();
    let live = true;
    channel.onmessage = (message) => {
      if (live) onMessage(message);
    };
    await invoke("runtime_events_attach", { channel });
    return () => {
      live = false;
      invoke("runtime_events_detach", { id: channel.id }).catch((error: unknown) =>
        console.error("[desktop-runtime-host] runtime_events_detach failed:", error),
      );
    };
  };
}

export type DesktopRuntimeHostDeps = {
  /** Receive the actor's events (`subscribeOverChannel` in the app). */
  subscribe: SubscribeRuntimeEvents;
  /** Invoke a Tauri command. */
  invoke: (command: string, args?: Record<string, unknown>) => Promise<unknown>;
  /** Apply one component event to the UI (`applyComponentEvent`). */
  ingest: (event: ComponentEvent, edges: ReadonlyArray<EdgeLike>) => void;
  /** Apply a node diagnostic to the badge store. */
  applyDiagnostic: (diagnostic: NodeDiagnostic) => void;
  /** Drop every badge: the runtime that raised them is gone. */
  clearDiagnostics: () => void;
  resolveLlmProvider: LlmProviderResolver;
  /** The LLM transport; defaults to the real one. */
  generateLlm?: LlmGenerate;
  createAudio: (resolveSrc: AudioSrcResolver, onEnded: AudioEnded) => HostAudio;
  /** Dispatch a value on a node's port (a finished record's `stop`). */
  dispatchPort: (nodeId: string, port: string, value: boolean) => void;
  /**
   * Tell the user (and, unless `replayed`, the error reporter); `restart`
   * leaves a crash-loop halt. `replayed`: the crash happened before this
   * webview started — a halt found on start, already reported once.
   */
  onCrash: (crash: RuntimeCrash, restart: () => Promise<void>, replayed: boolean) => void;
};

/** Where the app's one host lives, so a re-evaluated module finds the last. */
export const HOST_SLOT = "__microflowDesktopRuntimeHost";
export type HostScope = { [HOST_SLOT]?: DesktopRuntimeHost };

/**
 * The app's one host: `create` a new one and retire whatever `scope` held.
 * A hot-reloaded module re-runs with its own module state empty; without this
 * the old host keeps listening beside the new one and every `llm-request` is
 * performed twice. A started predecessor hands over its running state.
 */
export function claimHost(scope: HostScope, create: () => DesktopRuntimeHost): DesktopRuntimeHost {
  const fresh = create();
  const previous = scope[HOST_SLOT];
  if (previous) fresh.takeOver(previous);
  scope[HOST_SLOT] = fresh;
  return fresh;
}

export class DesktopRuntimeHost {
  private started = false;
  private unsubscribe: Promise<() => void> | null = null;
  private doc: HostDocument | null = null;
  private edges: ReadonlyArray<EdgeLike> = [];
  private llm: LlmPerformer | null = null;
  private audio: HostAudio | null = null;

  constructor(private readonly deps: DesktopRuntimeHostDeps) {}

  /** Start listening. Idempotent: the host is one per app. */
  start(): void {
    if (this.started) return;
    this.started = true;
    const { deps } = this;

    this.llm = new LlmPerformer(
      deps.resolveLlmProvider,
      (source, handle, value) => {
        deps.invoke("llm_result", { source, handle, value }).catch((error: unknown) => {
          console.error("[desktop-runtime-host] llm_result failed:", error);
        });
      },
      deps.generateLlm,
    );
    this.audio = deps.createAudio(
      (nodeId, track) => {
        const data = this.doc?.getNode(nodeId)?.data;
        return data ? audioSourcesOf(data)[track] : undefined;
      },
      (nodeId) => deps.dispatchPort(nodeId, "stop", false),
    );

    const restart = async () => {
      await deps.invoke("runtime_restart");
    };
    this.unsubscribe = deps.subscribe((message) => {
      switch (message.event) {
        case "component-events":
          for (const event of message.payload) deps.ingest(event, this.edges);
          break;
        case "node-diagnostic":
          deps.applyDiagnostic(message.payload);
          break;
        case "audio-request": {
          const request = message.payload;
          if (request.kind === "audioPlay") {
            this.audio?.play(request.source, request.track, request.volume, request.loop);
          } else if (request.kind === "audioStop") {
            this.audio?.stop(request.source);
          }
          break;
        }
        case "llm-request":
          if (message.payload.kind === "llmGenerate") void this.llm?.perform(message.payload);
          break;
        case "runtime-crashed":
          // The badges belong to the runtime that panicked; a respawned one
          // re-reports what is still true as it re-applies the flow.
          deps.clearDiagnostics();
          deps.onCrash(message.payload, restart, false);
          break;
      }
    });
    this.unsubscribe.catch((error: unknown) =>
      console.error("[desktop-runtime-host] runtime_events_attach failed:", error),
    );

    // A halt outlives the webview: a reload, or a dismissed error, must not
    // leave a halted runtime with nothing on screen. Show it again rather
    // than restart on our own — a reload is not a decision to drive the
    // board with a flow that just crashed three times.
    deps
      .invoke("runtime_status")
      .then((status) => {
        const { halted, crash } = (status ?? {}) as Partial<RuntimeStatus>;
        if (this.started && halted && crash) deps.onCrash(crash, restart, true);
      })
      .catch((error: unknown) => console.error("[desktop-runtime-host] runtime_status failed:", error));
  }

  /** Retire `previous` (see {@link claimHost}), taking over its running state. */
  takeOver(previous: DesktopRuntimeHost): void {
    if (previous === this) return;
    const { started, doc } = previous;
    previous.stop();
    if (!started) return;
    this.start();
    if (doc) this.attach(doc);
  }

  /** Stop listening and abort in-flight work. Only for app teardown (HMR). */
  stop(): void {
    if (!this.started) return;
    this.started = false;
    this.unsubscribe?.then((fn) => fn()).catch(() => {});
    this.unsubscribe = null;
    this.llm?.dispose();
    this.audio?.dispose();
    this.llm = null;
    this.audio = null;
  }

  /**
   * Make `doc` the flow the host reads from — the flow route's session
   * document. Returns the detach, which leaves the host running: a later
   * document replaces this one, and until then events apply without wires.
   */
  attach(doc: HostDocument): () => void {
    this.doc = doc;
    // Edges are read when the flow changes, never per event: ingest keys its
    // `(source, handle) -> edge ids` index on the array's identity.
    this.edges = doc.getEdges();
    const retainLive = () => this.audio?.retain(new Set(doc.getNodes().map((node) => node.id)));
    // A Music node not in this flow must not keep playing — the runtime drops
    // the component silently, so the document is what tells us it is gone.
    retainLive();
    const offEdges = doc.onEdgesChange(() => {
      if (this.doc === doc) this.edges = doc.getEdges();
    });
    const offNodes = doc.onNodesChange(() => {
      if (this.doc === doc) retainLive();
    });
    return () => {
      offEdges();
      offNodes();
      if (this.doc !== doc) return;
      this.doc = null;
      this.edges = [];
    };
  }
}
