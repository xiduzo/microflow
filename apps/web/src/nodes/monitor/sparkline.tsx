import { useEffect, useRef } from "react";
import { nodeDataStore } from "@/nodes/live/node-data";
import { useTheme } from "@/ui/theme-provider";
import { useNodeId } from "../_base/node-context";
import {
  plottable,
  pushSample,
  SPARKLINE_WINDOW_MS,
  valueRange,
  type Sample,
} from "./sparkline-samples";

const LINE_WIDTH = 1.5;

/** Draw `samples` as a stepped line: a value holds until the next one arrives. */
function draw(canvas: HTMLCanvasElement, samples: readonly Sample[], color: string): void {
  const context = canvas.getContext("2d");
  if (!context) return;
  const { width, height } = canvas;
  context.clearRect(0, 0, width, height);
  if (samples.length === 0 || width === 0 || height === 0) return;

  const ratio = width / (canvas.clientWidth || width);
  const inset = LINE_WIDTH * ratio;
  const end = samples[samples.length - 1]!.at;
  const start = end - SPARKLINE_WINDOW_MS;
  const { min, max } = valueRange(samples);
  const x = (at: number) => Math.max(0, ((at - start) / SPARKLINE_WINDOW_MS) * width);
  const y = (value: number) =>
    inset + (1 - (value - min) / (max - min)) * (height - 2 * inset);

  context.beginPath();
  context.moveTo(x(samples[0]!.at), y(samples[0]!.value));
  for (let i = 1; i < samples.length; i++) {
    const sample = samples[i]!;
    context.lineTo(x(sample.at), y(samples[i - 1]!.value));
    context.lineTo(x(sample.at), y(sample.value));
  }
  context.lineWidth = LINE_WIDTH * ratio;
  context.lineJoin = "round";
  context.strokeStyle = color;
  context.stroke();

  context.lineTo(width, height);
  context.lineTo(x(samples[0]!.at), height);
  context.closePath();
  context.globalAlpha = 0.12;
  context.fillStyle = color;
  context.fill();
  context.globalAlpha = 1;
}

/**
 * The graph of a Monitor node: the values the node received over the last few
 * seconds.
 *
 * It is drawn when the node's value is published and at no other time. The
 * node-data store already publishes at most once per animation frame
 * (`nodes/live/node-data.ts`), so that is one draw per frame while values
 * arrive, and no timer, frame or render while they do not: an idle graph
 * simply keeps its last picture. Time only moves the graph along when a new
 * value does.
 */
export function Sparkline() {
  const id = useNodeId();
  const canvasRef = useRef<HTMLCanvasElement>(null);
  // Outlives the effect below, so a theme change keeps the history.
  const samplesRef = useRef<Sample[]>([]);
  // Re-read the line colour when the theme changes; it comes from the
  // canvas's own text colour, so it follows the theme tokens.
  const { resolvedTheme } = useTheme();

  useEffect(() => {
    const canvas = canvasRef.current;
    if (!canvas) return;

    const samples = samplesRef.current;
    const color = getComputedStyle(canvas).color || "currentColor";
    const redraw = () => draw(canvas, samples, color);

    // The backing store is sized in device pixels, or the line is blurred on a
    // high-density display.
    const resize = () => {
      const ratio = globalThis.devicePixelRatio || 1;
      const width = Math.round(canvas.clientWidth * ratio);
      const height = Math.round(canvas.clientHeight * ratio);
      if (canvas.width === width && canvas.height === height) return;
      canvas.width = width;
      canvas.height = height;
      redraw();
    };
    resize();
    const observer = typeof ResizeObserver === "function" ? new ResizeObserver(resize) : null;
    observer?.observe(canvas);

    const record = () => {
      const current = nodeDataStore.get(id);
      // The store was cleared (the flow stopped): start over.
      if (current === undefined) samples.length = 0;
      else {
        const value = plottable(current);
        if (value === null) return;
        pushSample(samples, { at: performance.now(), value });
      }
      redraw();
    };
    // A value that arrived before this mounted is the first point.
    if (samples.length === 0 && nodeDataStore.get(id) !== undefined) record();
    else redraw();
    const unsubscribe = nodeDataStore.subscribe(id, record);

    return () => {
      unsubscribe();
      observer?.disconnect();
    };
  }, [id, resolvedTheme]);

  return <canvas ref={canvasRef} aria-hidden className="block h-24 w-full text-primary" />;
}
