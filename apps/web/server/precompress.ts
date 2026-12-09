import { readdir, readFile, stat, unlink, writeFile } from "node:fs/promises";
import { extname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { brotliCompressSync, constants, gzipSync } from "node:zlib";

/**
 * Build step: write a `.br` and a `.gz` next to every compressible file in
 * `dist`, at the highest setting. The static server (`static-handler.ts`)
 * answers with whichever the client accepts, so nothing is compressed while
 * serving and the slow, small encodings cost build time only.
 *
 *   bun server/precompress.ts [dist]
 *
 * Run after `vite build`. A variant that is not smaller than its original is
 * not written (and one left from an earlier run is removed).
 */

/** Text-like formats, and wasm. Images, fonts in woff2 and media are already compressed. */
const COMPRESSIBLE = new Set([
  ".html",
  ".js",
  ".mjs",
  ".css",
  ".json",
  ".map",
  ".webmanifest",
  ".wasm",
  ".svg",
  ".txt",
  ".xml",
  ".ttf",
  ".otf",
  ".ico",
]);

/** Below this a compressed copy saves less than its own response headers cost. */
const MIN_BYTES = 1024;

const ENCODERS = [
  {
    extension: ".br",
    encode: (data: Uint8Array) =>
      brotliCompressSync(data, {
        params: {
          [constants.BROTLI_PARAM_QUALITY]: constants.BROTLI_MAX_QUALITY,
          [constants.BROTLI_PARAM_SIZE_HINT]: data.byteLength,
        },
      }),
  },
  { extension: ".gz", encode: (data: Uint8Array) => gzipSync(data, { level: 9 }) },
] as const;

async function filesUnder(directory: string): Promise<string[]> {
  const found: string[] = [];
  for (const entry of await readdir(directory, { withFileTypes: true })) {
    const path = join(directory, entry.name);
    if (entry.isDirectory()) found.push(...(await filesUnder(path)));
    else if (entry.isFile()) found.push(path);
  }
  return found;
}

export async function precompress(root: string) {
  let files = 0;
  let original = 0;
  const written: Record<string, number> = { ".br": 0, ".gz": 0 };

  for (const path of await filesUnder(root)) {
    if (!COMPRESSIBLE.has(extname(path).toLowerCase())) continue;
    if ((await stat(path)).size < MIN_BYTES) continue;

    const data = await readFile(path);
    files++;
    original += data.byteLength;
    for (const { extension, encode } of ENCODERS) {
      const encoded = encode(data);
      if (encoded.byteLength < data.byteLength) {
        await writeFile(path + extension, encoded);
        written[extension]! += encoded.byteLength;
      } else {
        await unlink(path + extension).catch(() => {});
        written[extension]! += data.byteLength;
      }
    }
  }
  return { files, original, brotli: written[".br"]!, gzip: written[".gz"]! };
}

const isEntry = process.argv[1] !== undefined && resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isEntry) {
  const root = resolve(process.argv[2] ?? join(fileURLToPath(new URL(".", import.meta.url)), "../dist"));
  const started = performance.now();
  const { files, original, brotli, gzip } = await precompress(root);
  const mb = (bytes: number) => `${(bytes / 1024 / 1024).toFixed(2)} MB`;
  console.log(
    `precompressed ${files} files in ${root}: ${mb(original)} -> brotli ${mb(brotli)}, gzip ${mb(gzip)} ` +
      `(${((performance.now() - started) / 1000).toFixed(1)}s)`,
  );
}
