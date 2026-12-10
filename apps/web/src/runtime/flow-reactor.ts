// The browser flow reactor: the host loop around the wasm `FlowRuntime`.
//
// The desktop runs the flow engine on a background thread and emits
// `component-event`s over Tauri IPC (see runtime/desktop-runtime-host.ts). In the
// browser the same engine runs in wasm (microflow-runtime-wasm) and THIS module
// is its host: it owns the board connection + the wasm runtime, feeds inbound
// Web Serial bytes in, writes the runtime's outbound bytes back, arms/cancels
// `setTimeout`s for the runtime's timer wakeups, and pushes emitted component
// events into the very same UI stores the desktop path feeds. So the canvas
// (node values + edge signals) renders identically on both platforms.
//
// The cloud half (LLM/MQTT/Figma) lives in its own {@link CloudPerformer} — the
// browser twin of the desktop `CloudPerformer` (ADR-0009). The reactor stays the
// serial loop + `EffectsSink`: it delegates cloud requests + subscription
// reconcile to the performer, and wires the two runtime re-entry points (an LLM
// result, an inbound broker message) as callbacks the performer calls back into.

import type { FlowEdge } from "@/lib/bindings/FlowEdge";
import type { FlowUpdate as FlowUpdateShape } from "@/lib/bindings/FlowUpdate";
import type { FlowSync } from "@/runtime/flow-sync";
import { applyComponentEvent } from "@/runtime/event-ingest";
import { createFlowRuntime, figmaAnnounceActions, type Effects } from "@/runtime/wasm";
import {
  RuntimeBridge,
  type FlowRuntimeCalls,
  type RuntimeFault,
} from "./runtime-bridge";
import { CloudPerformer, type CloudDeps, type MqttClientFactory } from "@/cloud/cloud-performer";
import { MidiPerformer } from "./midi/midi-performer";
import { AudioPerformer, audioSourcesOf } from "@/runtime/audio/audio-performer";
import {
  applyEffects,
  type CloudRequest,
  type ComponentEvent,
  type EffectsSink,
  type NodeDiagnostic,
  type Wakeup,
} from "./effects-sink";
import { useNodeDiagnosticsStore } from "@/nodes/live/node-diagnostics";
import type { BoardConnection } from "@/board/web-serial";

// Re-exported so the board controller keeps importing `CloudDeps` from here; the
// type now lives with the performer that consumes it.
export type { CloudDeps };

/** Whether {@link FlowReactor.applyFlow} reached a live runtime. The same shape
 *  as the dispatcher's `SendResult`. */
export type FlowApplyResult = { ok: true } | { ok: false; error: string; resync?: boolean };

/** Optional wiring for {@link FlowReactor.attach}. */
export type AttachOptions = {
  /** Called once when the wasm engine dies (a Rust panic traps the module). The
   *  board is still connected at the transport level, but no flow will run
   *  again on this runtime — the host surfaces it and stops. */
  onEngineFault?: (message: string) => void;
  /** Use this runtime instead of loading the wasm module. The injection seam
   *  the fault tests drive; production leaves it unset. */
  runtime?: FlowRuntimeCalls;
  /** Open broker connections with these clients instead of `mqtt.js`. The
   *  seam the announce tests drive; production leaves it unset. */
  mqttClients?: MqttClientFactory;
};

const now = (): number =>
  typeof performance !== "undefined" ? performance.now() : Date.now();

/**
 * Drives a wasm `FlowRuntime` for one connected board. Create with
 * {@link FlowReactor.attach} after a board is up; feed it the live flow via
 * {@link applyFlow} and raw bytes via {@link feedBytes}; {@link dispose} on
 * teardown.
 */
