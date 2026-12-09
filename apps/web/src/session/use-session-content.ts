import { useSyncExternalStore } from "react";
import { sessionContent, type FlowSession } from "./flow-session";

/**
 * Whether `session`'s document holds the flow yet (see `sessionContent`).
 * Always `true` for a local flow; for a cloud flow, `false` until the copy on
 * this device, a server snapshot or the room's sync has filled it.
 */
export function useSessionContent(session: FlowSession): boolean {
  const store = sessionContent(session);
  return useSyncExternalStore(store.subscribe, store.getSnapshot);
}
