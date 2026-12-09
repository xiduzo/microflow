import { memo, useMemo } from "react";
import type { PreviewEdge, PreviewNode } from "@microflow/collab";

import { cn } from "@/ui/utils";
import { schematicLayout } from "./flow-schematic-layout";

/** The editor canvas's dot grid, drawn behind the schematic. */
const DOT_GRID = {
  backgroundImage: "radial-gradient(currentColor 1px, transparent 1px)",
  backgroundSize: "20px 20px",
} as const;

/**
 * A flow drawn as a schematic: a rounded box per node and a wire per edge,
 * framed to fit, from positions and sizes alone. One SVG; no React Flow and
 * no node components, so a card costs a few hundred elements and needs only
 * what `flow.list` carries (`PreviewNode`, `PreviewEdge`). A full `FlowNode`
 * and `FlowEdge` draw the same way.
 */
export const FlowSchematic = memo(function FlowSchematic({
  nodes,
  edges,
  className,
}: {
  nodes: PreviewNode[];
  edges: PreviewEdge[];
  className?: string;
}) {
  const layout = useMemo(() => schematicLayout(nodes, edges), [nodes, edges]);

  return (
    <div
      data-testid="flow-schematic"
      className={cn("relative size-full pointer-events-none", className)}
    >
      <div aria-hidden className="absolute inset-0 text-muted-foreground/20" style={DOT_GRID} />
      <svg
        aria-hidden
        viewBox={layout.viewBox}
        preserveAspectRatio="xMidYMid meet"
        className="relative size-full"
      >
        {layout.wires.map((wire) => (
          <path
            key={wire.key}
            d={wire.d}
            fill="none"
            strokeWidth={1.5}
            vectorEffect="non-scaling-stroke"
            className="stroke-muted-foreground/50"
          />
        ))}
        {layout.boxes.map((box) => (
          <rect
            key={box.id}
            data-id={box.id}
            x={box.x}
            y={box.y}
            width={box.width}
            height={box.height}
            rx={12}
            strokeWidth={1}
            vectorEffect="non-scaling-stroke"
            className="fill-card stroke-border"
          />
        ))}
      </svg>
    </div>
  );
});
