import { useStore } from "@xyflow/react";
import { MAX_SETTINGS_PANELS, selectedNodeCount } from "@/nodes/_base/_base";

const selectedCount = (state: { nodes: Array<{ selected?: boolean }> }) =>
  selectedNodeCount(state.nodes);

export function SettingsPanel() {
  const selected = useStore(selectedCount);

  return (
    <section id="settings-panels" className="flex flex-col space-y-2">
      {/* Each selected node portals its own settings in here — up to
          MAX_SETTINGS_PANELS of them. A larger selection gets this instead. */}
      {selected > MAX_SETTINGS_PANELS && (
        <div
          data-testid="settings-panels-overflow"
          className="rounded-md bg-card px-4 py-3 text-sm text-card-foreground"
        >
          <p className="font-medium">{selected} nodes selected</p>
          <p className="text-xs text-muted-foreground">
            Select {MAX_SETTINGS_PANELS} or fewer to edit their settings
          </p>
        </div>
      )}
    </section>
  );
}
