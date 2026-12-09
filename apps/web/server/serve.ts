import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createStaticHandler } from "./static-handler";

/**
 * The production web server: `dist` over HTTP, on Bun. Everything about what
 * is served and how is in `static-handler.ts`; this file only binds the port.
 *
 *   bun server/serve.ts [--host 0.0.0.0] [--port 3001] [--root dist]
 *
 * `HOST` and `PORT` are read when the flags are absent. The defaults are
 * `localhost:3001`; the container passes `--host 0.0.0.0`.
 */

// Only what this file uses of Bun, declared here so the web app's type-check
// does not take on Bun's globals.
declare const Bun: {
  file(path: string): BodyInit;
  serve(options: {
    hostname: string;
    port: number;
    fetch(request: Request): Response | Promise<Response>;
    error?(error: Error): Response;
  }): { hostname: string; port: number; stop(closeActiveConnections?: boolean): Promise<void> };
};

function flag(name: string): string | undefined {
  const args = process.argv.slice(2);
  const index = args.indexOf(`--${name}`);
  if (index !== -1) return args[index + 1];
  return args.find((arg) => arg.startsWith(`--${name}=`))?.slice(name.length + 3);
}

const here = fileURLToPath(new URL(".", import.meta.url));
const root = resolve(flag("root") ?? join(here, "../dist"));
const hostname = flag("host") ?? process.env.HOST ?? "localhost";
const port = Number(flag("port") ?? process.env.PORT ?? 3001);
if (!Number.isInteger(port) || port < 0 || port > 65535) {
  console.error(`Not a port: ${flag("port") ?? process.env.PORT}`);
  process.exit(1);
}

const handler = await createStaticHandler({ root, body: (path) => Bun.file(path) });

const server = Bun.serve({
  hostname,
  port,
  fetch: handler,
  error(error) {
    console.error("[web] request failed", error);
    return new Response("Internal Server Error", { status: 500 });
  },
});

console.log(
  `[web] serving ${root} on http://${server.hostname}:${server.port} ` +
    `(${handler.stats.files} files, ${handler.stats.precompressed} precompressed)`,
);
if (handler.stats.precompressed === 0) {
  console.warn("[web] no precompressed files found: run `bun run build:compress` after the build");
}

// A deploy stops the container with SIGTERM: finish what is in flight and go.
for (const signal of ["SIGTERM", "SIGINT"] as const) {
  process.on(signal, () => {
    void server.stop().then(() => process.exit(0));
  });
}
