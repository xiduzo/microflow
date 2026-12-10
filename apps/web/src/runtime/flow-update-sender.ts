import type { FlowUpdate } from "@/lib/bindings/FlowUpdate";
import { FlowMirror, type FlowSync } from "./flow-sync";

export type DispatchedBroker = {
  id: string;
  name: string;
  url: string;
  username?: string;
  password?: string;
};

export type DispatchedProvider = {
  id: string;
  name: string;
  base_url: string;
  api_key: string;
};

/**
 * Payload sent to either runtime host: one `FlowSync` (a snapshot, or a delta
 * on the version the runtime holds — ADR-0005) plus, for the desktop, the
 * brokers the flow needs and the LLM providers. The browser resolves cloud
 * config live from its stores (`CloudDeps`), so only the sync crosses there.
 */
export type FlowDispatch = {
  sync: FlowSync;
  brokers: DispatchedBroker[];
  providers: DispatchedProvider[];
};

/** A send's outcome. `resync`: the runtime refused a delta built on another
 *  version, and wants the whole flow. */
export type SendResult = { ok: true } | { ok: false; error: string; resync?: boolean };

/**
 * Transport abstraction for `FlowDispatch` payloads.
 *
 * Production: `TauriFlowUpdateSender` (lives in its own file so tests can
 * import `RecordingFlowUpdateSender` without pulling Tauri / env into the
 * bundle). Mirrors the
 * [`RemoteSyncAdapter` / `RecordingSyncAdapter`](./sync-adapter.ts)
 * production-vs-recording discipline from ADR-0025.
 */
export interface FlowUpdateSender {
  send(dispatch: FlowDispatch): Promise<SendResult>;
}

/** One recorded send: what crossed, and the flow the runtime holds after it. */
export type RecordedDispatch = FlowDispatch & Pick<FlowUpdate, "nodes" | "edges">;

/**
 * A sender that plays the runtime: it keeps the flow the syncs describe, and
 * refuses a delta built on another version as a runtime does.
 */
export class RecordingFlowUpdateSender implements FlowUpdateSender {
  readonly sent: RecordedDispatch[] = [];
  readonly runtime = new FlowMirror();
  private scriptedErrors: string[] = [];

  /** Push a scripted error onto the queue; the next `send(...)` will fail
   *  without reaching the runtime. */
  scriptError(message: string): void {
    this.scriptedErrors.push(message);
  }

  async send(dispatch: FlowDispatch): Promise<SendResult> {
    const error = this.scriptedErrors.shift();
    const applied = error === undefined ? this.runtime.apply(dispatch.sync) : null;
    this.sent.push({ ...dispatch, ...this.runtime.toUpdate() });
    if (error !== undefined) return { ok: false, error };
    if (applied && !applied.ok) return { ok: false, error: applied.error, resync: true };
    return { ok: true };
  }
}
