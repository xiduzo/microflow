import { env } from "@microflow/env/web";
import { polarClient } from "@polar-sh/better-auth/client";
import { createAuthClient } from "better-auth/react";
import { emailOTPClient } from "better-auth/client/plugins";
import { isDesktop } from "@/platform/platform";

const AUTH_TOKEN_KEY = "bearer_token";

export const authClient = createAuthClient({
  baseURL: env.VITE_SERVER_URL,
  fetchOptions: {
    credentials: "include",
    auth: isDesktop()
      ? {
          type: "Bearer",
          token: () => localStorage.getItem(AUTH_TOKEN_KEY) || "",
        }
      : undefined,
    onSuccess: (ctx) => {
      if (isDesktop()) {
        const authToken = ctx.response.headers.get("set-auth-token");
        if (authToken) {
          localStorage.setItem(AUTH_TOKEN_KEY, authToken);
        }
      }
    },
  },
  plugins: [polarClient(), emailOTPClient()],
});

/**
 * getSession that never throws on network failure. When no server is reachable
 * (offline / no server found) better-auth's fetch rejects with a raw TypeError;
 * treat that as "no session" so route beforeLoads fall through to local/login
 * instead of crashing the whole app with an unhandled route error.
 */
export async function getSession() {
  try {
    return await authClient.getSession();
  } catch {
    return { data: null, error: null };
  }
}

/**
 * Have the auth client ask the server who is signed in, and tell every
 * `useSession()` the answer. For a change the auth client did not make
 * itself: a rename through the API, a request the server refused as signed
 * out.
 */
export function refetchAuthSession(): void {
  authClient.$store.notify("$sessionSignal");
}

/**
 * Whether this tab already knows someone is signed in, without asking the
 * server: the session the auth client holds for `useSession`. `false` while
 * that is still loading, so use it to skip work, never to refuse access.
 */
export function isKnownSignedIn(): boolean {
  const session = authClient.$store.atoms.session?.get() as
    | { data?: { user?: unknown } | null }
    | undefined;
  return !!session?.data?.user;
}
