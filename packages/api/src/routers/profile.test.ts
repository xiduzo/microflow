import { afterAll, beforeEach, describe, expect, test } from "bun:test";
import { createHmac } from "node:crypto";
import { eq } from "drizzle-orm";

/**
 * A rename against the session cookie cache, through the real auth instance
 * on the in-process Postgres: the cached copy of the user must not outlive
 * the name it was taken with.
 *
 * `@microflow/auth` reads the server environment at import, so the values it
 * insists on are filled in first (as in `../context.test.ts`).
 *
 * Nothing here leaves the process. A rename through better-auth also tells
 * Polar the customer's new name (the Polar plugin's user-update hook), so
 * `fetch` is replaced for this file by one that records the request and
 * fails it, as an unreachable Polar would.
 */
const outbound: string[] = [];
const realFetch = globalThis.fetch;
globalThis.fetch = (async (input: Parameters<typeof fetch>[0]) => {
  outbound.push(input instanceof Request ? input.url : String(input));
  throw new Error("no network in tests");
}) as unknown as typeof fetch;
afterAll(() => {
  globalThis.fetch = realFetch;
});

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
const { user } = await import("@microflow/db/schema/auth");
const { auth } = await import("@microflow/auth");
const { createContext } = await import("../context");
const { profileRouter } = await import("./profile");

const USER = "user-1";

let db: Awaited<ReturnType<typeof useTestDb>>;
const authContext = await auth.$context;

/** The session cookie as a browser holds it: the token, signed. */
function sessionCookie(token: string) {
  const signature = createHmac("sha256", authContext.secret).update(token).digest("base64");
  return `${authContext.authCookies.sessionToken.name}=${encodeURIComponent(`${token}.${signature}`)}`;
}

const isCacheCookie = (name: string) => name.includes("session_data");

/** What a browser does with a response's cookies: each replaces the one of its name, or drops it. */
function receive(jar: Map<string, string>, response: Headers) {
  for (const cookie of response.getSetCookie()) {
    const pair = cookie.split(";")[0]!;
    const name = pair.slice(0, pair.indexOf("="));
    if (/max-age=0/i.test(cookie)) jar.delete(name);
    else jar.set(name, pair);
  }
}

/** One tRPC request from a client holding `jar` (or sending `extra` headers). */
async function request(jar: Map<string, string>, extra: Record<string, string> = {}) {
  const headers = new Headers(extra);
  if (jar.size > 0) headers.set("cookie", [...jar.values()].join("; "));
  const resHeaders = new Headers();
  const context = await createContext({
    context: { req: { raw: { headers } } } as never,
    resHeaders,
  });
  return {
    context,
    profile: profileRouter.createCaller(context),
    /** Called when the response is in: the jar takes its cookies. */
    done: () => receive(jar, resHeaders),
    resHeaders,
  };
}

/** A signed-in browser: its cookie jar, holding the session cookie and the cache cookie. */
async function signedInBrowser() {
  const created = await authContext.internalAdapter.createSession(USER);
  const pair = sessionCookie(created.token);
  const jar = new Map([[pair.slice(0, pair.indexOf("=")), pair]]);
  const first = await request(jar);
  first.done();
  expect([...jar.keys()].some(isCacheCookie)).toBe(true);
  return { jar, token: created.token };
}

const storedName = async () =>
  (await db.select({ name: user.name }).from(user).where(eq(user.id, USER)))[0]!.name;

beforeEach(async () => {
  db = await useTestDb();
  outbound.length = 0;
  await db.insert(user).values({ id: USER, name: "Old name", email: "u@example.test" });
});

describe("profile.updateName", () => {
  test("the next request with the returned cookies sees the new name", async () => {
    const { jar } = await signedInBrowser();
    // The cache is what answers: this request reads the name from the cookie.
    expect((await request(jar)).context.session?.user.name).toBe("Old name");

    const rename = await request(jar);
    await rename.profile.updateName({ name: "New name" });
    rename.done();

    expect(await storedName()).toBe("New name");
    const next = await request(jar);
    expect(next.context.session?.user.name).toBe("New name");
    // Still from the cache: the rename replaced the cookie, it did not drop it.
    expect(next.resHeaders.getSetCookie()).toEqual([]);
  });

  test("the rename answers with a fresh cache cookie", async () => {
    const { jar } = await signedInBrowser();
    const before = [...jar.entries()].find(([name]) => isCacheCookie(name))![1];

    const rename = await request(jar);
    await rename.profile.updateName({ name: "New name" });
    rename.done();

    const after = [...jar.entries()].find(([name]) => isCacheCookie(name))?.[1];
    expect(after).toBeDefined();
    expect(after).not.toBe(before);
  });

  test("Polar is told, and failing to reach it does not fail the rename", async () => {
    const { jar } = await signedInBrowser();

    const rename = await request(jar);
    expect(await rename.profile.updateName({ name: "New name" })).toEqual({ success: true });

    expect(outbound).toHaveLength(1);
    expect(outbound[0]).toContain(`/customers/external/${USER}`);
    expect(await storedName()).toBe("New name");
  });

  test("a bearer token renames too", async () => {
    const { token } = await signedInBrowser();

    const rename = await request(new Map(), { authorization: `Bearer ${token}` });
    await rename.profile.updateName({ name: "From the desktop" });

    expect(await storedName()).toBe("From the desktop");
  });

  test("nobody signed in is refused, and nothing changes", async () => {
    const anonymous = await request(new Map());

    expect(anonymous.profile.updateName({ name: "Nobody" })).rejects.toMatchObject({
      code: "UNAUTHORIZED",
    });
    expect(await storedName()).toBe("Old name");
  });
});
