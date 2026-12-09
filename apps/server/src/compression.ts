import type { MiddlewareHandler } from "hono";
import { compress } from "hono/compress";

/**
 * Gzip for the JSON this server answers with (tRPC and the public API): a
 * flow list is megabytes of repetitive JSON and compresses to a few percent.
 *
 * Mounted per route, never on `/*`: the `/yjs` websocket upgrade and the
 * `/api/auth` handler stay untouched. A response with no compressible content
 * type, or for a client that does not accept gzip, passes through as it is.
 * The body is compressed as a stream and never buffered, so a streamed tRPC
 * response would still stream; that also means there is no size threshold
 * (these responses carry no `Content-Length` to judge by).
 *
 * A runtime without `CompressionStream` serves uncompressed rather than fail.
 */
export function compressJson(): MiddlewareHandler {
  if (typeof CompressionStream === "undefined") {
    console.warn("[server] CompressionStream is unavailable; responses are sent uncompressed");
    return (_c, next) => next();
  }
  const gzip = compress({ encoding: "gzip" });
  return async (c, next) => {
    if (!acceptsGzip(c.req.header("Accept-Encoding"))) return next();
    await gzip(c, next);
    // The same URL now has two representations.
    c.res.headers.append("Vary", "Accept-Encoding");
  };
}

/** Whether an `Accept-Encoding` value takes gzip (`gzip;q=0` refuses it). */
export function acceptsGzip(header: string | undefined): boolean {
  if (!header) return false;
  return header.split(",").some((part) => {
    const [name, ...params] = part.trim().toLowerCase().split(";");
    if (name !== "gzip" && name !== "*") return false;
    const q = params.map((param) => param.trim()).find((param) => param.startsWith("q="));
    return q === undefined || Number(q.slice(2)) > 0;
  });
}
