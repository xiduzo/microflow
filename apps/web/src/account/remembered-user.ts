// The user last signed in on this device, kept so a cold load of a cloud flow
// can draw that user's copy (ADR-0051) before the auth server answers. It
// grants nothing: it only says whose copy to show, read-only, while the
// server is asked.

import { purgeCachedFlowsOf } from "@/session";

export type RememberedUser = { id: string; name: string | null };

const KEY = "microflow-signed-in-user";

function storage(): Storage | null {
  try {
    return (globalThis as { localStorage?: Storage }).localStorage ?? null;
  } catch {
    // A SecurityError where site data is blocked.
    return null;
  }
}

/** The user last signed in on this device, or `null`. */
export function rememberedUser(): RememberedUser | null {
  try {
    const raw = storage()?.getItem(KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as Partial<RememberedUser> | null;
    if (!parsed || typeof parsed.id !== "string" || parsed.id === "") return null;
    return { id: parsed.id, name: typeof parsed.name === "string" ? parsed.name : null };
  } catch {
    return null;
  }
}

/** Remember the user the auth server says is signed in. Written only when it changes. */
export function rememberSignedInUser(user: { id: string; name?: string | null }): void {
  const next: RememberedUser = { id: user.id, name: user.name ?? null };
  const current = rememberedUser();
  if (current?.id === next.id && current.name === next.name) return;
  try {
    storage()?.setItem(KEY, JSON.stringify(next));
  } catch {
    // Not remembered: the next cold load waits for the server, as without it.
  }
}

/** Forget the remembered user, if it is `userId`. */
export function forgetRememberedUser(userId: string): void {
  if (rememberedUser()?.id !== userId) return;
  try {
    storage()?.removeItem(KEY);
  } catch {
    // Nothing to forget where storage is blocked.
  }
}

/**
 * Leave nothing of `userId` on this device: the remembered user and the
 * copies of their cloud flows. For the end of their sign-in.
 */
export function forgetUserOnDevice(userId: string): Promise<void> {
  forgetRememberedUser(userId);
  return purgeCachedFlowsOf(userId);
}
