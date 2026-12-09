// The geometry of a schematic thumbnail: a box per node, a wire per edge, and
// the view box that frames them. Pure, so it is tested without a DOM.

import type { PreviewEdge, PreviewNode } from "@microflow/collab";

/**
 * The size a node is drawn at when it has no stored one (it was never
 * resized). Close to what the editor renders: a node card is at least 320px
 * wide (`min-w-80`).
 */
export const DEFAULT_NODE_WIDTH = 320;
export const DEFAULT_NODE_HEIGHT = 160;

/** Room around the boxes, as a share of the larger side (the editor fits with 0.15). */
const PADDING = 0.08;

export type SchematicBox = { id: string; x: number; y: number; width: number; height: number };
export type SchematicWire = { key: string; d: string };
export type SchematicLayout = {
  viewBox: string;
  boxes: SchematicBox[];
  wires: SchematicWire[];
};

const finite = (value: number | undefined, fallback: number) =>
  typeof value === "number" && Number.isFinite(value) && value > 0 ? value : fallback;

/**
 * Lay out `nodes` and `edges` for drawing. Wires leave a box on its right
 * edge and enter the next on its left, as the editor's handles do. An edge
 * whose end is not among `nodes` is not drawn. An empty flow has no boxes and
 * a view box of the default node size.
 */
export function schematicLayout(nodes: PreviewNode[], edges: PreviewEdge[]): SchematicLayout {
  const boxes: SchematicBox[] = nodes.map((node) => ({
    id: node.id,
    x: Number.isFinite(node.position?.x) ? node.position.x : 0,
    y: Number.isFinite(node.position?.y) ? node.position.y : 0,
    width: finite(node.width, DEFAULT_NODE_WIDTH),
    height: finite(node.height, DEFAULT_NODE_HEIGHT),
  }));

  if (boxes.length === 0) {
    return { viewBox: `0 0 ${DEFAULT_NODE_WIDTH} ${DEFAULT_NODE_HEIGHT}`, boxes, wires: [] };
  }

  let minX = Infinity;
  let minY = Infinity;
  let maxX = -Infinity;
  let maxY = -Infinity;
  for (const box of boxes) {
    minX = Math.min(minX, box.x);
    minY = Math.min(minY, box.y);
    maxX = Math.max(maxX, box.x + box.width);
    maxY = Math.max(maxY, box.y + box.height);
  }
  const pad = Math.max(maxX - minX, maxY - minY) * PADDING;

  const byId = new Map(boxes.map((box) => [box.id, box]));
  const wires: SchematicWire[] = [];
  edges.forEach((edge, index) => {
    const from = byId.get(edge.source);
    const to = byId.get(edge.target);
    if (!from || !to) return;
    const sx = from.x + from.width;
    const sy = from.y + from.height / 2;
    const tx = to.x;
    const ty = to.y + to.height / 2;
    const bend = Math.max(40, Math.abs(tx - sx) / 2);
    wires.push({
      key: `${index}:${edge.source}>${edge.target}`,
      d: `M${sx} ${sy}C${sx + bend} ${sy} ${tx - bend} ${ty} ${tx} ${ty}`,
    });
  });

  return {
    viewBox: `${minX - pad} ${minY - pad} ${maxX - minX + 2 * pad} ${maxY - minY + 2 * pad}`,
    boxes,
    wires,
  };
}
