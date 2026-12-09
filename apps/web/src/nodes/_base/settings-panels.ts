/**
 * How many selected nodes show their settings panel at once. Each panel is a
 * full Leva tree; a select-all on a large flow would otherwise mount one per
 * node. Above this the sidebar shows a count instead (`SettingsPanel`).
 */
export const MAX_SETTINGS_PANELS = 3;

type Selectable = { selected?: boolean };

// Keyed on the node array's identity: React Flow replaces the array whenever a
// node changes, so every reader shares one count per array.
const cache = new WeakMap<ReadonlyArray<Selectable>, number>();

/** How many of `nodes` are selected. */
export function selectedNodeCount(nodes: ReadonlyArray<Selectable>): number {
  const cached = cache.get(nodes);
  if (cached !== undefined) return cached;
  let count = 0;
  for (const node of nodes) if (node.selected) count += 1;
  cache.set(nodes, count);
  return count;
}

/** Whether a selection of `nodes` is too large to show a panel per node. */
export function exceedsSettingsPanels(nodes: ReadonlyArray<Selectable>): boolean {
  return selectedNodeCount(nodes) > MAX_SETTINGS_PANELS;
}
