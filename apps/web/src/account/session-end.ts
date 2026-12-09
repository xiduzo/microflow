// When a sign-in is over: what the auth client's session says, read as the
// answer of the server and not of the network.

/** The slice of the auth client's `useSession()` that says who is signed in. */
export type AuthState = {
  data?: { user?: { id: string } | null } | null;
  error?: { status?: number } | null;
  isPending: boolean;
};

/**
 * The server said nobody is signed in: it answered without a session, or with
 * 401. `false` while it is still being asked, and `false` when it could not
 * be asked (offline, a server error): the auth client then keeps the session
 * it had, and a first load without one has an error that is not a 401.
 */
export function isSignedOut(state: AuthState): boolean {
  if (state.isPending || state.data?.user) return false;
  return state.error == null || state.error.status === 401;
}

/**
 * Follow the auth session over time, to notice a sign-in that ends: the
 * returned function takes each state the session is in, and gives the id of
 * the user whose sign-in the server just ended (they signed out, here or in
 * another tab, or the session expired), once; `null` for every other state.
 *
 * `signedInBefore` is the user this device remembers as signed in (see
 * `remembered-user.ts`): a page load whose first answer from the server is
 * "nobody" ends that user's sign-in too, though this tab never saw it.
 */
export function createSessionEndTracker(
  signedInBefore: string | null = null,
): (state: AuthState) => string | null {
  let signedIn: string | null = signedInBefore;
  return (state) => {
    const id = state.data?.user?.id;
    if (id) {
      signedIn = id;
      return null;
    }
    if (signedIn === null || !isSignedOut(state)) return null;
    const ended = signedIn;
    signedIn = null;
    return ended;
  };
}

let signingOutHere = false;

/**
 * Say that this tab is signing the user out, or stopped doing so. The
 * sign-out navigates away by itself, and a page that sends signed-out
 * visitors to the login page must not race it there.
 */
export function noteSigningOut(inProgress: boolean): void {
  signingOutHere = inProgress;
}

/** Whether this tab is signing the user out right now (see {@link noteSigningOut}). */
export function isSigningOutHere(): boolean {
  return signingOutHere;
}
