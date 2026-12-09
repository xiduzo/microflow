import type { Context as HonoContext } from "hono";

import { auth } from "@microflow/auth";

export type CreateContextOptions = {
  context: HonoContext;
  /**
   * The headers tRPC will send with its response. When the session lookup
   * issues cookies (the five-minute session cache cookie, renewed after a
   * database read; a refreshed or cleared session cookie), they are added
   * here: without that the cache cookie would only ever be set by
   * `/api/auth/*`, and every tRPC call after it lapsed would read the database.
   */
  resHeaders?: Headers;
};

export async function createContext({ context, resHeaders }: CreateContextOptions) {
  const requestHeaders = context.req.raw.headers;
  const { headers, response: session } = await auth.api.getSession({
    headers: requestHeaders,
    returnHeaders: true,
  });
  /** Hand the cookies an auth call issued on to the browser, with this response. */
  const forwardCookies = (from: Headers) => {
    if (!resHeaders) return;
    for (const cookie of from.getSetCookie()) resHeaders.append("set-cookie", cookie);
  };
  forwardCookies(headers);
  return {
    session,
    /**
     * The request's headers, for a procedure that calls `auth.api` as the
     * signed-in user.
     */
    requestHeaders,
    /**
     * Anything that changes what the session cache cookie holds (the user's
     * name, email or image) goes through `auth.api` with `returnHeaders`, and
     * hands the headers it answered with to this: the cookie is reissued with
     * the change, instead of serving the old value until it lapses.
     */
    forwardCookies,
  };
}

export type Context = Awaited<ReturnType<typeof createContext>>;
