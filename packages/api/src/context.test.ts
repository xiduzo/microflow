import { beforeEach, describe, expect, test } from "bun:test";
import { createHmac } from "node:crypto";

/**
 * The session cookie cache, through the real auth instance on the in-process
 * Postgres: what is served without a database read, what is not, and that the
 * tRPC context hands the cache cookie on to the browser.
 *
 * `@microflow/auth` reads the server environment at import, so the values it
 * insists on are filled in first. Nothing here leaves the process: users and
 * sessions are created through the adapter, never by signing up or in.
 */
for (const [key, value] of Object.entries({
  DATABASE_URL: "postgres://unused.invalid/none",
  BETTER_AUTH_SECRET: "x".repeat(40),
  BETTER_AUTH_URL: "https://api.example.test",
  POLAR_ACCESS_TOKEN: "unused",
  POLAR_SUCCESS_URL: "https://example.test/ok",
  CORS_ORIGINS: "https://example.test",
  RESEND_API_KEY: "unused",
  EMAIL_FROM: "microflow@example.test",
})) {
  process.env[key] ??= value;
}

const { useTestDb } = await import("@microflow/db/testing");
const { session, user } = await import("@microflow/db/schema/auth");
const { auth } = await import("@microflow/auth");
const { createContext } = await import("./context");

const AUTH = "https://api.example.test/api/auth";
const USER = "user-1";

let db: Awaited<ReturnType<typeof useTestDb>>;
const authContext = await auth.$context;

/** The session cookie as a browser holds it: the token, signed. */
function sessionCookie(token: string) {
  const signature = createHmac("sha256", authContext.secret).update(token).digest("base64");
  return `${authContext.authCookies.sessionToken.name}=${encodeURIComponent(`${token}.${signature}`)}`;
}

/** `name=value` of each cookie a response sets (not the ones it expires). */
const cookiesSet = (headers: Headers) =>
  headers
    .getSetCookie()
    .filter((cookie) => !/max-age=0/i.test(cookie))
    .map((cookie) => cookie.split(";")[0]!);
const cookiesExpired = (headers: Headers) =>
  headers
    .getSetCookie()
    .filter((cookie) => /max-age=0/i.test(cookie))
    .map((cookie) => cookie.split("=")[0]!);
const isCacheCookie = (cookie: string) => cookie.includes("session_data");

const getSession = (headers: Record<string, string>, query = "") =>
  auth.handler(new Request(`${AUTH}/get-session${query}`, { headers }));
const userOf = async (response: Response) =>
  ((await response.json()) as { user?: { id: string } } | null)?.user?.id ?? null;

/** The tRPC context for a request with these headers, and what it adds to the response. */
async function contextFor(headers: Record<string, string>) {
  const resHeaders = new Headers();
  const context = await createContext({
    context: { req: { raw: { headers: new Headers(headers) } } } as never,
    resHeaders,
  });
  return { userId: context.session?.user.id ?? null, resHeaders };
}

/** A signed-in browser: its session cookie, and the cache cookie a first read issued. */
async function signedInBrowser() {
  const created = await authContext.internalAdapter.createSession(USER);
  const token = sessionCookie(created.token);
  const first = await contextFor({ cookie: token });
  const cache = cookiesSet(first.resHeaders).find(isCacheCookie)!;
  return { token: created.token, cookie: `${token}; ${cache}`, tokenCookie: token, first };
}

beforeEach(async () => {
  db = await useTestDb();
  await db.insert(user).values({ id: USER, name: "U", email: "u@example.test" });
});

describe("the session cookie cache", () => {
  test("the tRPC context issues the cache cookie after a database read", async () => {
    const { first } = await signedInBrowser();

    expect(first.userId).toBe(USER);
    expect(cookiesSet(first.resHeaders).some(isCacheCookie)).toBe(true);
  });

  test("a request carrying the cache cookie is served without the database", async () => {
    const browser = await signedInBrowser();
    // With the row gone, only the cookie can still vouch for the session.
    await db.delete(session);

    const cached = await contextFor({ cookie: browser.cookie });

    expect(cached.userId).toBe(USER);
    // A hit issues nothing new: the cookie lapses five minutes after it was set.
    expect(cached.resHeaders.getSetCookie()).toEqual([]);
  });

  test("the collaboration socket's lookup skips the cache", async () => {
    const browser = await signedInBrowser();
    await db.delete(session);

    const opened = await auth.api.getSession({
      headers: new Headers({ cookie: browser.cookie }),
      query: { disableCookieCache: true },
    });

    expect(opened).toBeNull();
  });

  test("a bearer token with no cache cookie is looked up every time", async () => {
    const browser = await signedInBrowser();
    const bearer = { authorization: `Bearer ${browser.token}` };

    expect(await userOf(await getSession(bearer))).toBe(USER);
    await db.delete(session);
    expect(await userOf(await getSession(bearer))).toBeNull();
    expect((await contextFor(bearer)).userId).toBeNull();
  });

  test("a session the database no longer has clears both cookies once the cache is past", async () => {
    const browser = await signedInBrowser();
    await db.delete(session);

    const gone = await contextFor({ cookie: browser.tokenCookie });

    expect(gone.userId).toBeNull();
    const expired = cookiesExpired(gone.resHeaders);
    expect(expired.some((name) => name.includes("session_token"))).toBe(true);
    expect(expired.some(isCacheCookie)).toBe(true);
  });

  test("signing out deletes the session and expires the cache cookie with it", async () => {
    const browser = await signedInBrowser();

    const response = await auth.handler(
      new Request(`${AUTH}/sign-out`, {
        method: "POST",
        headers: {
          cookie: browser.cookie,
          origin: "https://example.test",
          "content-type": "application/json",
        },
        body: "{}",
      }),
    );

    expect(response.status).toBe(200);
    expect(await db.select().from(session)).toEqual([]);
    const expired = cookiesExpired(response.headers);
    expect(expired.some((name) => name.includes("session_token"))).toBe(true);
    expect(expired.some(isCacheCookie)).toBe(true);
  });

  test("nobody signed in: no session, and nothing set", async () => {
    const anonymous = await contextFor({});

    expect(anonymous.userId).toBeNull();
    expect(anonymous.resHeaders.getSetCookie()).toEqual([]);
  });
});
