import type { Plugin } from "vite";

/**
 * Lets `index.html` start fetching the chunks of the page it is opened on.
 *
 * Without it a cold load of `/flow/$flowId/graph` is a waterfall: the entry
 * chunk downloads and runs, the router matches the URL, and only then are the
 * route chunks (the editor, its layout) requested. This plugin writes, at build
 * time, a table of every file-based route and the chunks it renders with into a
 * small inline script in `index.html`. The script matches `location.pathname`
 * against the table and adds `<link rel="modulepreload">` (and a style preload
 * for the route's CSS) for those chunks, so they download alongside the entry.
 * A path no route matches gets no preloads.
 *
 * It also preloads the two Latin font files the app's CSS asks for on every
 * page, which the browser would otherwise discover only once that CSS parsed.
 *
 * Everything comes from the bundle being written, so the hashed names are the
 * ones deployed. The links carry `crossorigin` like Vite's own, so the later
 * `import()` finds the preloaded response in the cache.
 */

/** A route file's URL pattern: segments joined by `/`; `$name` a param, `$` a splat. */
export type RouteEntry = [pattern: string, files: number[]];
/** What the inline script needs: the asset URLs, and per route the indexes of its files. */
export type RouteTable = { files: string[]; routes: RouteEntry[] };

/** The output chunk fields this plugin reads. */
export type ChunkInfo = {
  fileName: string;
  isEntry: boolean;
  /**
   * The modules in it; a split route module carries a `?tsr-split=…` query.
   * Not only the facade: Rollup can merge a route module into a chunk it shares.
   */
  moduleIds: string[];
  /** Chunks it imports statically. */
  imports: string[];
  /** CSS files it brings in. */
  css: string[];
};

/**
 * The URL pattern of a file under `src/routes` (path relative to it), following
 * TanStack Router's file conventions, or `null` for a file that is no route.
 */
export function routePatternOf(file: string): { pattern: string; index: boolean } | null {
  const withoutExtension = file.replace(/\.(tsx|ts|jsx|js)$/, "");
  if (withoutExtension === file) return null;
  const parts = withoutExtension.split("/");
  // `-foo` files and folders are ignored by the router; tests are no routes.
  if (parts.some((part) => part.startsWith("-"))) return null;
  if (withoutExtension.endsWith(".test")) return null;
  const segments = parts.flatMap((part) => part.split("."));
  if (segments.at(-1) === "lazy") segments.pop();
  if (segments.length === 1 && segments[0] === "__root") return null;
  let index = false;
  if (segments.at(-1) === "index") {
    segments.pop();
    index = true;
  } else if (segments.at(-1) === "route") {
    segments.pop();
  }
  // Pathless layouts (`_auth`) and groups (`(app)`) add no URL segment.
  const urlSegments = segments.filter(
    (segment) => !segment.startsWith("_") && !/^\(.*\)$/.test(segment),
  );
  return { pattern: urlSegments.join("/"), index };
}

const rank = (segment: string) => (segment === "$" ? 2 : segment.startsWith("$") ? 1 : 0);

/** Static segments before params before splats, position by position: the router's preference. */
function compareSpecificity(a: string, b: string): number {
  const as = a ? a.split("/") : [];
  const bs = b ? b.split("/") : [];
  for (let i = 0; i < Math.max(as.length, bs.length); i++) {
    if (as[i] === undefined) return -1;
    if (bs[i] === undefined) return 1;
    const difference = rank(as[i]!) - rank(bs[i]!);
    if (difference !== 0) return difference;
  }
  return 0;
}

function toPosix(file: string): string {
  return file.replaceAll("\\", "/");
}

/**
 * Every route pattern with the chunks a page on it renders with: its own route
 * file's chunks and those of every layout above it, each with the chunks it
 * imports statically and its CSS. Chunks the entry already loads are left out.
 */
export function buildRouteTable(
  chunks: ChunkInfo[],
  routesDir: string,
  base = "/",
): RouteTable {
  const byName = new Map(chunks.map((chunk) => [chunk.fileName, chunk]));
  const closure = (roots: string[]) => {
    const seen = new Set<string>();
    const visit = (name: string) => {
      if (seen.has(name)) return;
      seen.add(name);
      for (const imported of byName.get(name)?.imports ?? []) visit(imported);
    };
    roots.forEach(visit);
    return seen;
  };
  const loadedByEntry = closure(chunks.filter((chunk) => chunk.isEntry).map((c) => c.fileName));

  // Route file → its chunks (a file can have several: split loader, component).
  // Vite's module ids use `/` on every OS; `path.resolve` gives `\` on Windows.
  const dir = toPosix(routesDir);
  const prefix = dir.endsWith("/") ? dir : `${dir}/`;
  const routeFiles = new Map<string, { pattern: string; index: boolean; chunks: string[] }>();
  for (const chunk of chunks) {
    // What the entry holds is loaded already.
    if (chunk.isEntry) continue;
    for (const moduleId of chunk.moduleIds) {
      const id = toPosix(moduleId.split("?")[0]!);
      if (!id.startsWith(prefix)) continue;
      const file = id.slice(prefix.length);
      const route = routePatternOf(file);
      if (!route) continue;
      const known = routeFiles.get(file) ?? { ...route, chunks: [] };
      if (!known.chunks.includes(chunk.fileName)) known.chunks.push(chunk.fileName);
      routeFiles.set(file, known);
    }
  }

  const files: string[] = [];
  const fileIndex = (url: string) => {
    let at = files.indexOf(url);
    if (at === -1) at = files.push(url) - 1;
    return at;
  };
  const isPrefix = (layout: string, of: string) =>
    layout === "" || of === layout || of.startsWith(`${layout}/`);

  const patterns = [...new Set([...routeFiles.values()].map((route) => route.pattern))];
  const routes: RouteEntry[] = [];
  for (const pattern of patterns.sort(compareSpecificity)) {
    const roots: string[] = [];
    for (const route of routeFiles.values()) {
      // The route itself (its index and its layout file), and every layout above it.
      const matches = route.pattern === pattern || (!route.index && isPrefix(route.pattern, pattern));
      if (matches) roots.push(...route.chunks);
    }
    const js: number[] = [];
    const css: number[] = [];
    for (const name of [...closure(roots)].sort()) {
      if (loadedByEntry.has(name)) continue;
      js.push(fileIndex(base + name));
      for (const sheet of byName.get(name)?.css ?? []) css.push(fileIndex(base + sheet));
    }
    if (js.length > 0) routes.push([pattern, [...js, ...new Set(css)]]);
  }
  return { files, routes };
}

