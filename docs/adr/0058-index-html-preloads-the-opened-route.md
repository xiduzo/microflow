# ADR-0058 — `index.html` preloads the chunks of the route it opens on

- **Status:** accepted (2026-12-09)
- **Date:** 2026-12-09
- **Deciders:** sander

> **Decision:** a build-time Vite plugin (`apps/web/vite-plugins/route-preload.ts`)
> writes a table of every file-based route and its chunks into an inline script
> in `index.html`. The script matches `location.pathname` and adds
> `<link rel="modulepreload">` for that route's chunks before the entry runs.
> The two Latin font files are preloaded on every page.

## Context

Route components are split into their own chunks (TanStack Router
`autoCodeSplitting`). A cold load of `/flow/$flowId/graph` therefore fetches
in series: the entry chunk (about 380 kB gzip) downloads and runs, the router
matches the URL, and only then are the flow layout chunk and the editor chunk
with its imports (about 210 kB gzip) requested. The fonts are found only when
the main stylesheet (about 34 kB gzip) has been parsed; with
`font-display: swap` the text is drawn twice and every node is measured again.

## Decision

**The table.** In `transformIndexHtml` (build only) the plugin reads the
bundle. Each chunk that holds a module under `src/routes` (also a route module
Rollup merged into a shared chunk) is a chunk of that route file. The file's
URL pattern follows the router's conventions: `.` and `/` separate segments,
`index` is the parent path, `.lazy` is the same route, `$x` is a param, `$` a
splat, `_x` and `(x)` add no segment, `-x` and `__root` are no route. A
pattern's chunks are those of its own files and of every layout file above
it, with their static imports and their CSS, less everything the entry loads
already.

**The script.** It is placed before the entry `<script type="module">`, so no
stylesheet delays it. It picks the most specific pattern that matches the
whole path (static over param over splat, segment by segment) and adds a
`modulepreload` per chunk and a `preload as=style` per stylesheet, all with
`crossorigin` like Vite's own tags so the later `import()` uses the response.
A path no route matches gets nothing. The matcher in the page is the same
function the tests call (`preloadsFor`), copied in by its source.

**Fonts.** `oxanium-latin-wght-normal` and `jetbrains-mono-latin-wght-normal`
get `<link rel="preload" as="font" crossorigin>` with their hashed names from
the bundle.

**Guard.** The plugin takes the route patterns that must be in the table
(`/`, community, the flow layout and its four views). A missing one fails the
build.

**Content Security Policy.** The web server sends none and Tauri's is `null`,
so an inline script runs, as the theme boot script already does. A CSP added
later must allow both inline scripts (hash or nonce).

## Consequences

- `/flow/$flowId/graph` fetches the entry, the main stylesheet, the fonts and
  the 28 route chunks at the same time; the router finds them in the cache.
- `index.html` grows from 2.2 kB to about 6.6 kB.
- A deep link to `/flow/$flowId/code` preloads Monaco (about 1 MB gzip), which
  that view imports statically and would fetch anyway.
- Stale-chunk reload (`src/lib/stale-chunk-reload.ts`) is unchanged:
  `index.html` is revalidated on every load, so its table always names the
  deployed chunks.

## References

- `apps/web/vite-plugins/route-preload.ts`, `route-preload.test.ts`.
- `apps/web/vite.config.ts` — the plugin and its required routes.
- ADR-0056 — how `index.html` and `/assets/` are cached.
