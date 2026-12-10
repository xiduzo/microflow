// The protocol module alone: the `/server` entry loads the database client.
import {
  CLOSE_FLOW_GONE,
  CLOSE_FORBIDDEN,
  CLOSE_INTERNAL_ERROR,
  CLOSE_POLICY_VIOLATION,
} from "@microflow/collab/protocol";

export type RoomGateDecision =
  | { ok: true; userId: string; canWrite: boolean }
  | { ok: false; code: number; reason: string };

export type RoomGateDeps = {
  /** The caller's session, or `null` when there is none. May throw on infra failure. */
  getSession(): Promise<{ user: { id: string } } | null>;
  /** Resolve the user's role on the flow; throws on denial or on infra failure. */
  requireAccess(userId: string): Promise<{ role: string }>;
  /**
   * Which errors from `requireAccess` are *decisions*. Anything this returns
   * `null` for is a failure to decide.
   */
  classifyDenial(error: unknown): "not-found" | "denied" | null;
};

/**
 * The websocket auth gate's decision, as a close code the client can act on.
 *
 * The distinction that matters is decision vs failure-to-decide. A denial is
 * terminal (`CLOSE_FORBIDDEN`, or `CLOSE_FLOW_GONE` for a missing flow); a
 * database timeout or unready pool while checking is `CLOSE_INTERNAL_ERROR`,
 * which clients retry. The gate used to close 1008 "Forbidden" for both, so a
 * deploy hiccup put every connecting client into "access lost".
 */
export async function decideRoomAccess(deps: RoomGateDeps): Promise<RoomGateDecision> {
  let session: Awaited<ReturnType<RoomGateDeps["getSession"]>>;
  try {
    session = await deps.getSession();
  } catch (error) {
    console.error("[YJS] Session check failed; client will retry", error);
    return { ok: false, code: CLOSE_INTERNAL_ERROR, reason: "Session check failed" };
  }
  if (!session) return { ok: false, code: CLOSE_POLICY_VIOLATION, reason: "Unauthorized" };

  try {
    // Authenticated is not authorized: check this user against THIS flow,
    // through the same owner/collaborator model the tRPC procedures use.
    // Viewers may connect, but read-only.
    const { role } = await deps.requireAccess(session.user.id);
    return { ok: true, userId: session.user.id, canWrite: role !== "viewer" };
  } catch (error) {
    switch (deps.classifyDenial(error)) {
      case "not-found":
        return { ok: false, code: CLOSE_FLOW_GONE, reason: "Flow not found" };
      case "denied":
        return { ok: false, code: CLOSE_FORBIDDEN, reason: "Forbidden" };
      default:
        console.error("[YJS] Access check failed; client will retry", error);
        return { ok: false, code: CLOSE_INTERNAL_ERROR, reason: "Access check failed" };
    }
  }
}

export type RoomOpenDeps = {
  /**
   * Start loading the room ahead of the decision; returns the release (see
   * `YjsServer.prefetch`). Loading sends the socket nothing.
   */
  prefetch(): () => void;
  /** The gate's decision for this socket (`decideRoomAccess`). */
  decide(): Promise<RoomGateDecision>;
  /** Close the socket with the gate's refusal. */
  refuse(code: number, reason: string): void;
  /** Join the room as decided. Resolves once joined, or once the join failed and closed the socket. */
  join(admitted: { userId: string; canWrite: boolean }): Promise<void>;
};

/**
 * Open a websocket onto a room: decide access and load the room at the same
 * time, then join only if admitted.
 *
 * The session check, the access check and the room load are each a database
 * round trip. The two checks depend on each other; the load does not, so it
 * runs alongside them and a socket opens in two round trips rather than
 * three. Nothing of the document reaches the socket before access is
 * confirmed (`join` is what sends it), and the hold on the loaded room is
 * released either way, so a refused socket leaves no room in memory.
 */
export async function openRoomSocket(deps: RoomOpenDeps): Promise<void> {
  const release = deps.prefetch();
  try {
    const decision = await deps.decide();
    if (!decision.ok) {
      deps.refuse(decision.code, decision.reason);
      return;
    }
    await deps.join({ userId: decision.userId, canWrite: decision.canWrite });
  } finally {
    release();
  }
}
