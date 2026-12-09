import { useStoreApi } from "@xyflow/react";
import { useCallback } from "react";

type FlowStore = ReturnType<typeof useStoreApi>;
type InternalsUpdates = Parameters<ReturnType<FlowStore["getState"]>["updateNodeInternals"]>[0];

type Pending = { ids: Set<string>; scheduled: boolean };

// One queue per React Flow store, so two canvases on a page (the editor and a
// thumbnail) never flush each other's nodes. Keyed on the store's `getState`:
// `useStoreApi` hands every component its own wrapper object around the one
// store, and `getState` is the part of it they all share.
const queues = new WeakMap<FlowStore["getState"], Pending>();

/** `requestAnimationFrame` where it exists; a timer under test/SSR. Resolved
 *  per call, so a test's deterministic frame queue is honoured. */
const schedule = (flush: () => void) =>
  typeof requestAnimationFrame === "function" ? requestAnimationFrame(flush) : setTimeout(flush, 16);

function flush(store: FlowStore, pending: Pending) {
  pending.scheduled = false;
  const ids = pending.ids;
  pending.ids = new Set();

  const { domNode, updateNodeInternals } = store.getState();
  if (!domNode) return;

  // One pass over the rendered nodes instead of one attribute query per id.
  const updates: InternalsUpdates = new Map();
  for (const nodeElement of domNode.querySelectorAll<HTMLDivElement>(".react-flow__node")) {
    const id = nodeElement.getAttribute("data-id");
    if (id !== null && ids.has(id)) updates.set(id, { id, nodeElement, force: true });
  }
  if (updates.size > 0) updateNodeInternals(updates, { triggerFitView: false });
}

/**
 * Ask React Flow to re-measure a node's handles, so its edges re-anchor.
 *
 * React Flow measures a node when it mounts and whenever it resizes; this is
 * for the one case it cannot see — handles added, removed or moved inside a
 * node that kept its size. Requests are coalesced: however many nodes ask
 * within a frame, the store gets one `updateNodeInternals` call for all of
 * them on the next one.
 */
export function requestNodeInternals(store: FlowStore, id: string): void {
  let pending = queues.get(store.getState);
  if (!pending) {
    pending = { ids: new Set(), scheduled: false };
    queues.set(store.getState, pending);
  }
  pending.ids.add(id);
  if (pending.scheduled) return;
  pending.scheduled = true;
  const queue = pending;
  schedule(() => flush(store, queue));
}

/** {@link requestNodeInternals} bound to the surrounding React Flow store. */
export function useRequestNodeInternals(): (id: string) => void {
  const store = useStoreApi();
  return useCallback((id: string) => requestNodeInternals(store, id), [store]);
}