export class FlowReactor implements EffectsSink {
  /** The one crossing into wasm (ADR-0017) — no call site touches the runtime
   *  directly, so a Rust fault surfaces as a {@link RuntimeFault} here instead
   *  of unwinding into the serial read loop or a timer callback. */
  private bridge: RuntimeBridge | null = null;
  private readonly timers = new Map<number, ReturnType<typeof setTimeout>>();
  /** The cloud half (LLM/MQTT/Figma), lifted out of this class (ADR-0009). The
   *  reactor supplies the two runtime re-entry seams the performer needs. */
  private readonly cloudPerformer: CloudPerformer;
  /** The MIDI half (Web MIDI): the browser twin of the desktop `MidiManager`.
   *  It moves bytes; the runtime says which ports are wanted and which nodes
   *  hear a message. */
  private readonly midiPerformer: MidiPerformer;
  /** Host speaker playback (the `Music` node). Shared with the desktop host,
   *  which forwards the same requests into the webview. */
  private readonly audioPerformer: AudioPerformer;
  /** `Music` node id -> its records' sources (data URLs), kept from the last
   *  {@link applyFlow}: the files are far too big to ride in an effects turn, so
   *  the runtime sends the node id + a record index and the host resolves the
   *  source. */
  private readonly audioSources = new Map<string, string[]>();
  /** Edges of the flow the runtime is executing — kept from the last
   *  {@link applyFlow} so `dispatchEvent` routes component events onto exactly
   *  the wires the runtime fired them across. */
  private edges: FlowEdge[] = [];
  private disposed = false;
  /** Ends the watch on the page's `pagehide`/`pageshow`. */
  private unwatchPage: () => void = () => {};
  private writeFailed = false;
  /** The first fault reported since `applyFlow` cleared it, read back as its
   *  verdict. The first: what a fault sets off (a host tearing the reactor
   *  down inside the call) may report more, and the user is to see the cause. */
  private lastFault: RuntimeFault | null = null;

  private constructor(
    /** The board this flow drives, or `null` when there is none: the software
     *  half of a flow (Hotkey, Interval, Llm, Mqtt, Midi, …) runs perfectly well
     *  without hardware, and refusing to run it left the whole flow dead in the
     *  browser until a board was plugged in. Outbound Firmata bytes have nowhere
     *  to go and are dropped. */
    private readonly connection: BoardConnection | null,
    cloud: CloudDeps | null,
    private readonly onEngineFault: ((message: string) => void) | undefined,
    mqttClients: MqttClientFactory | undefined,
  ) {
    this.cloudPerformer = new CloudPerformer(
      cloud,
      // LLM result re-entry: inject on the node's handle and apply the cascade it
      // drives (mirrors the desktop `ActorMsg::Inject` → `inject_event`).
      (source, handle, value) => {
        this.applyTurn(this.bridge?.injectEvent(source, handle, value, now()));
      },
      // Inbound broker message re-entry: route to the subscribe node and apply
      // (mirrors the desktop `ActorMsg::Deliver` → `deliver_message`).
      (nodeId, topic, payload) => {
        this.applyTurn(this.bridge?.deliverMessage(nodeId, topic, payload, now()));
      },
      // Figma handshake policy: core's `figma_announce_actions` via the wasm
      // binding, so the browser announces identically to the desktop host. It
      // crosses the bridge like every call into the module (ADR-0017): a
      // module that trapped is not asked, and nothing new is announced then.
      // What Studio says when it leaves was asked for when it announced, so
      // the goodbyes the teardown after an engine fault says need no module.
      (prev, next) => this.bridge?.figmaAnnounce(() => figmaAnnounceActions(prev, next)) ?? [],
      mqttClients,
    );
    this.midiPerformer = new MidiPerformer({
      // A dead or missing runtime listens to nothing.
      listens: () => this.bridge?.listensToMidi() ?? false,
      wantsInput: (portName) => this.bridge?.wantsMidiInput(portName) ?? false,
      deviceMatches: (portName, deviceName) =>
        this.bridge?.midiDeviceMatches(portName, deviceName) ?? false,
      // Inbound message re-entry (mirrors the desktop `ActorMsg::MidiMessage` →
      // `dispatch_midi_message`).
      message: (portName, bytes) => {
        this.applyTurn(this.bridge?.midiMessage(portName, bytes, now()));
      },
    });
    this.audioPerformer = new AudioPerformer(
      (nodeId, track) => this.audioSources.get(nodeId)?.[track],
      // A track that ends on its own stops the node the same way a wire would.
      (nodeId) => {
        this.dispatchToNode(nodeId, "stop", false);
      },
    );
  }

