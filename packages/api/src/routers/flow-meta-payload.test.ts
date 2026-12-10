import { beforeEach, expect, mock, test } from "bun:test";
import { gzipSync } from "node:zlib";
import { user } from "@microflow/db/schema/auth";
import { useTestDb } from "@microflow/db/testing";
import type { FlowEdge, FlowNode } from "@microflow/collab/server";

/**
 * What the settings page and the access check download for one flow of 200
 * nodes: `flow.get` (the document, base64) against `flow.getMeta` (no
 * document), as the JSON the client receives, and the server time of each.
 */

// The production invite mailer reaches Resend and the server env at import.
mock.module("./invite-mailer", () => ({ resendInviteMailer: async () => {} }));
const { flowRouter } = await import("./flow");

const OWNER = "user-owner";
const VIEWER = "user-viewer";
const NODES = 200;
const RUNS = 20;

function bigFlow(): { nodes: FlowNode[]; edges: FlowEdge[] } {
  const nodes: FlowNode[] = [];
  const edges: FlowEdge[] = [];
  for (let i = 0; i < NODES; i++) {
    nodes.push({
      id: `oscillator-${i}-${(i * 7919).toString(36)}`,
      type: "Oscillator",
      position: { x: (i % 20) * 440 + 0.123456 * i, y: Math.floor(i / 20) * 260 + 0.654321 * i },
      data: {
        instance: "Oscillator",
        tags: ["value", "source", "time-based"],
        waveform: "sinus",
        period: 1000,
        amplitude: 1,
        phase: 0,
        shift: 0,
        autoStart: true,
        group: "transform",
        label: "Oscillator",
        description: "Generate a repeating wave of values over time",
        icon: "AudioWaveformIcon",
      },
    });
    if (i > 0) {
      edges.push({
        id: `edge-${i}`,
        source: nodes[i - 1]!.id,
        sourceHandle: "out",
        target: nodes[i]!.id,
        targetHandle: "in",
        type: "animated",
      });
    }
  }
  return { nodes, edges };
}

const caller = (id: string) =>
  flowRouter.createCaller({ session: { user: { id, name: id, email: `${id}@example.com` } } } as never);

beforeEach(async () => {
  const db = await useTestDb();
  await db.insert(user).values(
    [OWNER, VIEWER].map((id) => ({ id, name: id, email: `${id}@example.com` })),
  );
});

/** Median server time of `run` over RUNS calls, after one warm-up. */
async function medianMs(run: () => Promise<unknown>): Promise<number> {
  await run();
  const times: number[] = [];
  for (let i = 0; i < RUNS; i++) {
    const start = performance.now();
    await run();
    times.push(performance.now() - start);
  }
  times.sort((a, b) => a - b);
  return times[Math.floor(times.length / 2)]!;
}

test("getMeta carries a 200-node flow's metadata without its document", async () => {
  const owner = caller(OWNER);
  const created = await owner.createFromImport({ name: "Big", ...bigFlow() });
  const id = created!.id;
  await owner.addCollaborator({ flowId: id, userId: VIEWER, role: "viewer" });

  const full = await owner.get({ id });
  const meta = await owner.getMeta({ id });
  const fullBytes = Buffer.byteLength(JSON.stringify(full));
  const metaBytes = Buffer.byteLength(JSON.stringify(meta));
  const fullMs = await medianMs(() => owner.get({ id }));
  const metaMs = await medianMs(() => owner.getMeta({ id }));
  console.log(
    `[flow.get vs flow.getMeta] ${NODES} nodes: ` +
      `${(fullBytes / 1e3).toFixed(1)} kB (${(gzipSync(JSON.stringify(full)).byteLength / 1e3).toFixed(1)} kB gzip), ${fullMs.toFixed(2)} ms → ` +
      `${(metaBytes / 1e3).toFixed(2)} kB (${(gzipSync(JSON.stringify(meta)).byteLength / 1e3).toFixed(2)} kB gzip), ${metaMs.toFixed(2)} ms`,
  );

  // Everything the settings page reads, and nothing of the document.
  const { ydocBase64, ...rest } = full;
  expect(ydocBase64).not.toBeNull();
  expect(meta).toEqual(rest);
  expect(meta).not.toHaveProperty("ydocBase64");
  expect(metaBytes).toBeLessThan(1_500);
  expect(metaBytes * 20).toBeLessThan(fullBytes);
});
