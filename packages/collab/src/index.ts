// Client-side exports (browser-safe)
export { FlowDocument, upgradeLegacyNodes, isValueEqual, decodeEdge, EDGE_TYPE, PRUNE_ORIGIN } from "./schema";
export type { FlowMeta, FlowNode, FlowEdge, FlowData, EdgeDefect } from "./schema";

// What a flow list carries per flow for its thumbnail — see `flow-preview.ts`.
export type { PreviewNode, PreviewEdge } from "./flow-preview";

export { SyncProvider } from "./sync-provider";
export type {
  SyncState,
  SyncProviderOptions,
  SyncProviderEvents,
  AwarenessUser,
} from "./sync-provider";

export { COLLAB_COLORS } from "./sync-provider";

// The client/server wire contract. Exported from both entry points so the
// constraint on message numbering is visible from either side.
export {
  MESSAGE_SYNC,
  MESSAGE_AWARENESS,
  MESSAGE_AUTH,
  MESSAGE_QUERY_AWARENESS,
  MESSAGE_ACK,
  CLOSE_ACCESS_DENIED,
  MESSAGE_ACCESS,
  MESSAGE_UNSAVED,
  UNSAVED_REASONS,
  type UnsavedReason,
  ACCESS_CODES,
  CLOSE_POLICY_VIOLATION,
  CLOSE_FORBIDDEN,
  CLOSE_INTERNAL_ERROR,
  CLOSE_FLOW_GONE,
  classifyClose,
  CLOSE_SERVICE_RESTART,
  MAX_REAUTH_ATTEMPTS,
  type CloseVerdict,
  type WireAccess,
} from "./protocol";
