import { LevaPanel, useControls, useCreateStore } from "leva";
import { useEffect, useLayoutEffect, useMemo, useRef, type RefObject } from "react";
import { createNodeDataCommitter, type NodeDataDoc } from "./node-data-commit";
import { levaStoreMounted, type Controls } from "./use-node-controls";

type NodeData = Record<string, unknown>;

/** What a mounted panel lends its node, so `set`/`setNodeData` go through the
 *  panel's controls and committer while it is open. */
export type ControlsBridge = {
  set(values: NodeData): void;
  forceCommit(values: NodeData): void;
};

export type LevaSettingsPanelProps = {
  id: string;
  data: NodeData;
  doc: NodeDataDoc;
  readOnly: boolean;
  controls: Controls;
  dependencies: unknown[];
  bridge: RefObject<ControlsBridge | null>;
};

/**
 * The Leva half of `useNodeControls`: a node's Leva store, its controls, and
 * the commit loop to the flow document. Mounted only inside the sidebar slot
 * for a selected node (and loaded lazily, so Leva stays off the canvas chunk).
 *
 * Two effects wire the two directions:
 * 1. **Leva → Yjs**: every `controlsData` change is handed to the committer,
 *    which defers, coalesces and suppresses echoes before writing per-field
 *    through `FlowDocument.updateNodeData` (ADR-0019). A read-only session's
 *    committer writes nothing.
 * 2. **Yjs → Leva**: when the doc's `data` shifts under us (remote edit,
 *    undo/redo), the committer diffs it against the controls and hands back
 *    the patch to replay via `set` — recorded so the replay's own commit is
 *    dropped rather than written back in a loop.
 */
export function LevaSettingsPanel(props: LevaSettingsPanelProps) {
  const { id, data, doc, readOnly, controls, dependencies, bridge } = props;
  const store = useCreateStore();

  const [controlsData, set] = useControls(
    () => ({ label: data.label, ...controls }) as Controls,
    { store },
    dependencies,
  );

  // Seeded with what the doc and the controls hold right now, so the mount
  // commit below — Leva reporting its starting values — writes nothing.
  // Opening a node's settings must not mutate the flow, nor race a peer.
  const committer = useMemo(
    () =>
      createNodeDataCommitter({
        doc,
        nodeId: id,
        readOnly,
        initial: { doc: data, controls: controlsData as NodeData },
      }),
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [doc, id, readOnly],
  );

  useEffect(levaStoreMounted, []);

  useLayoutEffect(() => {
    const lent: ControlsBridge = {
      set: (values) => set(values as Parameters<typeof set>[0]),
      forceCommit: (values) => committer.forceCommit(values),
    };
    bridge.current = lent;
    return () => {
      if (bridge.current === lent) bridge.current = null;
    };
  }, [bridge, committer, set]);

  // Leva → Yjs. Leva's controlsData identity churns on every render; the
  // committer's echo suppression keeps render → write → render from looping.
  useEffect(() => {
    committer.commit(controlsData as NodeData);
  }, [committer, controlsData]);

  // Yjs → Leva. Reads the controls through a ref so a replay does not
  // retrigger this effect with its own result.
  const controlsRef = useRef(controlsData);
  controlsRef.current = controlsData;
  useEffect(() => {
    const patch = committer.reconcile(data, controlsRef.current as NodeData);
    if (patch) set(patch as Parameters<typeof set>[0]);
  }, [committer, data, set]);

  return <LevaPanel store={store} hideCopyButton fill titleBar={false} />;
}

export default LevaSettingsPanel;
