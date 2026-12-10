import type * as Y from "yjs";
import { FlowDocument, type FlowData } from "./schema";

/**
 * A flow's outline as plain JSON, kept next to the encoded document
 * (`flow.preview`) so a reader that only draws the flow never decodes Yjs.
 *
 * It holds what a schematic thumbnail draws, boxes and wires, and nothing a
 * node is configured with: each node's id, position and stored size (whole
 * pixels), each edge's two ends. Anything that needs a node's type or
 * configuration (export, the editor) reads the document.
 */
export type FlowPreview = { v: typeof FLOW_PREVIEW_VERSION; nodes: PreviewNode[]; edges: PreviewEdge[] };

/**
 * A node as a thumbnail draws it. A `FlowNode` is one too, so a full flow can
 * be drawn the same way. `width`/`height` are present only when the node has
 * a stored size (it was resized); otherwise the drawing picks one.
 */
export type PreviewNode = {
  id: string;
  position: { x: number; y: number };
  width?: number;
  height?: number;
};

/** An edge as a thumbnail draws it: the ids of the nodes at its two ends. */
export type PreviewEdge = { source: string; target: string };

/** Bump when the shape changes: readers recompute a preview of another version. */
export const FLOW_PREVIEW_VERSION = 2;

const whole = (value: number) => Math.round(value);

/** The outline of a flow's nodes and edges. */
export function flowPreviewOfData({ nodes, edges }: FlowData): FlowPreview {
  return {
    v: FLOW_PREVIEW_VERSION,
    nodes: nodes.map((node) => {
      const outline: PreviewNode = {
        id: node.id,
        position: { x: whole(node.position.x), y: whole(node.position.y) },
      };
      if (node.width !== undefined) outline.width = whole(node.width);
      if (node.height !== undefined) outline.height = whole(node.height);
      return outline;
    }),
    edges: edges.map((edge) => ({ source: edge.source, target: edge.target })),
  };
}

/** The preview of an open document. */
export function flowPreviewOf(document: FlowDocument): FlowPreview {
  return flowPreviewOfData(document.getFlowData());
}

/**
 * The preview of a doc held elsewhere (a live room's), read in place: no
 * encode, no decode, and the doc is left as it was. A doc that cannot be read
 * as a flow has none (`null`).
 */
export function flowPreviewOfDoc(doc: Y.Doc): FlowPreview | null {
  let document: FlowDocument | undefined;
  try {
    document = new FlowDocument(doc);
    return flowPreviewOf(document);
  } catch {
    return null;
  } finally {
    document?.detach();
  }
}

/**
 * The preview of an encoded document state. A state that cannot be read has
 * none (`null`), so the caller stores nothing rather than an empty flow.
 */
export function flowPreviewOfState(state: Uint8Array | null | undefined): FlowPreview | null {
  if (!state || state.byteLength === 0) return null;
  let document: FlowDocument | undefined;
  try {
    document = FlowDocument.decode(state);
    return flowPreviewOf(document);
  } catch {
    return null;
  } finally {
    document?.destroy();
  }
}

/** `stored` as a preview this code can read, or `null` (absent, or another version). */
export function readFlowPreview(stored: unknown): FlowPreview | null {
  if (typeof stored !== "object" || stored === null) return null;
  const preview = stored as Partial<FlowPreview>;
  if (preview.v !== FLOW_PREVIEW_VERSION) return null;
  if (!Array.isArray(preview.nodes) || !Array.isArray(preview.edges)) return null;
  return preview as FlowPreview;
}
