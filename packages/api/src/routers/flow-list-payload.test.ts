import { beforeEach, expect, test } from "bun:test";
import { gzipSync } from "node:zlib";
import { user } from "@microflow/db/schema/auth";
import { useTestDb } from "@microflow/db/testing";
import type { FlowEdge, FlowNode } from "@microflow/collab/server";
import { createFlow, listFlows } from "./flow-library";

/**
 * What the overview downloads: `flow.list` for 30 flows of 200 nodes, as the
 * JSON the client receives. The thumbnails draw boxes and wires from it, so
 * it carries positions, sizes and edge ends, and no node configuration.
 */

const OWNER = "user-owner";
const FLOWS = 30;
const NODES_PER_FLOW = 200;

// Node configuration as the editor stores it (defaults resolved, label, icon).
const DATA: Array<[string, Record<string, unknown>]> = [
  [
    "Button",
    {
      instance: "Button",
      tags: ["trigger", "source"],
      pin: 2,
      isPullup: true,
      isPulldown: false,
      holdtime: 500,
      group: "sense",
      label: "Button",
      description: "Detect when a physical button is pressed or released",
      icon: "PointerIcon",
    },
  ],
  [
    "Led",
    {
      instance: "Led",
      tags: ["action"],
      pin: 9,
      group: "express",
      label: "LED",
      description: "Turn an LED on or off, or dim it by controlling brightness via PWM",
      icon: "LightbulbIcon",
    },
  ],
  [
    "Oscillator",
    {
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
  ],
];

function bigFlow(seed: number): { nodes: FlowNode[]; edges: FlowEdge[] } {
  const nodes: FlowNode[] = [];
  const edges: FlowEdge[] = [];
  for (let i = 0; i < NODES_PER_FLOW; i++) {
    const [type, data] = DATA[i % DATA.length]!;
    nodes.push({
      id: `${type.toLowerCase()}-${seed}-${i}-${(i * 7919 + seed).toString(36)}`,
      type,
      // Dragged nodes land on fractional positions.
      position: { x: (i % 20) * 440 + 0.123456 * i, y: Math.floor(i / 20) * 260 + 0.654321 * i },
      data,
      ...(i % 10 === 0 ? { width: 320.5, height: 180.25 } : {}),
    });
    if (i > 0) {
      edges.push({
        id: `edge-${seed}-${i}`,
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

beforeEach(async () => {
  const db = await useTestDb();
  await db.insert(user).values({ id: OWNER, name: "Olive", email: "olive@example.com" });
});

test("the overview's list of 30 flows of 200 nodes stays small", async () => {
  for (let seed = 0; seed < FLOWS; seed++) {
    await createFlow(OWNER, { name: `Flow ${seed}`, ...bigFlow(seed) });
  }

  const list = await listFlows(OWNER);
  const body = Buffer.from(JSON.stringify(list));
  const gzip = gzipSync(body).byteLength;
  console.log(
    `[flow.list] ${FLOWS}×${NODES_PER_FLOW}: ${(body.byteLength / 1e6).toFixed(2)} MB raw, ${(gzip / 1e3).toFixed(0)} kB gzip`,
  );

  expect(list.owned).toHaveLength(FLOWS);
  expect(list.owned.every((f) => f.nodes.length === NODES_PER_FLOW)).toBe(true);
  // With node configuration it was 2.8 MB raw, 237 kB gzip.
  expect(body.byteLength).toBeLessThan(1_000_000);
  expect(gzip).toBeLessThan(120_000);
});
