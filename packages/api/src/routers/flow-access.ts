import { and, eq } from "drizzle-orm";
import { db } from "@microflow/db";
import { flow, flowCollaborator } from "@microflow/db/schema/flow";
import { grantAccess, type CollaboratorRole } from "@microflow/db/flow-invitation";
import { yjsServer, type Access } from "@microflow/collab/server";

export type FlowRole = "viewer" | "editor" | "owner";

const RANK: Record<FlowRole, number> = { viewer: 0, editor: 1, owner: 2 };

/**
 * Resolve the role a user has on a flow. The single source of truth for
 * "who counts as what" — every procedure reaches it through
 * requireFlowAccess.
 */
export function resolveFlowRole(
  flowRecord: { ownerId: string },
  userId: string,
  collaboratorRole: FlowRole | null | undefined
): FlowRole | null {
  if (flowRecord.ownerId === userId) return "owner";
  return collaboratorRole ?? null;
}

/**
 * An access *decision*: the flow does not exist, or the user may not reach it.
 * Every other error out of `requireFlowAccess` (a database timeout, an unready
 * pool) is a failure to decide — callers that react differently, like the
 * websocket gate (terminal close vs retryable 1011), tell them apart by this
 * class. The messages are unchanged from the plain `Error`s it replaces.
 */
export class FlowAccessDenied extends Error {
  constructor(readonly kind: "not-found" | "denied") {
    super(kind === "not-found" ? "Flow not found" : "Access denied");
    this.name = "FlowAccessDenied";
  }
}

/** Throw unless `role` is at least `minRole`. Returns the role for convenience. */
export function assertFlowRole(
  role: FlowRole | null,
  minRole: FlowRole
): FlowRole {
  if (!role || RANK[role] < RANK[minRole]) {
    throw new FlowAccessDenied("denied");
  }
  return role;
}

/** Map a collaborator role onto the live room's access vocabulary. */
export function roleToAccess(role: CollaboratorRole | null): Access {
  if (role === null) return "none";
  return role === "viewer" ? "read" : "write";
}

/**
 * The one owner of a Flow-Role transition: writes the collaborator row
 * (`null` = revoke) AND pushes the change onto any live Yjs connection the
 * user holds. Never do one without the other — a socket resolves its role
 * once, at connect time, so a bare row write leaves the old access live
 * until reconnect.
 *
 * Same-process only — the tRPC router and the `/yjs/:flowId` endpoint are
 * both mounted by `apps/server`, so they share the `yjsServer` singleton.
 */
export async function setFlowRole(
  flowId: string,
  userId: string,
  role: CollaboratorRole | null
): Promise<void> {
  if (role === null) {
    await db
      .delete(flowCollaborator)
      .where(
        and(
          eq(flowCollaborator.flowId, flowId),
          eq(flowCollaborator.userId, userId)
        )
      );
  } else {
    await grantAccess(flowId, userId, role);
  }
  yjsServer.setAccess(flowId, userId, roleToAccess(role));
}

/**
 * What the access check reads of a flow: the row without its documents.
 * `ydoc` and `publishedYdoc` are whole encoded flows, and this runs on every
 * guarded procedure and every websocket open; the callers that need a
 * document read it themselves (see `openFlow`).
 */
const FLOW_RECORD_COLUMNS = {
  id: true,
  name: true,
  description: true,
  color: true,
  ownerId: true,
  forkedFromId: true,
  publishedAt: true,
  createdAt: true,
  updatedAt: true,
} as const;

/** The flow row the access check returns: every column but the documents. */
export type FlowRecord = Pick<typeof flow.$inferSelect, keyof typeof FLOW_RECORD_COLUMNS>;

/**
 * Fetch a flow and enforce that `userId` has at least `minRole` on it.
 * Throws `FlowAccessDenied` ("Flow not found" / "Access denied") for a
 * decision, anything else for a failure to decide; returns the row (without
 * its documents) + role.
 */
export async function requireFlowAccess(
  flowId: string,
  userId: string,
  minRole: FlowRole
): Promise<{ flow: FlowRecord; role: FlowRole }> {
  // One round trip: the row and this user's grant on it, if any.
  const found = await db.query.flow.findFirst({
    where: eq(flow.id, flowId),
    columns: FLOW_RECORD_COLUMNS,
    with: {
      collaborators: {
        where: eq(flowCollaborator.userId, userId),
        columns: { role: true },
        limit: 1,
      },
    },
  });

  if (!found) {
    throw new FlowAccessDenied("not-found");
  }

  const { collaborators, ...flowRecord } = found;
  const collaboratorRole: FlowRole | undefined = collaborators[0]?.role;

  const role = assertFlowRole(
    resolveFlowRole(flowRecord, userId, collaboratorRole),
    minRole
  );

  return { flow: flowRecord, role };
}
