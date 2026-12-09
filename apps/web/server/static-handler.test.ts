import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { mkdir, mkdtemp, rm, symlink, utimes, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { brotliDecompressSync, gunzipSync } from "node:zlib";
import { precompress } from "./precompress";
import {
  IMMUTABLE,
  REVALIDATE,
  acceptedEncodings,
  createStaticHandler,
  type StaticHandler,
} from "./static-handler";

/**
 * The static server's handler on a real directory, compressed by the real
 * build step. Requests are plain `Request` objects: no port is opened.
 */

const INDEX = `<!doctype html><title>Microflow</title><div id="app"></div>${"<!-- shell -->".repeat(100)}`;
const SCRIPT = `export const answer = 42;\n${"// padding so the file is worth compressing\n".repeat(80)}`;
const WASM = new Uint8Array(8192).map((_, i) => (i < 4 ? [0, 0x61, 0x73, 0x6d][i]! : i % 7));
const SECRET = "DATABASE_URL=postgres://do-not-serve";

let workspace: string;
let root: string;
let handle: StaticHandler;

beforeAll(async () => {
  workspace = await mkdtemp(join(tmpdir(), "microflow-static-"));
  root = join(workspace, "dist");
  await mkdir(join(root, "assets"), { recursive: true });
  await writeFile(join(root, "index.html"), INDEX);
  await writeFile(join(root, "favicon.ico"), new Uint8Array([0, 0, 1, 0]));
  await writeFile(join(root, "site.webmanifest"), `{"name":"Microflow"}`);
  await writeFile(join(root, "assets", "index-B14WImlo.js"), SCRIPT);
  await writeFile(join(root, "assets", "tiny-Co3qMtFm.css"), "a{color:red}");
  await writeFile(join(root, "assets", "runtime_bg-B0BHhBKL.wasm"), WASM);
  // Outside the served directory, next to it: what a traversal would be after.
  await writeFile(join(workspace, ".env"), SECRET);
  await symlink(join(workspace, ".env"), join(root, "assets", "linked.txt"));

  await precompress(root);
  handle = await createStaticHandler({ root });
});

afterAll(async () => {
  await rm(workspace, { recursive: true, force: true });
});

const get = (path: string, headers: Record<string, string> = {}, method = "GET") =>
  handle(new Request(`http://web.test${path}`, { method, headers }));
const bytes = async (response: Response) => new Uint8Array(await response.arrayBuffer());

describe("hashed assets", () => {
  test("are immutable for a year, with their own MIME type", async () => {
    const script = await get("/assets/index-B14WImlo.js");

    expect(script.status).toBe(200);
    expect(script.headers.get("Cache-Control")).toBe(IMMUTABLE);
    expect(IMMUTABLE).toBe("public, max-age=31536000, immutable");
    expect(script.headers.get("Content-Type")).toBe("text/javascript; charset=utf-8");
    expect(script.headers.get("X-Content-Type-Options")).toBe("nosniff");
    expect(await script.text()).toBe(SCRIPT);

    const css = await get("/assets/tiny-Co3qMtFm.css");
    expect(css.headers.get("Content-Type")).toBe("text/css; charset=utf-8");
    expect(css.headers.get("Cache-Control")).toBe(IMMUTABLE);
  });

  test("wasm is served as application/wasm, so the browser can stream-compile it", async () => {
    const wasm = await get("/assets/runtime_bg-B0BHhBKL.wasm");

    expect(wasm.headers.get("Content-Type")).toBe("application/wasm");
    expect(wasm.headers.get("Cache-Control")).toBe(IMMUTABLE);
    expect(await bytes(wasm)).toEqual(WASM);
  });
});

describe("precompressed variants", () => {
  test("brotli is preferred when the client accepts it", async () => {
    const response = await get("/assets/index-B14WImlo.js", { "Accept-Encoding": "gzip, deflate, br" });

    expect(response.headers.get("Content-Encoding")).toBe("br");
    expect(response.headers.get("Vary")).toBe("Accept-Encoding");
    const body = await bytes(response);
    expect(response.headers.get("Content-Length")).toBe(String(body.byteLength));
    expect(body.byteLength).toBeLessThan(SCRIPT.length);
    expect(brotliDecompressSync(body).toString()).toBe(SCRIPT);
    // The encoding changes the bytes, never the type or the caching.
    expect(response.headers.get("Content-Type")).toBe("text/javascript; charset=utf-8");
    expect(response.headers.get("Cache-Control")).toBe(IMMUTABLE);
  });

  test("gzip is used when brotli is not accepted", async () => {
    for (const accept of ["gzip", "gzip, deflate", "br;q=0, gzip"]) {
      const response = await get("/assets/index-B14WImlo.js", { "Accept-Encoding": accept });

      expect(response.headers.get("Content-Encoding")).toBe("gzip");
      expect(gunzipSync(await bytes(response)).toString()).toBe(SCRIPT);
    }
  });

  test("wasm is precompressed too, and keeps its MIME type", async () => {
    const response = await get("/assets/runtime_bg-B0BHhBKL.wasm", { "Accept-Encoding": "br" });

    expect(response.headers.get("Content-Encoding")).toBe("br");
    expect(response.headers.get("Content-Type")).toBe("application/wasm");
    expect(new Uint8Array(brotliDecompressSync(await bytes(response)))).toEqual(WASM);
  });

  test("a client that accepts neither gets the file as it is", async () => {
    for (const accept of [undefined, "identity", "deflate", "br;q=0, gzip;q=0"]) {
      const response = await get(
        "/assets/index-B14WImlo.js",
        accept ? { "Accept-Encoding": accept } : {},
      );

      expect(response.headers.get("Content-Encoding")).toBeNull();
      expect(response.headers.get("Content-Length")).toBe(String(SCRIPT.length));
      // Still varies: a cache must not hand this copy to a brotli client, or the reverse.
      expect(response.headers.get("Vary")).toBe("Accept-Encoding");
      expect(await response.text()).toBe(SCRIPT);
    }
  });

  test("a file too small to be worth it has no variant and does not vary", async () => {
    const response = await get("/assets/tiny-Co3qMtFm.css", { "Accept-Encoding": "br, gzip" });

    expect(response.headers.get("Content-Encoding")).toBeNull();
    expect(response.headers.get("Vary")).toBeNull();
    expect(await response.text()).toBe("a{color:red}");
  });

  test("the compressed files themselves are not addressable", async () => {
    for (const path of ["/assets/index-B14WImlo.js.br", "/assets/index-B14WImlo.js.gz", "/index.html.br"]) {
      expect((await get(path)).status).toBe(404);
    }
  });

  test("a variant older than its file is ignored", async () => {
    const stale = join(workspace, "stale");
    await mkdir(stale);
    await writeFile(join(stale, "index.html"), INDEX);
    await precompress(stale);
    const past = new Date(Date.now() - 60_000);
    await utimes(join(stale, "index.html.br"), past, past);
    await utimes(join(stale, "index.html.gz"), past, past);

    const handler = await createStaticHandler({ root: stale });
    const response = await handler(
      new Request("http://web.test/", { headers: { "Accept-Encoding": "br, gzip" } }),
    );

    expect(response.headers.get("Content-Encoding")).toBeNull();
    expect(await response.text()).toBe(INDEX);
  });
});

describe("index.html and the SPA fallback", () => {
  test("index.html is revalidated on every use", async () => {
    for (const path of ["/", "/index.html"]) {
      const response = await get(path);

      expect(response.status).toBe(200);
      expect(response.headers.get("Cache-Control")).toBe(REVALIDATE);
      expect(REVALIDATE).toBe("no-cache");
      expect(response.headers.get("Content-Type")).toBe("text/html; charset=utf-8");
      expect(await response.text()).toBe(INDEX);
    }
  });

  test("a route the client router owns gets the app, uncached", async () => {
    for (const path of [
      "/flow/abc123/graph",
      "/community",
      "/community/",
      "/u/user-1",
      "/u/jane.doe",
      "/flow/abc?tab=code",
    ]) {
      const response = await get(path, { "Accept-Encoding": "br" });

      expect(response.status).toBe(200);
      expect(response.headers.get("Cache-Control")).toBe(REVALIDATE);
      expect(response.headers.get("Content-Type")).toBe("text/html; charset=utf-8");
      expect(response.headers.get("Content-Encoding")).toBe("br");
      expect(brotliDecompressSync(await bytes(response)).toString()).toBe(INDEX);
    }
  });

  test("a missing asset is a 404, never the app's HTML", async () => {
    for (const path of [
      "/assets/index-OLDHASH.js",
      "/assets/runtime_bg-OLDHASH.wasm",
      "/assets/no-extension",
      "/assets/",
      "/old-chunk.js",
      "/flow/abc/missing.wasm",
      "/nested/styles.css",
      "/robots.txt",
      "/app.js.map",
    ]) {
      const response = await get(path, { Accept: "text/html" });

      expect(response.status).toBe(404);
      expect(response.headers.get("Content-Type")).toBe("text/plain; charset=utf-8");
      expect(response.headers.get("Cache-Control")).toBe("no-store");
      expect(await response.text()).not.toContain("<!doctype html>");
    }
  });

  test("root files that keep their name are revalidated, not immutable", async () => {
    const icon = await get("/favicon.ico");
    expect(icon.headers.get("Content-Type")).toBe("image/x-icon");
    expect(icon.headers.get("Cache-Control")).toBe(REVALIDATE);

    const manifest = await get("/site.webmanifest");
    expect(manifest.headers.get("Content-Type")).toBe("application/manifest+json; charset=utf-8");
    expect(manifest.headers.get("Cache-Control")).toBe(REVALIDATE);
  });
});

describe("revalidation", () => {
  test("a matching If-None-Match is answered 304 with no body", async () => {
    const first = await get("/index.html");
    const etag = first.headers.get("ETag")!;
    expect(etag).toMatch(/^W\/"[0-9a-f]+-[0-9a-f]+"$/);

    const second = await get("/index.html", { "If-None-Match": etag });
    expect(second.status).toBe(304);
    expect(second.headers.get("Cache-Control")).toBe(REVALIDATE);
    expect(await second.text()).toBe("");

    const changed = await get("/index.html", { "If-None-Match": 'W/"something-else"' });
    expect(changed.status).toBe(200);
  });
});

describe("methods", () => {
  test("HEAD answers with the headers and no body", async () => {
    const response = await get("/assets/index-B14WImlo.js", { "Accept-Encoding": "gzip" }, "HEAD");

    expect(response.status).toBe(200);
    expect(response.headers.get("Content-Encoding")).toBe("gzip");
    expect(Number(response.headers.get("Content-Length"))).toBeGreaterThan(0);
    expect(await response.text()).toBe("");
  });

  test("anything but GET and HEAD is refused", async () => {
    for (const method of ["POST", "PUT", "DELETE", "PATCH"]) {
      const response = await get("/index.html", {}, method);

      expect(response.status).toBe(405);
      expect(response.headers.get("Allow")).toBe("GET, HEAD");
    }
  });
});

describe("path traversal", () => {
  // `Request` normalises `..` itself, so the raw forms are sent as a client
  // that does not would send them: percent-encoded.
  const attempts = [
    "/../.env",
    "/assets/../../.env",
    "/%2e%2e/.env",
    "/%2e%2e%2f.env",
    "/..%2f.env",
    "/assets/..%2f..%2f.env",
    "/assets/%2e%2e%2f%2e%2e%2f.env",
    "/..%5c.env",
    "/assets/..%252f..%252f.env",
    "//.env",
    "/.env",
    `/${encodeURIComponent(join("..", ".env"))}`,
    "/assets/index-B14WImlo.js/../../../.env",
    "/%00/../.env",
    "/assets/linked.txt",
  ];

  test("nothing outside the served directory is ever returned", async () => {
    for (const path of attempts) {
      const response = await get(path);
      const body = await response.text();

      expect(body).not.toContain("DATABASE_URL");
      // Either refused, or the app shell for the client router to 404.
      expect([INDEX, "Not Found", "Bad Request"]).toContain(body);
    }
  });

  test("an absolute path on disk is not a URL path", async () => {
    const response = await get(encodeURI(join(workspace, ".env")));

    expect(await response.text()).not.toContain("DATABASE_URL");
  });

  test("a symlink inside the directory is not followed", async () => {
    expect((await get("/assets/linked.txt")).status).toBe(404);
  });

  test("a malformed escape is a 400", async () => {
    expect((await get("/%E0%A4%A")).status).toBe(400);
  });
});

describe("acceptedEncodings", () => {
  test("reads names, weights and the wildcard", () => {
    expect([...acceptedEncodings("gzip, deflate, br")]).toEqual(["br", "gzip"]);
    expect([...acceptedEncodings("br;q=1.0, gzip;q=0.8, *;q=0.1")]).toEqual(["br", "gzip"]);
    expect([...acceptedEncodings("*")]).toEqual(["br", "gzip"]);
    expect([...acceptedEncodings("*;q=0, gzip")]).toEqual(["gzip"]);
    expect([...acceptedEncodings("br;q=0")]).toEqual([]);
    expect([...acceptedEncodings("identity")]).toEqual([]);
    expect([...acceptedEncodings(null)]).toEqual([]);
  });
});

describe("start-up", () => {
  test("a directory with no index.html is refused", async () => {
    const empty = join(workspace, "empty");
    await mkdir(empty);

    await expect(createStaticHandler({ root: empty })).rejects.toThrow("no index.html");
  });

  test("reports what it will serve", () => {
    // index.html, favicon, manifest, script, css, wasm: the symlink and the variants are not files.
    expect(handle.stats).toEqual({ files: 6, precompressed: 3 });
  });
});
