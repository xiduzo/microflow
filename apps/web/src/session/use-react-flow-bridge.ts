import { useCallback, useEffect, useState, useSyncExternalStore } from "react";
import type { EdgeChange, NodeChange } from "@xyflow/react";
import type { FlowDocument } from "@microflow/collab";
import { ReactFlowBridge } from "./react-flow-bridge";

/**
 * Thin React adapter over `ReactFlowBridge`. Bridge is constructed once
 * per mount via `useState` lazy init (Strict Mode-safe — the state slot
 * survives the double-mount cycle), torn down on unmount.
 *
 * `doc` is the surrounding `FlowSession`'s document for the lifetime of the
 * hook. It and `readOnly` change together when the session's access does
 * (`withLiveAccess`); the bridge follows that in place, so the canvas is not
 * remounted for it.
 */
export function useReactFlowBridge(doc: FlowDocument, options: { readOnly?: boolean } = {}) {
  const [bridge] = useState(() => new ReactFlowBridge(doc, options));
  const readOnly = options.readOnly ?? false;

  useEffect(() => bridge.setAccess(doc, readOnly), [bridge, doc, readOnly]);
  useEffect(() => () => bridge.destroy(), [bridge]);

  const snapshot = useSyncExternalStore(bridge.subscribe, bridge.getSnapshot);

  const onNodesChange = useCallback(
    (changes: NodeChange[]) => bridge.applyNodeChanges(changes),
    [bridge],
  );
  const onEdgesChange = useCallback(
    (changes: EdgeChange[]) => bridge.applyEdgeChanges(changes),
    [bridge],
  );

  return {
    nodes: snapshot.nodes,
    edges: snapshot.edges,
    onNodesChange,
    onEdgesChange,
  };
}
