import { describe, expect, test } from "bun:test";
import { resolveFlowViewer } from "./flow-viewer";
import type { AuthState } from "./session-end";

const ada = { id: "u1", name: "Ada" };
const bob = { id: "u2", name: "Bob" };
const loading: AuthState = { data: null, error: null, isPending: true };
const signedIn = (user: { id: string }): AuthState => ({ data: { user }, error: null, isPending: false });
const noSession: AuthState = { data: null, error: null, isPending: false };
const unauthorized: AuthState = { data: null, error: { status: 401 }, isPending: false };
/** The server could not be reached: no session, and an error that is no 401. */
const unreachable: AuthState = { data: null, error: {}, isPending: false };

const resolve = (auth: AuthState, options: { known?: typeof ada; remembered?: typeof ada; signingOutHere?: boolean } = {}) =>
  resolveFlowViewer({
    auth,
    known: options.known ?? null,
    remembered: options.remembered ?? null,
    signingOutHere: options.signingOutHere ?? false,
  });

describe("who a cloud flow opens for", () => {
  test("a cold load draws the remembered user's copy before the server answers", () => {
    expect(resolve(loading, { remembered: ada })).toEqual({ kind: "remembered", user: ada, signIn: "checking" });
  });

  test("the server confirming that user moves to the normal path, same user", () => {
    expect(resolve(signedIn(ada), { known: ada, remembered: ada })).toEqual({ kind: "signed-in", user: ada });
  });

  test("signed out: the drawn copy goes and the visitor is sent to sign in", () => {
    expect(resolve(noSession, { remembered: ada })).toEqual({ kind: "to-login" });
    expect(resolve(unauthorized, { remembered: ada })).toEqual({ kind: "to-login" });
  });

  test("a different user: the flow opens for the user the server named, not the remembered one", () => {
    expect(resolve(signedIn(bob), { known: bob, remembered: ada })).toEqual({ kind: "signed-in", user: bob });
  });

  test("offline: the remembered user's copy, read-only, with the server unreachable", () => {
    expect(resolve(unreachable, { remembered: ada })).toEqual({
      kind: "remembered",
      user: ada,
      signIn: "unreachable",
    });
  });

  test("nobody remembered: wait for the server, and offline go to sign in, as before", () => {
    expect(resolve(loading)).toEqual({ kind: "waiting" });
    expect(resolve(unreachable)).toEqual({ kind: "to-login" });
  });

  test("a sign-out in this tab leaves by itself and is not raced to the login page", () => {
    expect(resolve(noSession, { remembered: ada, signingOutHere: true })).toEqual({ kind: "waiting" });
  });

  test("a user the server confirmed in this tab survives a blip", () => {
    expect(resolve(unreachable, { known: ada, remembered: ada })).toEqual({ kind: "signed-in", user: ada });
  });
});
