# ADR-0056 — The web container serves a precompressed build

- **Status:** accepted (2026-12-09)
- **Date:** 2026-12-09
- **Deciders:** sander

> **Decision:** the web image serves `dist` with a small static server on Bun
> (`apps/web/server/`), not `vite preview`. Compression happens once, at build
> time; caching follows how a file is named; a path that names no file is the
> app for a route and a 404 for a file. The API server gzips its JSON.

## Context

`vite preview` is a tool for checking a build locally. As the production
server it gzipped JavaScript on every request, sent wasm uncompressed, offered
no brotli, answered every file with `Cache-Control: no-cache` (so each visit
revalidated every hashed chunk), and answered a missing chunk with
`index.html` and a 200, which the browser reports as a MIME error far from the
cause.

## Decision

**Build.** `bun run build:compress` (`server/precompress.ts`) runs after
`vite build` and writes a `.br` (quality 11) and a `.gz` (level 9) next to
every compressible file of 1 kB or more: JavaScript, CSS, HTML, JSON, SVG,
TTF and **wasm**. A variant that is not smaller is not written.

**Serve.** `bun server/serve.ts --host 0.0.0.0 --port 3001` is the container's
command. It binds the port; `static-handler.ts` decides everything else:

| Request | Answer |
|---|---|
| A file under `/assets/` | `Cache-Control: public, max-age=31536000, immutable` |
| `index.html` and other root files | `Cache-Control: no-cache`, with an ETag (304 on a match) |
| A file with a variant, `Accept-Encoding: br` or `gzip` | the variant: brotli first, then gzip; `Vary: Accept-Encoding` |
| A path that names no file and looks like a route | `index.html`, 200, `no-cache` |
| A path that names no file and looks like a file (under `/assets/`, or a static file's extension) | 404, `text/plain` |
| Anything but GET or HEAD | 405 |

MIME types come from a table in the handler; wasm is `application/wasm`.

**Path safety.** `dist` is walked once at start-up into a table keyed by URL
path. A request is a lookup in that table and never a path given to the
filesystem, so there is nothing for `..` or an encoded separator to escape.
Symlinks are not listed. The compressed neighbours are variants, not files:
they cannot be requested by name.

**`vite preview` stays** as `bun run preview`, and the Playwright smoke suite
starts it itself.

**API.** `apps/server` mounts `compressJson()` (Hono's `compress`, gzip) on
`/trpc/*` and `/api/public/*`. It is not mounted on `/*`: the `/yjs`
websocket upgrade and `/api/auth` are never wrapped. The body is compressed as
a stream.

## Consequences

- The main chunk goes over the wire as 0.91 MB (brotli) instead of 1.13 MB
  (gzip, compressed per request); the runtime wasm as 0.85 MB instead of
  3.71 MB.
- A repeat visit fetches `index.html` and nothing under `/assets/`.
- The image build is about a minute longer (brotli at quality 11 over the
  whole build).
- The server has no dependencies beyond Bun and no knowledge of Vite.
- A flow list of 2.5 MB of JSON leaves the API as about 108 kB.

## What this does NOT decide

- A CDN or reverse proxy in front of either container.
- Security headers (CSP, HSTS): the handler sends `X-Content-Type-Options:
  nosniff` and nothing else.

## References

- `apps/web/server/static-handler.ts`, `serve.ts`, `precompress.ts`.
- `apps/web/server/static-handler.test.ts` — headers, fallback, traversal.
- `apps/web/Dockerfile` — the build step and the command.
- `apps/server/src/compression.ts`, `compression.test.ts`.
