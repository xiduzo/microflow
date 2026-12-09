import { describe, expect, test } from "bun:test";
import { Hono } from "hono";
import { acceptsGzip, compressJson } from "./compression";

const BIG = { flows: Array.from({ length: 200 }, (_, i) => ({ id: `flow-${i}`, name: "Blinky" })) };

/** Mounted as `index.ts` mounts it: on the JSON routes only. */
function app() {
  const app = new Hono();
  app.use("/trpc/*", compressJson());
  app.use("/api/public/*", compressJson());
  app.get("/trpc/flow.list", (c) => c.json(BIG));
  app.get("/trpc/binary", (c) =>
    c.body(new Uint8Array([1, 2, 3]), 200, { "Content-Type": "application/octet-stream" }),
  );
  app.get("/api/public/supporters", (c) => c.json(BIG));
  app.get("/api/auth/get-session", (c) => c.json(BIG));
  app.get("/yjs/:flowId", (c) => c.json(BIG));
  return app;
}

const get = (path: string, acceptEncoding?: string) =>
  app().request(path, { headers: acceptEncoding ? { "Accept-Encoding": acceptEncoding } : {} });

describe("compressJson", () => {
  test("a JSON response is gzipped for a client that accepts it, and reads back whole", async () => {
    const response = await get("/trpc/flow.list", "gzip, deflate, br");

    expect(response.headers.get("Content-Encoding")).toBe("gzip");
    expect(response.headers.get("Vary")).toContain("Accept-Encoding");
    expect(response.headers.get("Content-Length")).toBeNull();
    const compressed = new Uint8Array(await response.arrayBuffer());
    expect(compressed.byteLength).toBeLessThan(JSON.stringify(BIG).length / 4);
    expect(JSON.parse(new TextDecoder().decode(Bun.gunzipSync(compressed)))).toEqual(BIG);
  });

  test("the public API is covered too", async () => {
    const response = await get("/api/public/supporters", "gzip");

    expect(response.headers.get("Content-Encoding")).toBe("gzip");
  });

  test("a client that does not accept gzip gets the plain body", async () => {
    for (const accept of [undefined, "identity", "br", "gzip;q=0"]) {
      const response = await get("/trpc/flow.list", accept);

      expect(response.headers.get("Content-Encoding")).toBeNull();
      expect(await response.json()).toEqual(BIG);
    }
  });

  test("a non-JSON response is left alone", async () => {
    const response = await get("/trpc/binary", "gzip");

    expect(response.headers.get("Content-Encoding")).toBeNull();
    expect(new Uint8Array(await response.arrayBuffer())).toEqual(new Uint8Array([1, 2, 3]));
  });

  test("the websocket path and the auth handler are not wrapped", async () => {
    for (const path of ["/yjs/flow-1", "/api/auth/get-session"]) {
      const response = await get(path, "gzip");

      expect(response.headers.get("Content-Encoding")).toBeNull();
    }
  });
});

describe("acceptsGzip", () => {
  test("reads the header as a list with weights", () => {
    expect(acceptsGzip("gzip")).toBe(true);
    expect(acceptsGzip("br;q=1.0, gzip;q=0.8, *;q=0.1")).toBe(true);
    expect(acceptsGzip("*")).toBe(true);
    expect(acceptsGzip("gzip;q=0")).toBe(false);
    expect(acceptsGzip("br, deflate")).toBe(false);
    expect(acceptsGzip(undefined)).toBe(false);
  });
});