  /** Instantiate the wasm runtime and seed its pin table from the detection
   *  session's discovered capabilities (so inbound decode + analog math work).
   *  `cloud` supplies the provider/broker lookups cloud nodes need; omit it and
   *  cloud requests are logged and skipped. */
  static async attach(
    connection: BoardConnection | null,
    cloud?: CloudDeps,
    options: AttachOptions = {},
  ): Promise<FlowReactor> {
    // The runtime first: a reactor watches the broker settings from the moment
    // it exists (its cloud performer does), and one whose engine failed to load
    // would never be disposed.
    const runtime = options.runtime ?? (await createFlowRuntime());
    const reactor = new FlowReactor(
      connection,
      cloud ?? null,
      options.onEngineFault,
      options.mqttClients,
    );
    reactor.bridge = new RuntimeBridge(runtime, (fault) => {
      reactor.handleFault(fault);
    });
    // A missing pin seed is survivable (inbound decode degrades); the bridge
    // reports it and the reactor still attaches.
    // No board means no pin table: the runtime keeps its empty one, inbound
    // decode has nothing to decode, and the software nodes run as usual.
    // The seed is the link's snapshot from the instant the handshake completed;
    // every byte after it is replayed by the link once this reactor attaches,
    // so seed + replay is exactly what the detection codec saw (ADR-0018).
    reactor.bridge.setPins(connection?.pinSeed ?? "[]");
    reactor.watchPage();
    return reactor;
  }

  /** The version of the last sync applied, so `applyFlow` can go one past it. */
  private syncedVersion = 0;

  /** Apply a whole flow (the core `FlowUpdate` shape) as a snapshot one
   *  version past the last sync. */
  applyFlow(flow: FlowUpdateShape): FlowApplyResult {
    return this.applySync({ kind: "snapshot", version: this.syncedVersion + 1, flow }, flow);
  }

  /** Apply one flow sync (ADR-0005; the bridge owns its serialisation across
   *  the wasm crossing). `flow` is the whole flow the sync leaves — its edges
   *  animate the wires an event leaves by. Reports whether the runtime took
   *  it, so the dispatcher's retry policy sees a rejected or dead runtime
   *  instead of a blanket success, and a delta on another version as a
   *  `resync`. */
  applySync(sync: FlowSync, flow: { getEdges(): FlowEdge[] } | FlowUpdateShape): FlowApplyResult {
    if (this.disposed) return { ok: false, error: "the flow runtime was shut down" };
    this.lastFault = null;
    const reply = this.bridge?.syncFlow(sync, now());
    // Taken before `reconcile`, whose own faults are not this update's verdict.
    // (Set by `handleFault` from inside the bridge call, hence the widening.)
    const fault = this.lastFault as RuntimeFault | null;
    if (reply?.kind === "resync") return { ok: false, error: reply.message, resync: true };

    this.edges = "getEdges" in flow ? flow.getEdges() : flow.edges;
    this.syncedVersion = sync.version;
    if (sync.kind === "snapshot") this.audioSources.clear();
    const removed = sync.kind === "snapshot" ? [] : sync.removedNodes;
    for (const id of removed) this.audioSources.delete(id);
    for (const node of sync.kind === "snapshot" ? sync.flow.nodes : sync.nodes) {
      const sources = audioSourcesOf(node.data);
      if (sources.length > 0) this.audioSources.set(node.id, sources);
      else this.audioSources.delete(node.id);
    }
    // A deleted (or re-pointed) Music node must not keep playing.
    this.audioPerformer.retain(this.audioSources);
    this.applyTurn(reply?.effects);
    this.reconcile();
    if (reply !== undefined) return { ok: true };
    // The bridge already classified and surfaced the fault (ADR-0017); this
    // only carries its message back to the caller.
    return { ok: false, error: fault?.message ?? "the flow runtime is not running" };
  }

