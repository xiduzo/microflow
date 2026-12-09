import { FlowDocument, type FlowEdge, type FlowNode } from "./schema";

/**
 * A flow's nodes and edges as plain JSON, kept next to the encoded document
 * (`flow.preview`) so a reader that only draws the flow never decodes Yjs.
 *
 * It carries each node's `data`: the overview's thumbnails render the real
 * node components, which read their label, icon and configuration from it.
 */
export type FlowPreview = { v: typeof FLOW_PREVIEW_VERSION; nodes: FlowNode[]; edges: FlowEdge[] };

/** Bump when the shape changes: readers recompute a preview of another version. */
export const FLOW_PREVIEW_VERSION = 1;

/** The preview of an open document. */
export function flowPreviewOf(document: FlowDocument): FlowPreview {
  const { nodes, edges } = document.getFlowData();
  return { v: FLOW_PREVIEW_VERSION, nodes, edges };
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
