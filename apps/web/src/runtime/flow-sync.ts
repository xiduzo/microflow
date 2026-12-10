// The editor's half of flow sync (ADR-0005): the wire shapes, the key an edge
// is known by, and `FlowMirror` — the whole flow as a chain of syncs leaves
// it. Core's `flow_sync` module is the other half; the two agree on identity
// (a node by `id`, an edge by `edgeKey`) and on order (a changed node or edge
// keeps its place, a new one goes last, a snapshot sets the order).

import type { FlowEdge } from "@/lib/bindings/FlowEdge";
import type { FlowNode } from "@/lib/bindings/FlowNode";
import type { FlowSync } from "@/lib/bindings/FlowSync";
import type { FlowUpdate } from "@/lib/bindings/FlowUpdate";

export type { FlowSync };

/** Every runtime refusal of a delta built on another version starts with
 *  this (core's `flow_sync::RESYNC_PREFIX`), on both hosts. The answer to it
 *  is a snapshot. */
export const RESYNC_PREFIX = "flow version mismatch";

export function isResyncError(error: string): boolean {
  return error.startsWith(RESYNC_PREFIX) || error.includes(`: ${RESYNC_PREFIX}`);
}

/** The key an edge is known by: its id, or its four endpoints (core's
 *  `edge_key`). */
export function edgeKey(edge: FlowEdge): string {
  return (
    edge.id ??
    `${edge.source}\u001f${edge.sourceHandle}\u001f${edge.target}\u001f${edge.targetHandle}`
  );
}

/**
 * A flow kept up to date by applying the syncs sent to a runtime — what a host
 * replays into a runtime it starts later, and what a test reads to see the
 * flow a chain of deltas describes.
 */
export class FlowMirror {
  private held: number | null = null;
  private readonly nodes = new Map<string, FlowNode>();
  private readonly edges = new Map<string, FlowEdge>();
  private nodeList: FlowNode[] | null = null;
  private edgeList: FlowEdge[] | null = null;

  /** The version held; `null` before the first snapshot. */
  get version(): number | null {
    return this.held;
  }

  /** Apply one sync. A delta on another version is refused and changes
   *  nothing, as the runtime refuses it. */
  apply(sync: FlowSync): { ok: true } | { ok: false; error: string } {
    if (sync.kind === "snapshot") {
      this.nodes.clear();
      this.edges.clear();
      for (const node of sync.flow.nodes) this.nodes.set(node.id, node);
      for (const edge of sync.flow.edges) this.edges.set(edgeKey(edge), edge);
      this.nodeList = null;
      this.edgeList = null;
      this.held = sync.version;
      return { ok: true };
    }
    if (this.held !== sync.base) {
      return {
        ok: false,
        error: `${RESYNC_PREFIX}: holding ${this.held ?? "no flow"}, the update was built on ${sync.base}`,
      };
    }
    if (sync.nodes.length > 0 || sync.removedNodes.length > 0) this.nodeList = null;
    if (sync.edges.length > 0 || sync.removedEdges.length > 0) this.edgeList = null;
    for (const id of sync.removedNodes) this.nodes.delete(id);
    for (const node of sync.nodes) this.nodes.set(node.id, node);
    for (const key of sync.removedEdges) this.edges.delete(key);
    for (const edge of sync.edges) this.edges.set(edgeKey(edge), edge);
    this.held = sync.version;
    return { ok: true };
  }

  /** The nodes, in order. The same array until the nodes change. */
  getNodes(): FlowNode[] {
    this.nodeList ??= [...this.nodes.values()];
    return this.nodeList;
  }

  /** The edges, in order. The same array until the edges change. */
  getEdges(): FlowEdge[] {
    this.edgeList ??= [...this.edges.values()];
    return this.edgeList;
  }

  toUpdate(): FlowUpdate {
    return { nodes: this.getNodes(), edges: this.getEdges() };
  }

  /** The held flow as a snapshot at the held version; `null` before the first. */
  toSnapshot(): FlowSync | null {
    if (this.held === null) return null;
    return { kind: "snapshot", version: this.held, flow: this.toUpdate() };
  }
}
