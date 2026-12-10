import type { useControls } from "leva";
import { useStoreApi } from "@xyflow/react";
import { lazy, Suspense, useCallback, useEffect, useRef, useSyncExternalStore } from "react";
import { createPortal } from "react-dom";
import { useFlowSession } from "@/session";
import { useNode } from "./node-context";
import { useRequestNodeInternals } from "./node-internals";
import { exceedsSettingsPanels } from "./settings-panels";
import type { ControlsBridge } from "./leva-settings-panel";

const neverChanges = () => () => {};

// Leva and its dependencies load with the first opened panel, not the canvas.
const LevaSettingsPanel = lazy(() => import("./leva-settings-panel"));

let liveStores = 0;
/** How many Leva stores are mounted right now — one per open settings panel.
 *  Lives here rather than in the lazy panel module so reading it loads no Leva;
 *  the canvas-budget test holds a flow of unselected nodes to zero. */
export const liveLevaStores = () => liveStores;
/** Effect for `LevaSettingsPanel`: count its store while it is mounted. */
export const levaStoreMounted = () => {
  liveStores += 1;
  return () => {
    liveStores -= 1;
  };
};

type UseControlParameters = Parameters<typeof useControls>;
export type Controls = Exclude<UseControlParameters[0], string | Function>;

/**
 * A node's settings: its Leva control schema, bridged to the Yjs-backed flow
 * document.
 *
 * The node itself renders from its `data` prop; it holds no Leva state. The
 * Leva store, `useControls` and the commit policy (`createNodeDataCommitter`,
 * `./node-data-commit`) live in `LevaSettingsPanel`, which `render` mounts —
 * lazily loaded — in the sidebar `#settings-panels` slot only while this node
 * is selected, and only while the selection is small enough to show a panel
 * per node (`MAX_SETTINGS_PANELS`). A flow of a thousand unselected nodes
 * builds no Leva store at all.
 *
 * `set` replays values into the open panel's controls (which commit them);
 * with no panel open it writes them to the doc directly. `setNodeData` is the
 * escape hatch for values the controls cannot express (transient `onChange`
 * controls, dialog saves); it writes immediately, ahead of any scheduled
 * controls commit. Both are no-ops in a read-only session.
 *
 * Any real `data` change asks React Flow to re-measure the node's handles, so
 * edges re-anchor when the config changes which handles exist.
 */
export const useNodeControls = <
  Data extends Record<string, any> = Record<string, any>,
  S extends Controls = Controls,
>(
  controls: S,
  dependencies: unknown[] = [],
) => {
  const { selected, id, data } = useNode();
  const { doc, readOnly } = useFlowSession();
  const requestNodeInternals = useRequestNodeInternals();
  const bridge = useRef<ControlsBridge | null>(null);

  // The data the node mounted with needs no re-measure: React Flow measures a
  // new node itself.
  const measuredData = useRef(data);
  useEffect(() => {
    if (measuredData.current === data) return;
    measuredData.current = data;
    requestNodeInternals(id);
  }, [data, id, requestNodeInternals]);

  const set = useCallback(
    (values: Partial<Data>) => {
      if (bridge.current) bridge.current.set(values);
      else if (!readOnly) doc.updateNodeData(id, values);
    },
    [doc, id, readOnly],
  );

  /**
   * Sometimes it is impossible to set the node data using the controls,
   * use this handler to forcefully update the node — it bypasses Leva and
   * writes immediately, so it may cause a one-frame divergence between
   * `useNodeData` and the actual node data.
   */
  const setNodeData = useCallback(
    (node: Partial<Data>) => {
      if (bridge.current) bridge.current.forceCommit(node);
      else if (!readOnly) doc.updateNodeData(id, node);
      requestNodeInternals(id);
    },
    [doc, id, readOnly, requestNodeInternals],
  );

  // Only a selected node has a panel to withhold, so only a selected node
  // follows the size of the selection.
  const flowStore = useStoreApi();
  const tooManySelected = useSyncExternalStore(
    selected ? flowStore.subscribe : neverChanges,
    () => selected && exceedsSettingsPanels(flowStore.getState().nodes),
  );

  const render = () => {
    if (!selected || tooManySelected) return null;
    const element = document.getElementById("settings-panels");
    if (!element) return null;
    return createPortal(
      <div data-node-settings={id}>
        <Suspense fallback={null}>
          <LevaSettingsPanel
            id={id}
            data={data}
            doc={doc}
            readOnly={readOnly}
            controls={controls}
            dependencies={dependencies}
            bridge={bridge}
          />
        </Suspense>
      </div>,
      element,
    );
  };

  return { render, set, setNodeData };
};
