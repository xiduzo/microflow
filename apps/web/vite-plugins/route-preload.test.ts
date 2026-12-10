import { describe, expect, test } from "bun:test";
import {
  buildRouteTable,
  insertBeforeEntry,
  missingRoutes,
  preloadScript,
  preloadsFor,
  routePatternOf,
  type ChunkInfo,
} from "./route-preload";

const ROUTES = "/app/src/routes";

const chunk = (
  fileName: string,
  facade: string | null,
  imports: string[] = [],
  css: string[] = [],
): ChunkInfo => ({
  fileName,
  isEntry: false,
  moduleIds: facade ? [`${ROUTES}/${facade}`] : [],
  imports,
  css,
});

// The shape of this app's build: the TanStack Router autoCodeSplitting names.
const CHUNKS: ChunkInfo[] = [
  // The entry holds the root route and the stub of a lazy route (no chunk of their own).
  {
    ...chunk("assets/index-entry.js", null, ["assets/shared-entry.js"]),
    isEntry: true,
    moduleIds: [`${ROUTES}/__root.tsx`, `${ROUTES}/flow/$flowId/code.tsx`, "/app/src/main.tsx"],
  },
  chunk("assets/shared-entry.js", null),
  chunk("assets/dashboard.js", "index.tsx?tsr-split=component", ["assets/flow-list.js"]),
  chunk("assets/flow-list.js", null, ["assets/shared-entry.js"]),
  chunk("assets/flow-index.js", "flow/index.tsx?tsr-split=component"),
  chunk("assets/_flowId-layout.js", "flow/$flowId.tsx?tsr-split=component", ["assets/store.js"]),
  chunk("assets/store.js", null),
  chunk("assets/graph.js", "flow/$flowId/graph.tsx?tsr-split=component", ["assets/xyflow.js", "assets/store.js"], ["assets/graph.css"]),
  chunk("assets/xyflow.js", null),
  chunk("assets/code.lazy.js", "flow/$flowId/code.lazy.tsx", [], ["assets/editor.css"]),
  chunk("assets/circuit.lazy.js", "flow/$flowId/circuit.lazy.tsx"),
  chunk("assets/settings.js", "flow/$flowId/settings.tsx?tsr-split=component"),
  chunk("assets/community.js", "community/index.tsx?tsr-split=component", ["assets/flow-list.js"]),
  chunk("assets/_flowId-community.js", "community/$flowId.tsx?tsr-split=component"),
  chunk("assets/user.js", "u.$userId.tsx?tsr-split=component"),
  chunk("assets/login.js", "login.tsx?tsr-split=component"),
  // A lazy chunk that is no route.
  chunk("assets/mqtt.esm.js", null),
];

const table = buildRouteTable(CHUNKS, ROUTES);
const preloads = (pathname: string) => preloadsFor(table, pathname).sort();

describe("routePatternOf", () => {
  test("follows the router's file conventions", () => {
    expect(routePatternOf("index.tsx")).toEqual({ pattern: "", index: true });
    expect(routePatternOf("flow/index.tsx")).toEqual({ pattern: "flow", index: true });
    expect(routePatternOf("flow/$flowId.tsx")).toEqual({ pattern: "flow/$flowId", index: false });
    expect(routePatternOf("flow/$flowId/code.lazy.tsx")?.pattern).toBe("flow/$flowId/code");
    expect(routePatternOf("u.$userId.tsx")?.pattern).toBe("u/$userId");
    expect(routePatternOf("_auth/(app)/profile.tsx")?.pattern).toBe("profile");
    expect(routePatternOf("posts/route.tsx")).toEqual({ pattern: "posts", index: false });
  });

  test("is null for files that are no route", () => {
    expect(routePatternOf("__root.tsx")).toBeNull();
    expect(routePatternOf("flow/$flowId/-settings-guard.test.ts")).toBeNull();
    expect(routePatternOf("-components/card.tsx")).toBeNull();
    expect(routePatternOf("styles.css")).toBeNull();
  });
});

