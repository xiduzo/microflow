# ADR-0055 — The session is cached in a cookie for five minutes

- **Status:** accepted (2026-12-09)
- **Date:** 2026-12-09
- **Deciders:** sander
- **Refines:** [ADR-0015](0015-room-connection-owns-access.md)

> **Decision:** better-auth's `session.cookieCache` is on with a five-minute
> `maxAge`. A request that carries the signed cache cookie is authenticated
> without a database read. Only the session lookup is cached: what a user may
> do to a flow is read from the database on every call, and the collaboration
> socket asks for the session uncached when it opens.

## Context

Every tRPC request resolves its session in `createContext`, and each lookup
was a database read: one per request, before the procedure ran, for a row
that changes when a user signs in or out.

## Decision

**The cache.** `packages/auth/src/index.ts` sets
`session.cookieCache = { enabled: true, maxAge: 300 }`. better-auth keeps a
signed copy of the session and user in a second cookie (`session_data`). While
that cookie is present and unexpired, `getSession` answers from it.

**tRPC hands the cookie on.** After a database read, `getSession` issues the
cache cookie. `createContext` asks for the headers of that lookup and appends
its `Set-Cookie` values to the tRPC response (`resHeaders`). Without that only
`/api/auth/*` would ever set the cookie, and every tRPC call after it lapsed
would read the database. The same path clears both cookies when the database
no longer has the session.

**What is not cached.**

- **Flow access.** `requireFlowAccess` reads the flow and the collaborator row
  on every call. Removing a collaborator takes effect at once.
- **The collaboration socket.** `/yjs/:flowId` calls `getSession` with
  `disableCookieCache`. The socket outlives the request, so it opens on what
  the database says.
- **A bearer token with no cache cookie.** The desktop app sends its token in
  `Authorization`. The bearer plugin turns it into the session cookie only, so
  the lookup reads the database, until a response has given that client the
  cache cookie too.

**A change to the cached user goes through better-auth.** The cache cookie
holds a copy of the user row (name, email, image) beside the session. A write
straight to the `user` table would leave that copy as it was, on the device
that made the change, until the cookie lapsed. `profile.updateName` therefore
calls `auth.api.updateUser` with the request's headers, and hands the cookies
it answers with to the tRPC response (`ctx.forwardCookies`): the cache cookie
is reissued with the new name. Nothing else on the server writes those
columns. The collaboration colour and icon are in `user_settings`, which the
cookie does not carry. The Polar plugin's user-update hook runs with the
rename and sends the name to Polar; a failure there is logged and the rename
stands.

**Signing out** deletes the session row and expires both cookies in the same
response.

## Consequences

- A signed-in tRPC request costs no session query for five minutes at a time.
- A session revoked from elsewhere (signed out on another device, or deleted
  on the server) keeps working on a browser that holds the cache cookie for at
  most five minutes. It cannot open a collaboration socket in that time.
- A rename shows in `ctx.session.user` on the next request from the device
  that made it, and within five minutes on the user's other devices.

## What this does NOT decide

- Session lifetime and refresh: better-auth's defaults.
- A server-side session store (`secondaryStorage`).

## References

- `packages/auth/src/index.ts` — the option.
- `packages/api/src/context.ts` — `createContext`, the forwarded cookies.
- `apps/server/src/index.ts` — the socket's uncached lookup.
- `packages/api/src/routers/profile.ts` — `updateName`.
- `packages/api/src/routers/profile.test.ts` — the request after a rename
  sees the new name.
- `packages/api/src/context.test.ts` — cache hit without a session row, the
  socket's lookup, bearer, sign-out.
