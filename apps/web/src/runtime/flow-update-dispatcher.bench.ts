/**
 * What does one accepted edit cost on the way to the runtime?
 *
 * `FlowUpdateDispatcher` observes every doc change — local edits and remote
 * sync arrivals alike. It used to build the whole `FlowUpdate`, key it (sort
 * and `JSON.stringify` the whole flow) to skip a no-op, and send the whole flow
 * across IPC or into wasm, which serialises it again. It now sends a delta of
 * what changed (ADR-0005). "before" below is an inline re-implementation of the
 * whole-flow path; both columns include serialising what crosses.
 *
 * Run: bun run bench (from apps/web)
 */

import { FlowDocument, type FlowNode } from "@microflow/collab";
import { projectFlowStructure } from "@microflow/collab/schema";
import {
  buildFlowUpdate,
  FlowSyncBuilder,
  type HostSnapshot,
  type NodeAdapterRegistry,
} from "./flow-update-dispatcher";
import { formatRow, header, section, timeMedian } from "@microflow/collab/bench-report";

const EMPTY_REGISTRY: NodeAdapterRegistry = {};
const snapshot = (): HostSnapshot => ({
  brokers: [],
  providers: [],
  figma: { uniqueId: null },
});

/** A flow with realistic `data` payloads — function source, prompts, patterns. */
function seed(nodeCount: number): FlowDocument {
  const doc = FlowDocument.createEmpty();
  doc.doc.transact(() => {
    for (let i = 0; i < nodeCount; i++) {
      const node: FlowNode = {
        id: `n${i}`,
        type: i % 5 === 0 ? "Function" : "Led",
        position: { x: i * 10, y: i * 5 },
        data:
          i % 5 === 0
            ? {
                instance: "Function",
                code: `// node ${i}\nfunction run(input) {\n  return input * ${i} + Math.sin(input);\n}`,
                label: `Function ${i}`,
              }
            : { instance: "Led", pin: i % 14, label: `LED ${i}` },
        width: 160,
        height: 80,
      };
      doc.addNode(node);
      if (i > 0) {
        doc.addEdge({
          id: `e${i}`,
          source: `n${i - 1}`,
          target: `n${i}`,
          sourceHandle: "value",
          targetHandle: "value",
        });
      }
    }
  }, "seed");
  return doc;
}

/** The previous dispatch: the whole flow, keyed, then serialised to cross. */
function wholeFlowDispatch(doc: FlowDocument): number {
  const update = buildFlowUpdate(doc, snapshot(), EMPTY_REGISTRY);
  JSON.stringify({
    structure: projectFlowStructure(update.nodes, update.edges),
    brokers: update.brokers,
    providers: update.providers,
  });
  return JSON.stringify({ flow: { nodes: update.nodes, edges: update.edges }, brokers: [], providers: [] })
    .length;
}

header("FlowUpdateDispatcher — one node's settings changed");
section("Bytes that cross, and main-thread time per dispatch");
console.log(
  formatRow(
    ["flow size", "bytes before", "bytes after", "time before", "time after"],
    [12, 14, 14, 14, 14],
  ),
);

for (const nodeCount of [50, 200, 500, 1000]) {
  const doc = seed(nodeCount);
  const builder = new FlowSyncBuilder();
  builder.build(doc, snapshot(), EMPTY_REGISTRY); // the snapshot on start
  let pin = 0;
  const edit = () => {
    pin = (pin + 1) % 14;
    doc.updateNodeData("n1", { instance: "Led", pin, label: "LED 1" });
  };
  const deltaDispatch = (): number => {
    const { sync } = builder.build(doc, snapshot(), EMPTY_REGISTRY);
    return JSON.stringify({ sync, brokers: [], providers: [] }).length;
  };

  edit();
  const bytesBefore = wholeFlowDispatch(doc);
  edit();
  const bytesAfter = deltaDispatch();

  const rounds = 200;
  const before = () => {
    for (let i = 0; i < rounds; i++) {
      edit();
      wholeFlowDispatch(doc);
    }
  };
  const after = () => {
    for (let i = 0; i < rounds; i++) {
      edit();
      deltaDispatch();
    }
  };
  before();
  after();
  const beforeMs = timeMedian(3, before) / rounds;
  const afterMs = timeMedian(3, after) / rounds;

  console.log(
    formatRow(
      [
        `${nodeCount} nodes`,
        `${(bytesBefore / 1024).toFixed(1)} KB`,
        `${bytesAfter} B`,
        `${beforeMs.toFixed(3)}ms`,
        `${afterMs.toFixed(3)}ms`,
      ],
      [12, 14, 14, 14, 14],
    ),
  );
  doc.destroy();
}
