import type { Edge } from "@xyflow/react";

type EdgeEnds = Pick<Edge, "source" | "sourceHandle" | "target" | "targetHandle" | "selected">;

const NONE: ReadonlySet<string> = new Set();

/** NUL separator so `("ab", "c")` and `("a", "bc")` cannot collide. */
const key = (nodeId: string, handleId: string) => `${nodeId}\u0000${handleId}`;

// Keyed on the edge array's identity, like `runtime/ingest/edge-index.ts`:
// React Flow replaces the array whenever an edge (or its selection) changes,
// so every handle on the canvas shares one set per edge array.
const cache = new WeakMap<ReadonlyArray<EdgeEnds>, ReadonlySet<string>>();

/** The `(node, handle)` ends of every selected edge. */
function selectedEdgeHandles(edges: ReadonlyArray<EdgeEnds>): ReadonlySet<string> {
  const cached = cache.get(edges);
  if (cached) return cached;

  let handles: Set<string> | null = null;
  for (const edge of edges) {
    if (!edge.selected) continue;
    handles ??= new Set();
    if (edge.targetHandle != null) handles.add(key(edge.target, edge.targetHandle));
    if (edge.sourceHandle != null) handles.add(key(edge.source, edge.sourceHandle));
  }
  const result = handles ?? NONE;
  cache.set(edges, result);
  return result;
}

/** Whether a selected edge starts or ends at this handle of this node. */
export function isHandleOnSelectedEdge(
  edges: ReadonlyArray<EdgeEnds>,
  nodeId: string | null,
  handleId: string,
): boolean {
  if (nodeId === null) return false;
  const handles = selectedEdgeHandles(edges);
  return handles.size > 0 && handles.has(key(nodeId, handleId));
}
