// Who a cloud flow is opened for, given what the auth server has said so far
// and the user this device remembers (ADR-0051).

import { isSignedOut, type AuthState } from "./session-end";

export type FlowViewerUser = { id: string; name?: string | null };

export type FlowViewer =
  /** The server confirmed this user: the normal path. */
  | { kind: "signed-in"; user: FlowViewerUser }
  /**
   * The user this device remembers, before the server has confirmed them:
   * their copy is shown read-only. `checking` while the server is asked,
   * `unreachable` when it cannot be.
   */
  | { kind: "remembered"; user: FlowViewerUser; signIn: "checking" | "unreachable" }
  /** Nothing to show yet. */
  | { kind: "waiting" }
  /** Send the visitor to sign in. */
  | { kind: "to-login" };

/**
 * Decide who the flow is opened for.
 *
 * - `known`, the user the server last confirmed in this tab, wins: a refetch
 *   or a blip in the connection does not tear the flow down.
 * - The server said nobody is signed in: to the login page, unless this tab
 *   is signing out and leaves by itself. A remembered user's copy is not
 *   shown then.
 * - The server has not answered, or cannot be reached: the remembered user's
 *   copy, read-only. Without one, wait for the answer, or (unreachable) go
 *   to the login page.
 *
 * A server that names a different user than the remembered one gives
 * `signed-in` with that user, and the remembered user's copy goes.
 */
export function resolveFlowViewer(input: {
  auth: AuthState;
  known: FlowViewerUser | null;
  remembered: FlowViewerUser | null;
  signingOutHere: boolean;
}): FlowViewer {
  const { auth, known, remembered, signingOutHere } = input;
  if (known) return { kind: "signed-in", user: known };
  if (signingOutHere) return { kind: "waiting" };
  if (isSignedOut(auth)) return { kind: "to-login" };
  const signIn = auth.isPending ? "checking" : "unreachable";
  if (remembered) return { kind: "remembered", user: remembered, signIn };
  return signIn === "checking" ? { kind: "waiting" } : { kind: "to-login" };
}
