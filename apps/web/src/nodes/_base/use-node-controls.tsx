import { LevaPanel, useControls, useCreateStore } from "leva";
import { useStoreApi } from "@xyflow/react";
import { useCallback, useEffect, useMemo, useRef, useSyncExternalStore } from "react";
import { createPortal } from "react-dom";
import { useFlowSession } from "@/session";
import { useNode } from "./node-context";
import { createNodeDataCommitter } from "./node-data-commit";
import { useRequestNodeInternals } from "./node-internals";
import { exceedsSettingsPanels } from "./settings-panels";

const neverChanges = () => () => {};

type UseControlParameters = Parameters<typeof useControls>;
export type Controls = Exclude<UseControlParameters[0], string | Function>;

/**
 * Bridges a node's Leva control panel to the Yjs-backed flow document.
 *
 * This is only the Leva adapter: schema in, values out. The commit policy —
 * write ordering, echo suppression, the readOnly guard, per-field write scope
 * — lives in `createNodeDataCommitter` (`./node-data-commit`), where it is
 * testable without Leva or ReactFlow.
 *
 * Two effects wire the two directions:
 * 1. **Leva → Yjs**: every `controlsData` change is handed to the committer,
 *    which defers, coalesces and suppresses echoes before writing per-field
 *    through `FlowDocument.updateNodeData` (ADR-0019).
 * 2. **Yjs → Leva**: when the doc's `data` shifts under us (remote edit,
 *    undo/redo), the committer diffs it against the controls and hands back
 *    the patch to replay via `set` — recorded so the replay's own commit is
 *    dropped rather than written back in a loop.
 *
 * `render` portals the Leva panel into the sidebar `#settings-panels` slot
 * only while this node is selected, and only while the selection is small
 * enough to show a panel per node (`MAX_SETTINGS_PANELS`).
 *
 * `setNodeData` is the escape hatch for values the controls cannot express
 * (transient `onChange` controls, dialog saves); it writes immediately, ahead
 * of any scheduled controls commit.
 */
export const useNodeControls = <
  Data extends Record<string, any> = Record<string, any>,
  S extends Controls = Controls,
>(
  controls: S,
  dependencies: unknown[] = [],
) => {
  const store = useCreateStore();
  const { selected, id, data } = useNode();
  const { doc, readOnly } = useFlowSession();
  const requestNodeInternals = useRequestNodeInternals();

  const [controlsData, set] = useControls(
    () => ({ label: data.label, ...controls }),
    { store },
    dependencies,
  );

  // Seeded with what the doc and the controls hold right now, so the mount
  // commit below — Leva reporting its starting values — writes nothing.
  // Opening a node as an Editor must not mutate the flow, nor race a peer.
  // Read once per committer on purpose: later values arrive via `reconcile`.
  const committer = useMemo(
    () =>
      createNodeDataCommitter({
        doc,
        nodeId: id,
        readOnly,
        initial: { doc: data, controls: controlsData as Record<string, unknown> },
      }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [doc, id, readOnly],
  );

  // Leva → Yjs. Leva's controlsData identity churns on every render, so this
  // runs far more often than the values change; the committer's echo
  // suppression is what keeps the render → doc-write → render cycle from
  // sustaining itself.
  useEffect(() => {
    committer.commit(controlsData as Record<string, unknown>);
  }, [committer, controlsData]);

  // Yjs → Leva, and a handle re-measure on any real data change (local echo
  // or remote). Reads the controls through a ref so a replay does not retrigger
  // this effect with its own result. The data the node mounted with needs no
  // re-measure: React Flow measures a new node itself.
  const controlsRef = useRef(controlsData);
  controlsRef.current = controlsData;
  const measuredData = useRef(data);
  useEffect(() => {
    const patch = committer.reconcile(data, controlsRef.current as Record<string, unknown>);
    if (patch) set(patch as Parameters<typeof set>[0]);
    if (measuredData.current === data) return;
    measuredData.current = data;
    requestNodeInternals(id);
  }, [committer, data, id, set, requestNodeInternals]);

  /**
   * Sometimes it is impossible to set the node data using the controls,
   * use this handler to forcefully update the node — it bypasses Leva and
   * writes immediately, so it may cause a one-frame divergence between
   * `useNodeData` and the actual node data.
   */
  const setNodeData = useCallback(
    (node: Partial<Data>) => {
      committer.forceCommit(node as Record<string, unknown>);
      requestNodeInternals(id);
    },
    [committer, id, requestNodeInternals],
  );

  // Only a selected node has a panel to withhold, so only a selected node
  // follows the size of the selection.
  const flowStore = useStoreApi();
  const tooManySelected = useSyncExternalStore(
    selected ? flowStore.subscribe : neverChanges,
    () => selected && exceedsSettingsPanels(flowStore.getState().nodes),
  );

  const render = useCallback(() => {
    if (!selected || tooManySelected) return null;
    const element = document.getElementById("settings-panels");
    if (!element) return;
    return createPortal(
      <LevaPanel store={store} hideCopyButton fill titleBar={false} />,
      element,
    );
  }, [store, selected, tooManySelected]);

  return { render, set, setNodeData };
};
