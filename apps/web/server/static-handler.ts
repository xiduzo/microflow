import { readdir, readFile, stat } from "node:fs/promises";
import { extname, join } from "node:path";

/**
 * The production web server's request handler: the built app (`dist`) as
 * static files.
 *
 * - **What can be served is decided at start-up.** `dist` is walked once into
 *   a table keyed by URL path. A request is a lookup in that table and never
 *   a path handed to the filesystem, so `..`, encoded separators and absolute
 *   paths have nothing to escape from: they are simply not keys.
 * - **Compression is done at build time** (`precompress.ts`). A file with a
 *   `.br` or `.gz` neighbour is answered with the smallest encoding the client
 *   accepts; nothing is compressed per request.
 * - **Caching follows how the file is named.** Everything under `/assets/`
 *   has a content hash in its name and is immutable for a year. `index.html`
 *   and the other root files keep their name across deploys, so they are
 *   revalidated on every use (`no-cache`, with an ETag for a cheap 304).
 * - **Routes fall back to `index.html`; files do not.** A path that names no
 *   file is the client router's when it looks like a route, and a 404 when it
 *   looks like a file (under `/assets/`, or with a static file's extension).
 *   A missing chunk answered with HTML would fail as a MIME error in the
 *   browser, long after the real cause.
 */

const MIME_TYPES: Record<string, string> = {
  ".html": "text/html; charset=utf-8",
  ".js": "text/javascript; charset=utf-8",
  ".mjs": "text/javascript; charset=utf-8",
  ".css": "text/css; charset=utf-8",
  ".json": "application/json; charset=utf-8",
  ".map": "application/json; charset=utf-8",
  ".webmanifest": "application/manifest+json; charset=utf-8",
  ".wasm": "application/wasm",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".jpg": "image/jpeg",
  ".jpeg": "image/jpeg",
  ".gif": "image/gif",
  ".webp": "image/webp",
  ".avif": "image/avif",
  ".ico": "image/x-icon",
  ".woff": "font/woff",
  ".woff2": "font/woff2",
  ".ttf": "font/ttf",
  ".otf": "font/otf",
  ".txt": "text/plain; charset=utf-8",
  ".xml": "application/xml; charset=utf-8",
  ".pdf": "application/pdf",
  ".mp4": "video/mp4",
  ".webm": "video/webm",
  ".mp3": "audio/mpeg",
  ".wav": "audio/wav",
};

export const IMMUTABLE = "public, max-age=31536000, immutable";
export const REVALIDATE = "no-cache";

/** The precompressed encodings, best first, with the extension each is stored under. */
const ENCODINGS = [
  { name: "br", extension: ".br" },
  { name: "gzip", extension: ".gz" },
] as const;
type EncodingName = (typeof ENCODINGS)[number]["name"];

type Variant = { path: string; size: number };
type StaticFile = Variant & {
  type: string;
  cacheControl: string;
  etag: string;
  variants: Partial<Record<EncodingName, Variant>>;
};

export type StaticHandlerOptions = {
  /** The directory to serve: the app's `dist`. */
  root: string;
  /**
   * The body for a file on disk. Defaults to reading it into memory; the Bun
   * entry passes `Bun.file`, which streams from the file descriptor.
   */
  body?: (path: string) => BodyInit | Promise<BodyInit>;
};

export type StaticHandler = ((request: Request) => Promise<Response>) & {
  /** How many files can be served, and how many of them have a precompressed variant. */
  stats: { files: number; precompressed: number };
};

/** Every file under `directory`, as `[urlPath, diskPath]`. */
async function walk(directory: string, urlPrefix = ""): Promise<Array<[string, string]>> {
  const found: Array<[string, string]> = [];
  for (const entry of await readdir(directory, { withFileTypes: true })) {
    const diskPath = join(directory, entry.name);
    const urlPath = `${urlPrefix}/${entry.name}`;
    // Regular files and directories only: a symlink could point outside `root`.
    if (entry.isDirectory()) found.push(...(await walk(diskPath, urlPath)));
    else if (entry.isFile()) found.push([urlPath, diskPath]);
  }
  return found;
}

/**
 * The encodings a client accepts, from its `Accept-Encoding` header. An
 * encoding with `q=0` is refused; `*` accepts whatever is not named.
 */
export function acceptedEncodings(header: string | null): Set<EncodingName> {
  const accepted = new Set<EncodingName>();
  if (!header) return accepted;
  const weights = new Map<string, number>();
  for (const part of header.split(",")) {
    const [name, ...params] = part.trim().toLowerCase().split(";");
    if (!name) continue;
    const q = params.map((param) => param.trim()).find((param) => param.startsWith("q="));
    const weight = q === undefined ? 1 : Number(q.slice(2));
    weights.set(name, Number.isNaN(weight) ? 0 : weight);
  }
  for (const { name } of ENCODINGS) {
    const weight = weights.get(name) ?? weights.get("*") ?? 0;
    if (weight > 0) accepted.add(name);
  }
  return accepted;
}

