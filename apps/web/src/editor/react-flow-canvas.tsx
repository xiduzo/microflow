import {
  Background,
  MiniMap,
  Panel,
  ReactFlow,
  useReactFlow,
  useOnSelectionChange,
  type ColorMode,
  type XYPosition,
  type Connection,
} from "@xyflow/react";
import {
  useFlowSession,
  useFlowHistory,
  useReactFlowBridge,
  useFlowAwareness,
  useRemoteDragPositions,
  usePublishDrag,
  applyRemoteDrag,
} from "@/session";
import { useClipboardStore } from "@/editor/clipboard-store";
import { useAskAiStore } from "@/ai/ask-ai-store";
import type { FlowEdge, FlowNode } from "@microflow/collab";

import "@xyflow/react/dist/style.css";
import { NODE_TYPES } from "@/nodes/node-types.generated";
import { NewNodeDialog } from "./new-node-dialog";
import { SettingsPanel } from "./panels/settings-panel";
import { useEffect, useRef, useCallback, useMemo } from "react";
import { useHotkeys } from "@tanstack/react-hotkeys";
import { createPointerFrame } from "@/editor/pointer-frame";
import { EDGE_TYPES } from "./edges/edges.constants";
import { DockPanel } from "./panels/dock-panel";
import { useTheme } from "@/ui/theme-provider";
import { HotkeySheet } from "./sheets/hotkey-sheet";
import { CollabCursors } from "./collab-cursors";
import { PressensePanel } from "./panels/pressense-panel";
import { SessionStatusIndicator } from "./panels/session-status-indicator";
import { track } from "@/lib/analytics";

const uid = () => Math.random().toString(36).substring(2, 9);

// A constant, not an inline literal: React Flow compares this prop by
// reference and writes its store whenever it differs.
const FIT_VIEW_OPTIONS = { padding: 0.15 };

export function ReactFlowCanvas() {
  const { fitView, getNodes } = useReactFlow();
  const { theme } = useTheme();

  const { doc, readOnly } = useFlowSession();
  // Presence is deliberately *not* read here: `CollabCursors` and
  // `PressensePanel` subscribe to it themselves, so a remote cursor moving no
  // longer re-renders this component and everything under it.
  const { updateCursor } = useFlowAwareness();

  const {
    nodes: documentNodes,
    edges,
    onNodesChange: onDocumentNodesChange,
    onEdgesChange,
  } = useReactFlowBridge(doc, { readOnly });

  // A drag lives on awareness until it lands: peers see it move rather than
  // teleport on drop, and the document still records exactly one position.
  const remoteDrag = useRemoteDragPositions();
  const nodes = useMemo(
    () => applyRemoteDrag(documentNodes, remoteDrag),
    [documentNodes, remoteDrag],
  );
  const onNodesChange = usePublishDrag(onDocumentNodesChange);

  // Selection lives in React Flow's own store, which the Ask AI panel sits
  // outside of — mirroring the ids lets it scope its context to what the user
  // has highlighted.
  const setSelectedNodeIds = useAskAiStore((s) => s.setSelectedNodeIds);
  useOnSelectionChange({
    onChange: useCallback(
      ({ nodes: selected }: { nodes: Array<{ id: string }> }) =>
        setSelectedNodeIds(selected.map((node) => node.id)),
      [setSelectedNodeIds],
    ),
  });

  const onConnect = useCallback(
    (connection: Connection) => {
      if (readOnly) return;
      const newEdge: FlowEdge = {
        id: uid(),
        source: connection.source!,
        sourceHandle: connection.sourceHandle ?? undefined,
        target: connection.target!,
        targetHandle: connection.targetHandle ?? undefined,
        type: "animated",
      };
      doc.addEdge(newEdge);
      const byId = new Map(getNodes().map((n) => [n.id, n.type]));
      track("edge_connected", {
        source: byId.get(newEdge.source) ?? "unknown",
        target: byId.get(newEdge.target) ?? "unknown",
      });
    },
    [doc, getNodes, readOnly],
  );

  useHelperHotkeys();

  const { screenToFlowPosition } = useReactFlow();

  // The cursor is ephemeral peer state. Only the latest position matters, and
  // converting to flow coordinates measures the container — so both are done
  // once per animation frame by the shared coalescer.
  const pointerFrame = useMemo(
    () => createPointerFrame((point) => updateCursor(screenToFlowPosition(point))),
    [updateCursor, screenToFlowPosition],
  );

  const handleMouseMove = useCallback(
    (event: React.MouseEvent) => {
      pointerFrame.track({ x: event.clientX, y: event.clientY });
    },
    [pointerFrame],
  );

  useEffect(() => pointerFrame.cancel, [pointerFrame]);

  useEffect(() => {
    fitView({ duration: 250, padding: 0.15 });
  }, [fitView, doc.doc.clientID]);

  return (
    <div className="w-full h-full relative overflow-hidden">
      <ReactFlow
        nodes={nodes}
        edges={edges}
        onNodesChange={onNodesChange}
        onEdgesChange={onEdgesChange}
        onMouseMove={handleMouseMove}
        onConnect={onConnect}
        colorMode={(theme as ColorMode) ?? "system"}
        minZoom={0.05}
        maxZoom={1}
        nodeTypes={NODE_TYPES}
        edgeTypes={EDGE_TYPES}
        fitView
        // A Viewer may pan, zoom and select, but not change the document.
        nodesDraggable={!readOnly}
        nodesConnectable={!readOnly}
        edgesReconnectable={!readOnly}
        deleteKeyCode={readOnly ? null : undefined}
        selectNodesOnDrag={false}
        fitViewOptions={FIT_VIEW_OPTIONS}
        className="rounded-3xl relative"
      >
        <MiniMap nodeBorderRadius={6} pannable zoomable />
        <Background gap={260} size={2} />
        <NewNodeDialog />
        <HotkeySheet />
        <Panel position="top-right" className="flex items-center gap-2">
          <SettingsPanel />
        </Panel>
        <Panel position="bottom-center">
          <DockPanel />
        </Panel>
        <Panel position="top-left" className="flex items-center gap-2">
          <SessionStatusIndicator />
          <PressensePanel />
        </Panel>
      </ReactFlow>
      <CollabCursors />
    </div>
  );
}

