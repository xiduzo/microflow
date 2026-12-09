import { bindDb, createDb } from "@microflow/db";

/**
 * One-off: store `flow.preview` for every flow that lacks one.
 *
 * Not required after a deploy. Listing fills in the previews of the flows it
 * shows (see `flowContents` in `routers/flow-library.ts`); this fills the
 * whole table at once, for when that first slower list is not wanted.
 *
 *   DATABASE_URL=postgres://… bun run backfill:previews            # count only
 *   DATABASE_URL=postgres://… bun run backfill:previews -- --write # store them
 *
 * The database is named explicitly, by `DATABASE_URL` in the environment of
 * this command. Safe to run while the server is up, and to run twice: a row
 * that gained a preview meanwhile is left alone.
 */

const url = process.env.DATABASE_URL;
if (!url) {
  console.error("DATABASE_URL is not set. Name the database to backfill explicitly.");
  process.exit(1);
}
const write = process.argv.includes("--write");

let host = "(unparsed)";
try {
  const parsed = new URL(url);
  host = `${parsed.host}${parsed.pathname}`;
} catch {
  // A socket path or other non-URL string: connect anyway, show nothing of it.
}

bindDb(createDb(url));
// After the bind: the library's modules hold the handle, not the environment.
const { backfillFlowPreviews, flowsLackingPreview } = await import("./routers/flow-library");

const lacking = await flowsLackingPreview();
console.log(`${host}: ${lacking} flow(s) without a current preview`);

if (!write) {
  console.log("Dry run. Pass --write to store them.");
} else if (lacking > 0) {
  const { scanned, stored } = await backfillFlowPreviews();
  console.log(`Looked at ${scanned}, stored ${stored}.`);
  if (stored < scanned) {
    console.log(`${scanned - stored} flow(s) hold a document that could not be read; they list as empty.`);
  }
}

// The pool would keep the process alive.
process.exit(0);