  /** Deliver one host-originated value to a node's port — the browser twin of
   *  the desktop `component_call` path. The runtime owns all routing from
   *  there. */
  dispatchToNode(nodeId: string, port: string, value: unknown): void {
    this.applyTurn(this.bridge?.dispatch(nodeId, port, value, now()));
  }

  /** A hotkey was pressed or released — the browser twin of the desktop
   *  actor's `ActorMsg::Key`. The runtime decides which nodes hear it. */
  keyEvent(accelerator: string, pressed: boolean): void {
    this.applyTurn(this.bridge?.keyEvent(accelerator, pressed, now()));
  }

  /** Feed raw inbound serial bytes (from the Web Serial read loop). */
  feedBytes(bytes: Uint8Array): void {
    this.applyTurn(this.bridge?.feedBytes(bytes, now()));
  }

  /** Tear down: cancel every pending timer, tear down the cloud performer (abort
   *  in-flight cloud calls + end broker connections), the MIDI and audio
   *  performers, and drop the runtime. Every step runs, whatever the ones
   *  before it threw: a teardown that fails half-way must not leave a track
   *  playing or a runtime that can still be called. */
  dispose(): void {
    this.disposed = true;
    this.unwatchPage();
    for (const handle of this.timers.values()) clearTimeout(handle);
    this.timers.clear();
    try {
      this.cloudPerformer.dispose();
    } finally {
      try {
        this.midiPerformer.dispose();
      } finally {
        try {
          this.audioPerformer.dispose();
        } finally {
          this.bridge?.dispose();
          this.bridge = null;
        }
      }
    }
  }

  /**
   * Tell the design-tool plugins Studio left when the page goes away, as no
   * teardown runs then: a closed tab, a reload, a navigation away
   * (`pagehide`). What is said reaches the broker if the socket gets it out
   * before the page is gone, which is up to the browser; when it does not, the
   * broker publishes the link's will, the goodbye of the first Bridge ID
   * announced there. A tab that crashes or is killed fires no event and is
   * left to the will. A page restored from
   * the back/forward cache (`pageshow` with `persisted`) announces again.
   * Where there are no such events nothing is watched.
   */
  private watchPage(): void {
    const page = globalThis as Partial<Pick<typeof globalThis, "addEventListener" | "removeEventListener">>;
    if (page.addEventListener === undefined || page.removeEventListener === undefined) return;
    const hide = () => this.cloudPerformer.leave();
    const show = (event: Event) => {
      if ((event as PageTransitionEvent).persisted) this.cloudPerformer.rejoin();
    };
    page.addEventListener("pagehide", hide);
    page.addEventListener("pageshow", show);
    this.unwatchPage = () => {
      page.removeEventListener?.("pagehide", hide);
      page.removeEventListener?.("pageshow", show);
    };
  }

  /** Apply one turn's effects in the canonical order (ADR-0008). The order
   *  lives in {@link applyEffects} (mirroring the Rust `Effects::apply`); this
   *  reactor is the `EffectsSink` supplying the browser primitives below. A
   *  faulted turn yields `undefined` — already classified and surfaced by
   *  {@link handleFault} — and is simply dropped. */
  private applyTurn(effects: Effects | undefined): void {
    if (this.disposed || effects === undefined) return;
    applyEffects(effects, this);
  }