function useHelperHotkeys() {
  const cursorPositionRef = useRef<XYPosition>({ x: 0, y: 0 });

  const { fitView, screenToFlowPosition, getNodes, getEdges, setNodes, setEdges } = useReactFlow();

  const { doc } = useFlowSession();
  const history = useFlowHistory(doc);
  const copy = useClipboardStore((s) => s.copy);
  const paste = useClipboardStore((s) => s.paste);

  const { undo, redo } = history;
  const hotkeys = useMemo<Parameters<typeof useHotkeys>[0]>(
    () => [
    {
      hotkey: "Mod+C",
      callback: () => {
        const selectedNodes = getNodes().filter((n) => n.selected) as FlowNode[];
        copy(selectedNodes);
      },
      options: { ignoreInputs: true },
    },
    {
      hotkey: "Mod+V",
      callback: () => {
        paste(doc, screenToFlowPosition(cursorPositionRef.current));
      },
      options: { ignoreInputs: true },
    },
    {
      hotkey: "Mod+A",
      callback: () => {
        setNodes(getNodes().map((node) => ({ ...node, selected: true })));
        setEdges(getEdges().map((edge) => ({ ...edge, selected: true })));
      },
      options: { ignoreInputs: true },
    },
    {
      hotkey: "Mod+Z",
      callback: undo,
      options: { ignoreInputs: true },
    },
    {
      hotkey: "Mod+Shift+Z",
      callback: redo,
      options: { ignoreInputs: true },
    },
    {
      hotkey: "Shift+1",
      callback: () => {
        // Read when pressed: taking `nodes` as an argument would rebuild
        // every hotkey on each drag frame.
        const nodes = getNodes();
        const selectedNodes = nodes.filter((node) => node.selected);
        fitView({
          nodes: selectedNodes.length ? selectedNodes : nodes,
          padding: 0.25,
          duration: 250,
        });
      },
      options: { ignoreInputs: true },
    },
    ],
    [copy, paste, doc, undo, redo, fitView, screenToFlowPosition, getNodes, getEdges, setNodes, setEdges],
  );
  useHotkeys(hotkeys);

  useEffect(() => {
    function handleMouseMove(event: MouseEvent) {
      cursorPositionRef.current = { x: event.clientX, y: event.clientY };
    }

    document.addEventListener("mousemove", handleMouseMove);
    return () => {
      document.removeEventListener("mousemove", handleMouseMove);
    };
  }, []);
}