/** Whether a path that matched no file names a file (404) rather than a route (the app). */
function looksLikeFile(pathname: string): boolean {
  if (pathname === "/assets" || pathname.startsWith("/assets/")) return true;
  const lastSegment = pathname.slice(pathname.lastIndexOf("/") + 1);
  const extension = extname(lastSegment).toLowerCase();
  return extension in MIME_TYPES || ENCODINGS.some((encoding) => encoding.extension === extension);
}

const text = (status: number, message: string, headers: Record<string, string> = {}) =>
  new Response(message, {
    status,
    headers: {
      "Content-Type": "text/plain; charset=utf-8",
      "Cache-Control": "no-store",
      "X-Content-Type-Options": "nosniff",
      ...headers,
    },
  });

export async function createStaticHandler(options: StaticHandlerOptions): Promise<StaticHandler> {
  const body = options.body ?? ((path: string) => readFile(path) as Promise<BodyInit>);

  const onDisk = new Map<string, { path: string; size: number; mtimeMs: number }>();
  for (const [urlPath, diskPath] of await walk(options.root)) {
    const info = await stat(diskPath);
    onDisk.set(urlPath, { path: diskPath, size: info.size, mtimeMs: info.mtimeMs });
  }

  const files = new Map<string, StaticFile>();
  for (const [urlPath, info] of onDisk) {
    // A precompressed neighbour is a variant of its original, not a file of its own.
    const sidecarOf = ENCODINGS.find((encoding) => urlPath.endsWith(encoding.extension));
    if (sidecarOf && onDisk.has(urlPath.slice(0, -sidecarOf.extension.length))) continue;

    const variants: StaticFile["variants"] = {};
    for (const encoding of ENCODINGS) {
      const variant = onDisk.get(urlPath + encoding.extension);
      // Only one that is smaller, and not older than the file it stands for.
      if (variant && variant.size < info.size && variant.mtimeMs >= info.mtimeMs) {
        variants[encoding.name] = { path: variant.path, size: variant.size };
      }
    }

    files.set(urlPath, {
      path: info.path,
      size: info.size,
      type: MIME_TYPES[extname(urlPath).toLowerCase()] ?? "application/octet-stream",
      cacheControl: urlPath.startsWith("/assets/") ? IMMUTABLE : REVALIDATE,
      etag: `W/"${info.size.toString(16)}-${Math.floor(info.mtimeMs).toString(16)}"`,
      variants,
    });
  }

  const index = files.get("/index.html");
  if (!index) throw new Error(`${options.root} holds no index.html: build the app first`);

  async function respond(request: Request, file: StaticFile): Promise<Response> {
    const hasVariants = Object.keys(file.variants).length > 0;
    const headers = new Headers({
      "Content-Type": file.type,
      "Cache-Control": file.cacheControl,
      ETag: file.etag,
      "X-Content-Type-Options": "nosniff",
    });
    // The same URL has several representations.
    if (hasVariants) headers.set("Vary", "Accept-Encoding");

    const ifNoneMatch = request.headers.get("If-None-Match");
    if (ifNoneMatch && ifNoneMatch.split(",").some((tag) => tag.trim() === file.etag)) {
      return new Response(null, { status: 304, headers });
    }

    let chosen: Variant = file;
    if (hasVariants) {
      const accepted = acceptedEncodings(request.headers.get("Accept-Encoding"));
      const encoding = ENCODINGS.find(({ name }) => accepted.has(name) && file.variants[name]);
      if (encoding) {
        chosen = file.variants[encoding.name]!;
        headers.set("Content-Encoding", encoding.name);
      }
    }
    headers.set("Content-Length", String(chosen.size));

    if (request.method === "HEAD") return new Response(null, { status: 200, headers });
    return new Response(await body(chosen.path), { status: 200, headers });
  }

  const handler = async (request: Request): Promise<Response> => {
    if (request.method !== "GET" && request.method !== "HEAD") {
      return text(405, "Method Not Allowed", { Allow: "GET, HEAD" });
    }

    let pathname: string;
    try {
      pathname = decodeURIComponent(new URL(request.url).pathname);
    } catch {
      return text(400, "Bad Request");
    }

    const file = files.get(pathname);
    if (file) return respond(request, file);
    if (looksLikeFile(pathname)) return text(404, "Not Found");
    return respond(request, index);
  };

  return Object.assign(handler, {
    stats: {
      files: files.size,
      precompressed: [...files.values()].filter((file) => Object.keys(file.variants).length > 0)
        .length,
    },
  });
}
