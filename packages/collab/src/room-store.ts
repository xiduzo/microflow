import * as Y from "yjs";
import type { FlowPreview } from "./flow-preview";

/**
 * Persistence seam for Yjs rooms.
 *
 * `YjsServer` holds rooms, awareness and the debounce policy; where the
 * document actually lives sits behind this interface. Two adapters satisfy
 * it: `drizzleRoomStore` in production (see `drizzle-room-store.ts`, which
 * is the only file in this package that touches the database) and
 * `MemoryRoomStore` in tests.
 */
export type RoomStore = {
  /** The persisted document state, or `null` for a room that has never been saved. */
  load(flowId: string): Promise<Uint8Array | null>;
  /**
   * Merge `state` into the persisted state for `flowId` — never replace it.
   *
   * Two rooms can hold the same flow: the old and new instance overlap during
   * a deploy, and the old one's final save can land after the new one has
   * accepted edits. A replace would erase those edits. A merge cannot: Yjs
   * updates are commutative and idempotent, so the store converges on the
   * union whatever order saves land in. See `mergeDocumentStates`.
   *
   * A room passes `hint` so the usual save skips the merge (see `SaveHint`);
   * a caller without one (`YjsServer.writeMeta`) always merges.
   */
  save(flowId: string, state: Uint8Array, hint?: SaveHint): Promise<void>;
};

/**
 * What a room knows about the state it saves, so the store can skip work.
 *
 * Merging means decoding the stored document and the incoming one into a
 * scratch doc and encoding the union: tens of milliseconds for a large flow,
 * on the event loop every socket on the instance shares. It is only needed
 * when something else wrote the document since the room last read or wrote
 * it. `basis` says what the room last read or wrote; when the store still
 * holds exactly those bytes, `state` already contains everything stored and
 * is the union as it is (see `unionOfStates`).
 */
export type SaveHint = {
  /**
   * Stored bytes the room's doc is known to contain: the state it loaded, or
   * the state of its last successful save. `null` for a room that loaded
   * nothing.
   */
  basis: Uint8Array | null;
  /**
   * `state`'s outline, read from the live doc in the same synchronous step
   * that encoded `state`, so the two describe one document. Used only when
   * `state` is written as it is; a merged state's outline is read from the
   * merge.
   */
  preview: FlowPreview | null;
};

/**
 * The state to store when `incoming` is saved over `stored`, and whether it
 * took a merge.
 *
 * Without a merge when `stored` is byte for byte the `basis` of the save:
 * nothing else wrote the document since the room read or wrote those bytes,
 * and `incoming` was encoded from a doc that contains them. Any other writer
 * (another instance's room, a rename with no room loaded) changes the bytes,
 * and the save merges as it would without a hint.
 */
export function unionOfStates(
  stored: Uint8Array | null,
  incoming: Uint8Array,
  hint?: SaveHint,
): { state: Uint8Array; merged: boolean } {
  if (hint && sameBytes(stored, hint.basis)) return { state: incoming, merged: false };
  if (!stored || stored.byteLength === 0) return { state: incoming, merged: false };
  return { state: mergeDocumentStates(stored, incoming), merged: true };
}

function sameBytes(a: Uint8Array | null, b: Uint8Array | null): boolean {
  if (!a || a.byteLength === 0) return !b || b.byteLength === 0;
  if (!b || a.byteLength !== b.byteLength) return false;
  return Buffer.from(a.buffer, a.byteOffset, a.byteLength).equals(
    Buffer.from(b.buffer, b.byteOffset, b.byteLength),
  );
}

/**
 * The union of two document states, re-encoded through a scratch doc so the
 * result is as compact as a fresh `encodeStateAsUpdate` (deleted content is
 * garbage-collected rather than carried forward from either side).
 */
export function mergeDocumentStates(stored: Uint8Array | null, incoming: Uint8Array): Uint8Array {
  if (!stored || stored.byteLength === 0) return incoming;
  const doc = new Y.Doc();
  try {
    Y.applyUpdate(doc, stored);
    Y.applyUpdate(doc, incoming);
    return Y.encodeStateAsUpdate(doc);
  } finally {
    doc.destroy();
  }
}

/**
 * In-memory `RoomStore`. Mirrors the `RecordingSyncAdapter` / `TestIoLoop`
 * discipline: it records what the room asked it to do so tests can assert on
 * persistence without a database. Saves merge, as the production store does,
 * and skip the merge on the same `SaveHint` it does.
 */
export class MemoryRoomStore implements RoomStore {
  private readonly states = new Map<string, Uint8Array>();
  /**
   * Every `save` in order, as sent — length is the number of persists that
   * happened. `merged` says whether it took a merge (see `unionOfStates`).
   */
  readonly saves: Array<{ flowId: string; state: Uint8Array; merged: boolean }> = [];

  constructor(seed?: Record<string, Uint8Array>) {
    for (const [flowId, state] of Object.entries(seed ?? {})) {
      this.states.set(flowId, state);
    }
  }

  async load(flowId: string): Promise<Uint8Array | null> {
    return this.states.get(flowId) ?? null;
  }

  async save(flowId: string, state: Uint8Array, hint?: SaveHint): Promise<void> {
    const union = unionOfStates(this.states.get(flowId) ?? null, state, hint);
    this.states.set(flowId, union.state);
    this.saves.push({ flowId, state, merged: union.merged });
  }
}
