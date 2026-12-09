import { describe, expect, test } from "bun:test";
import { createSessionEndTracker, isSignedOut, type AuthState } from "./session-end";

const signedIn = (id: string): AuthState => ({ data: { user: { id } }, error: null, isPending: false });
const noSession: AuthState = { data: null, error: null, isPending: false };
const unauthorized: AuthState = { data: null, error: { status: 401 }, isPending: false };
const loading: AuthState = { data: null, error: null, isPending: true };
/** A first load the server could not answer: no session, and an error that is no 401. */
const unreachable: AuthState = { data: null, error: {}, isPending: false };
const serverError: AuthState = { data: null, error: { status: 503 }, isPending: false };

describe("isSignedOut", () => {
  test("only the server's own answer counts", () => {
    expect(isSignedOut(noSession)).toBe(true);
    expect(isSignedOut(unauthorized)).toBe(true);
    expect(isSignedOut(loading)).toBe(false);
    expect(isSignedOut(unreachable)).toBe(false);
    expect(isSignedOut(serverError)).toBe(false);
    expect(isSignedOut(signedIn("u1"))).toBe(false);
  });
});

describe("noticing a sign-in that ends", () => {
  test("a session the server ends is reported once, with the user it was", () => {
    const ended = createSessionEndTracker();
    expect(ended(loading)).toBeNull();
    expect(ended(signedIn("u1"))).toBeNull();
    expect(ended(noSession)).toBe("u1");
    expect(ended(noSession)).toBeNull();
  });

  test("a 401 ends it too", () => {
    const ended = createSessionEndTracker();
    ended(signedIn("u1"));
    expect(ended(unauthorized)).toBe("u1");
  });

  test("a server that cannot be reached ends nothing", () => {
    const ended = createSessionEndTracker();
    ended(signedIn("u1"));
    // The auth client keeps the session it had when a refetch fails.
    expect(ended({ ...signedIn("u1"), error: {} })).toBeNull();
    expect(ended(unreachable)).toBeNull();
    expect(ended(serverError)).toBeNull();
    // Back online, the server says the session is over.
    expect(ended(noSession)).toBe("u1");
  });

  test("a visitor who was never signed in ends nothing", () => {
    const ended = createSessionEndTracker();
    expect(ended(loading)).toBeNull();
    expect(ended(noSession)).toBeNull();
  });

  test("each sign-in is followed on its own", () => {
    const ended = createSessionEndTracker();
    ended(signedIn("u1"));
    expect(ended(noSession)).toBe("u1");
    ended(signedIn("u2"));
    expect(ended(noSession)).toBe("u2");
  });
});

describe("a sign-in that ended while no tab was open", () => {
  test("the remembered user is reported when the page load's first answer is nobody", () => {
    const ended = createSessionEndTracker("u1");
    expect(ended(loading)).toBeNull();
    expect(ended(noSession)).toBe("u1");
    expect(ended(noSession)).toBeNull();
  });

  test("an unreachable server ends nothing, and another user signing in does not end the remembered one", () => {
    const ended = createSessionEndTracker("u1");
    expect(ended(unreachable)).toBeNull();
    expect(ended(signedIn("u2"))).toBeNull();
    expect(ended(unauthorized)).toBe("u2");
  });
});