  /**
   * Route one wasm fault to the surface that fits it (ADR-0017).
   *
   * - `engineBroken` → the board-level error state, via the host callback. The
   *   engine is gone, so this is not one node's problem; the host stops driving
   *   a corpse rather than retrying forever.
   * - `badInput` with a node → that node's diagnostic badge, the same surface
   *   the runtime's own `node_diagnostics` effect uses.
   * - `badInput` without a node → the console. `feedBytes`/`updateFlow` belong
   *   to no single node, and pinning the badge on an arbitrary one would lie.
   * - `disposed` → the console only. The fault that closed the bridge was
   *   already surfaced; a badge here would blame a node for a dead engine.
   */
  private handleFault(fault: RuntimeFault): void {
    this.lastFault ??= fault;
    if (fault.kind === "engineBroken") {
      console.error(`[flow-reactor] wasm engine fault in ${fault.op}:`, fault.message);
      this.onEngineFault?.(`The flow engine stopped: ${fault.message}`);
      return;
    }
    if (fault.kind === "badInput" && fault.node !== null) {
      this.reportDiagnostic({ node: fault.node, level: "error", message: fault.message, origin: "runtime" });
      return;
    }
    console.warn(`[flow-reactor] ${fault.op} ${fault.kind}:`, fault.message);
  }

  /** Reconcile the runtime's subscriber wirings into the cloud performer's live
   *  WSS subscriptions after every `applyFlow`. The collapse + winner-selection is
   *  core policy (`reconcile_desired`); the wasm binding hands back an
   *  already-reconciled desired set (one per topic), which the performer diffs
   *  against its live set. The MIDI performer then re-reads which inputs the
   *  new flow wants. */
  private reconcile(): void {
    if (this.disposed) return;
    const reconciled = this.bridge?.reconcileSubscriptions();
    if (reconciled === undefined) return;
    this.cloudPerformer.reconcile(reconciled);
    this.midiPerformer.reconcile();
  }

  // --- EffectsSink: the browser platform primitives (ADR-0008) ---------------

  writeBytes(bytes: number[]): void {
    // Nothing to write to without a board. The node that produced these bytes
    // already says it needs hardware (its "desktop only" badge, or the sidebar's
    // "Connect board"), so this stays quiet rather than logging per turn.
    if (this.connection === null) return;
    void this.connection.write(Uint8Array.from(bytes)).catch((error: unknown) => {
      // The link already turned `lost` and told the board controller, which
      // closes the port, reports `disconnected` and retries. All that is left
      // here is not to raise an unhandled rejection — and not to log once per
      // turn until this reactor is disposed.
      if (this.writeFailed) return;
      this.writeFailed = true;
      console.warn("[flow-reactor] write failed; the board link is down:", error);
    });
  }

  cancelWakeup(id: number): void {
    const handle = this.timers.get(id);
    if (handle !== undefined) {
      clearTimeout(handle);
      this.timers.delete(id);
    }
  }

  armWakeup(wakeup: Wakeup): void {
    const handle = setTimeout(() => {
      this.timers.delete(wakeup.id);
      // Nothing here may throw: a timer callback has no caller to catch it. The
      // bridge is what makes that true (ADR-0017).
      this.applyTurn(this.bridge?.wake(wakeup.nodeId, wakeup.method, now()));
    }, wakeup.delayMs);
    this.timers.set(wakeup.id, handle);
  }

  /** Perform a cloud node's outbound call (ADR-0009) by delegating to the
   *  {@link CloudPerformer}, which owns the MQTT/LLM services + the in-flight LLM
   *  task table. The ordering (cloud before UI events) is fixed by
   *  {@link applyEffects}; this just supplies the primitive. */
  performCloud(request: CloudRequest): void {
    // MIDI is host-peripheral I/O, not a network call — the MidiPerformer owns
    // it (mirrors the desktop actor intercepting `MidiSend` before delegating).
    if (request.kind === "midiSend") {
      this.midiPerformer.send(request.deviceName, request.bytes);
      return;
    }
    // Audio is host-peripheral too — the speakers, not the network.
    if (request.kind === "audioPlay") {
      this.audioPerformer.play(request.source, request.track, request.volume, request.loop);
      return;
    }
    if (request.kind === "audioStop") {
      this.audioPerformer.stop(request.source);
      return;
    }
    this.cloudPerformer.perform(request);
  }

  dispatchEvent(event: ComponentEvent): void {
    applyComponentEvent(event, this.edges);
  }

  reportDiagnostic(diagnostic: NodeDiagnostic): void {
    useNodeDiagnosticsStore.getState().apply(diagnostic);
  }
}
