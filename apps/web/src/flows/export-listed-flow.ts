// What Export on the overview downloads. The list carries each flow's outline
// only (`flow.list`), so exporting reads the one flow it exports: the device's
// own document for the local flow, the flow's current document from the
// server (`flow.get`) for a cloud flow.

import { FlowDocument, type FlowData } from "@microflow/collab";

export type ListedFlow = { id: string; role: "owner" | "editor" | "viewer" | "local" };

export type ListedFlowSources = {
  /** The local flow's nodes and edges, from this device. */
  loadLocal: () => Promise<FlowData>;
  /** A cloud flow as `flow.get` returns it: its document, base64-encoded. */
  openCloud: (flowId: string) => Promise<{ ydocBase64: string | null }>;
};

/** The nodes and edges of the encoded document; none when there is no document. */
export function flowDataOfEncoded(ydocBase64: string | null): FlowData {
  if (!ydocBase64) return { nodes: [], edges: [] };
  const document = FlowDocument.decode(Uint8Array.from(atob(ydocBase64), (c) => c.charCodeAt(0)));
  try {
    return document.getFlowData();
  } finally {
    document.destroy();
  }
}

/** The full nodes and edges of a flow on the overview, read from its document. */
export async function listedFlowData(
  flow: ListedFlow,
  sources: ListedFlowSources,
): Promise<FlowData> {
  if (flow.role === "local") return sources.loadLocal();
  const opened = await sources.openCloud(flow.id);
  return flowDataOfEncoded(opened.ydocBase64);
}
