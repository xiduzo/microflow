// Server-side exports (Node.js only - uses database)
export { YjsServer, RoomServerShuttingDown, RoomGone } from "./yjs-server";
export type { YjsServerOptions, Connection, RoomConnection, Access } from "./yjs-server";
export type { RoomStore } from "./room-store";
export { MemoryRoomStore } from "./room-store";
export { drizzleRoomStore } from "./drizzle-room-store";

export { createYjsHandler, yjsServer } from "./handler";

// Re-export client types for convenience
export { FlowDocument, upgradeLegacyNodes } from "./schema";
export type { FlowMeta, FlowNode, FlowEdge, FlowData } from "./schema";

// The plain-JSON outline of a document's nodes and edges — see `flow-preview.ts`.
export {
  FLOW_PREVIEW_VERSION,
  flowPreviewOf,
  flowPreviewOfData,
  flowPreviewOfState,
  readFlowPreview,
  type FlowPreview,
  type PreviewEdge,
  type PreviewNode,
} from "./flow-preview";

// The client/server wire contract — see `protocol.ts`.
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
  CLOSE_SERVICE_RESTART,
  CLOSE_FLOW_GONE,
  MAX_REAUTH_ATTEMPTS,
  classifyClose,
  type CloseVerdict,
  type WireAccess,
} from "./protocol";
