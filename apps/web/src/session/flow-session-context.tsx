import { createContext, useMemo, useSyncExternalStore, type ReactNode } from "react";
import { withLiveAccess, type FlowSession } from "./flow-session";

export const FlowSessionContext = createContext<FlowSession | null>(null);

/**
 * Provides the session as the editor should see it: when the room changes the
 * local user's access mid-session (demotion, promotion, access lost), the
 * context value becomes `withLiveAccess(session, …)`, so every consumer that
 * reads `readOnly`/`doc` from `useFlowSession()` follows without knowing why.
 *
 * Nothing is remounted for it. A consumer that keeps something built from
 * `doc` or `readOnly` must follow both: `useReactFlowBridge` hands them to its
 * bridge (`ReactFlowBridge.setAccess`), so the canvas keeps its nodes, its
 * selection and its viewport when a session that opened before the server
 * stated the user's access becomes writable.
 */
export function FlowSessionProvider({
  session,
  children,
}: {
  session: FlowSession;
  children: ReactNode;
}) {
  const { readOnly } = useSyncExternalStore(session.status.subscribe, session.status.getSnapshot);
  const live = useMemo(() => withLiveAccess(session, readOnly), [session, readOnly]);
  return <FlowSessionContext.Provider value={live}>{children}</FlowSessionContext.Provider>;
}