describe("route → chunks", () => {
  test("a flow view preloads its chunk, the flow layout and their imports, with CSS", () => {
    expect(preloads("/flow/abc123/graph")).toEqual([
      "/assets/_flowId-layout.js",
      "/assets/graph.css",
      "/assets/graph.js",
      "/assets/store.js",
      "/assets/xyflow.js",
    ]);
    expect(preloads("/flow/abc123/code")).toEqual([
      "/assets/_flowId-layout.js",
      "/assets/code.lazy.js",
      "/assets/editor.css",
      "/assets/store.js",
    ]);
    expect(preloads("/flow/local/circuit")).toEqual([
      "/assets/_flowId-layout.js",
      "/assets/circuit.lazy.js",
      "/assets/store.js",
    ]);
    expect(preloads("/flow/abc/settings")).toEqual([
      "/assets/_flowId-layout.js",
      "/assets/settings.js",
      "/assets/store.js",
    ]);
  });

  test("the flow layout alone for a bare flow URL; no sibling views", () => {
    expect(preloads("/flow/abc")).toEqual(["/assets/_flowId-layout.js", "/assets/store.js"]);
  });

  test("the dashboard and community pages", () => {
    expect(preloads("/")).toEqual(["/assets/dashboard.js", "/assets/flow-list.js"]);
    expect(preloads("/community")).toEqual(["/assets/community.js", "/assets/flow-list.js"]);
    expect(preloads("/community/xyz")).toEqual(["/assets/_flowId-community.js"]);
    expect(preloads("/u/someone")).toEqual(["/assets/user.js"]);
  });

  test("a trailing slash matches the same route", () => {
    expect(preloads("/flow/abc/graph/")).toEqual(preloads("/flow/abc/graph"));
  });

  test("chunks the entry already loads are never preloaded", () => {
    const all = table.files;
    expect(all).not.toContain("/assets/index-entry.js");
    expect(all).not.toContain("/assets/shared-entry.js");
    expect(all).not.toContain("/assets/mqtt.esm.js");
  });

  test("unknown paths preload nothing", () => {
    expect(preloads("/nope")).toEqual([]);
    expect(preloads("/flow/abc/graph/extra")).toEqual([]);
    expect(preloads("/flow/abc/unknown-view")).toEqual([]);
    expect(preloads("/assets/missing.js")).toEqual([]);
  });

  test("a static segment wins over a param at the same place", () => {
    const withStatic = buildRouteTable(
      [
        chunk("assets/param.js", "things/$id.tsx?tsr-split=component"),
        chunk("assets/new.js", "things/new.tsx?tsr-split=component"),
      ],
      ROUTES,
    );
    expect(preloadsFor(withStatic, "/things/new")).toEqual(["/assets/new.js"]);
    expect(preloadsFor(withStatic, "/things/42")).toEqual(["/assets/param.js"]);
  });

  test("a route module merged into a shared chunk (no facade) is still found", () => {
    const merged = buildRouteTable(
      [
        {
          fileName: "assets/graph.js",
          isEntry: false,
          moduleIds: ["/app/src/ui/dock.tsx", `${ROUTES}/flow/$flowId/graph.tsx?tsr-split=component`],
          imports: [],
          css: [],
        },
      ],
      ROUTES,
    );
    expect(preloadsFor(merged, "/flow/x/graph")).toEqual(["/assets/graph.js"]);
  });

  test("a splat route matches whatever follows it", () => {
    const withSplat = buildRouteTable([chunk("assets/docs.js", "docs/$.tsx")], ROUTES);
    expect(preloadsFor(withSplat, "/docs/a/b/c")).toEqual(["/assets/docs.js"]);
  });

  test("a required route without chunks is reported", () => {
    expect(missingRoutes(table, ["", "flow/$flowId/graph"])).toEqual([]);
    expect(missingRoutes(table, ["flow/$flowId/graph", "flow/$flowId/nope"])).toEqual([
      "flow/$flowId/nope",
    ]);
  });

  test("the base URL prefixes every file", () => {
    const based = buildRouteTable(CHUNKS, ROUTES, "/app/");
    expect(preloadsFor(based, "/community/xyz")).toEqual(["/app/assets/_flowId-community.js"]);
  });
});

describe("the inline script", () => {
  /** Runs the script against a fake page at `pathname`; returns the links it added. */
  function runAt(pathname: string) {
    const links: Array<Record<string, string>> = [];
    const document = {
      createElement: () => ({}) as Record<string, string>,
      head: { appendChild: (link: Record<string, string>) => links.push(link) },
    };
    new Function("document", "location", preloadScript(table))(document, { pathname });
    return links;
  }

  test("adds a modulepreload per chunk and a style preload per stylesheet", () => {
    const links = runAt("/flow/abc/graph");
    expect(links).toContainEqual({ rel: "modulepreload", crossOrigin: "", href: "/assets/graph.js" });
    expect(links).toContainEqual({
      rel: "preload",
      as: "style",
      crossOrigin: "",
      href: "/assets/graph.css",
    });
    expect(links).toHaveLength(5);
  });

  test("adds nothing on an unknown path", () => {
    expect(runAt("/does/not/exist")).toEqual([]);
  });

  test("never throws into the page", () => {
    expect(() =>
      new Function("document", "location", preloadScript(table))(undefined, { pathname: "/" }),
    ).not.toThrow();
  });
});

describe("insertBeforeEntry", () => {
  test("goes before the entry script, so no stylesheet can hold it up", () => {
    const html =
      '<head>\n    <script type="module" crossorigin src="/assets/index.js"></script>\n    <link rel="stylesheet" href="/assets/index.css">\n  </head>';
    const out = insertBeforeEntry(html, "<script>x</script>");
    expect(out.indexOf("<script>x</script>")).toBeLessThan(out.indexOf('<script type="module"'));
    expect(out.indexOf("<script>x</script>")).toBeLessThan(out.indexOf("stylesheet"));
  });
});

describe("buildRouteTable on Windows", () => {
  test("matches a backslashed routes dir against Vite's forward-slash module ids", () => {
    const toWindows = (id: string) => `C:${id}`;
    const chunks = CHUNKS.map((chunk) => ({ ...chunk, moduleIds: chunk.moduleIds.map(toWindows) }));
    const windows = buildRouteTable(chunks, `C:${ROUTES}`.replaceAll("/", "\\"));
    expect(windows).toEqual(table);
  });
});