/**
 * The URLs to preload for `pathname`: those of the first (most specific) route
 * whose pattern matches it, or none. It runs in the page as written here (its
 * source is copied into `index.html`), so it is plain ES5-style code.
 */
export function preloadsFor(table: RouteTable, pathname: string): string[] {
  var parts = pathname.split("/").filter(function (part) {
    return part !== "";
  });
  for (var i = 0; i < table.routes.length; i++) {
    var route = table.routes[i]!;
    var pattern = route[0] === "" ? [] : route[0].split("/");
    var matched = true;
    for (var j = 0; j < pattern.length; j++) {
      var segment = pattern[j]!;
      if (segment === "$") {
        j = parts.length;
        break;
      }
      if (j >= parts.length || (segment.charAt(0) !== "$" && segment !== parts[j])) {
        matched = false;
        break;
      }
    }
    if (matched && j === parts.length) {
      return route[1].map(function (index) {
        return table.files[index]!;
      });
    }
  }
  return [];
}

/** The inline script for `index.html`: match the path, add the preload links. */
export function preloadScript(table: RouteTable): string {
  return [
    "(function(){try{",
    `var preloadsFor=${preloadsFor.toString()};`,
    `var urls=preloadsFor(${JSON.stringify(table)},location.pathname);`,
    "for(var i=0;i<urls.length;i++){var l=document.createElement('link');",
    "if(/\\.css$/.test(urls[i])){l.rel='preload';l.as='style';}else{l.rel='modulepreload';}",
    "l.crossOrigin='';l.href=urls[i];document.head.appendChild(l);}",
    "}catch(e){}})();",
  ].join("");
}

/** The font files to preload: the Latin subsets of the app's two typefaces. */
export const PRELOADED_FONTS = [
  /^oxanium-latin-wght-normal\.woff2$/,
  /^jetbrains-mono-latin-wght-normal\.woff2$/,
];

/** `index.html` with `tags` placed before its entry script (so the inline script runs before any stylesheet can hold it up). */
export function insertBeforeEntry(html: string, tags: string): string {
  const at = html.search(/<script type="module"/);
  if (at !== -1) return html.slice(0, at) + tags + "\n    " + html.slice(at);
  return html.replace("</head>", `${tags}\n  </head>`);
}

/** The `required` patterns the table has no entry for. */
export function missingRoutes(table: RouteTable, required: string[]): string[] {
  const present = new Set(table.routes.map(([pattern]) => pattern));
  return required.filter((pattern) => !present.has(pattern));
}

export function routePreloadPlugin(options: {
  routesDir: string;
  /**
   * Route patterns the build must find chunks for. A pattern missing from the
   * table fails the build, rather than that page silently losing its preloads.
   */
  required?: string[];
}): Plugin {
  let base = "/";
  return {
    name: "microflow-route-preload",
    apply: "build",
    configResolved(config) {
      base = config.base;
    },
    transformIndexHtml: {
      order: "post",
      handler(html, context) {
        const bundle = context.bundle;
        if (!bundle) return html;
        const chunks: ChunkInfo[] = [];
        const fonts: string[] = [];
        for (const output of Object.values(bundle)) {
          if (output.type === "chunk") {
            chunks.push({
              fileName: output.fileName,
              isEntry: output.isEntry,
              moduleIds: output.moduleIds,
              imports: output.imports,
              css: [...(output.viteMetadata?.importedCss ?? [])],
            });
          } else {
            const names = output.names ?? (output.name ? [output.name] : []);
            if (names.some((name) => PRELOADED_FONTS.some((font) => font.test(name)))) {
              fonts.push(output.fileName);
            }
          }
        }
        if (fonts.length !== PRELOADED_FONTS.length) {
          console.warn(
            `route-preload: found ${fonts.length} of ${PRELOADED_FONTS.length} fonts to preload`,
          );
        }
        const table = buildRouteTable(chunks, options.routesDir, base);
        const missing = missingRoutes(table, options.required ?? []);
        if (missing.length > 0) {
          throw new Error(`route-preload: no chunks found for ${missing.map((p) => `"/${p}"`).join(", ")}`);
        }
        const tags = [
          ...fonts.map(
            (font) =>
              `<link rel="preload" as="font" type="font/woff2" crossorigin href="${base}${font}">`,
          ),
          `<script>${preloadScript(table)}</script>`,
        ].join("\n    ");
        return insertBeforeEntry(html, tags);
      },
    },
  };
}
