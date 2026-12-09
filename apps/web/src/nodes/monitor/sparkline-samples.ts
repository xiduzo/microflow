/** One value the monitor received, and when. */
export type Sample = { at: number; value: number };

/** How much history the graph shows, in milliseconds. */
export const SPARKLINE_WINDOW_MS = 5000;

/** What a value plots as, or `null` when it is not a number at all. */
export function plottable(value: unknown): number | null {
  if (typeof value === "boolean") return value ? 1 : 0;
  if (typeof value === "number" && Number.isFinite(value)) return value;
  return null;
}

/**
 * Add a sample and drop what has scrolled out of the window. One sample older
 * than the window is kept, so the line enters from the left edge instead of
 * starting in mid-air.
 */
export function pushSample(samples: Sample[], sample: Sample): void {
  samples.push(sample);
  const start = sample.at - SPARKLINE_WINDOW_MS;
  let firstInside = 0;
  while (firstInside < samples.length && samples[firstInside]!.at < start) firstInside += 1;
  if (firstInside > 1) samples.splice(0, firstInside - 1);
}

/** The value range to draw `samples` in; never empty, so a flat line sits mid-height. */
export function valueRange(samples: readonly Sample[]): { min: number; max: number } {
  let min = Infinity;
  let max = -Infinity;
  for (const { value } of samples) {
    if (value < min) min = value;
    if (value > max) max = value;
  }
  if (min === Infinity) return { min: 0, max: 1 };
  if (min === max) return { min: min - 1, max: max + 1 };
  return { min, max };
}
