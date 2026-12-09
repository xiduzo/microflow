import { create } from "zustand";
import type { CircuitWebWorker } from "@tscircuit/eval";
import type { AnyCircuitElement } from "circuit-json";
import type { Node } from "@xyflow/react";
import type { Pin } from "@/board/board-store";
import { buildCircuitCode } from "@/circuit/circuit-builder";

// ============================================================================
// Types
// ============================================================================

export type CircuitState = {
  isPending: boolean;
  error: string | null;
  data: AnyCircuitElement[];

  /**
   * Hardware nodes in the flow that the schematic has no part for, by instance
   * name. Rendered as a note beside the drawing so a missing part reads as a
   * known gap rather than as the node having been ignored.
   */
  unsupported: string[];

  /**
   * Whether the circuit has been asked for in this session ({@link want}).
   * Until it is, nothing is built: the tscircuit worker is some 12 MB, and a
   * flow that is only edited never needs it.
   */
  wanted: boolean;

  /**
   * Ask for the circuit: the circuit tab was hovered, focused or opened (the
   * circuit route's loader, which the router also runs to preload the route).
   * Builds the flow that was last handed to {@link buildCircuit}, and from
   * then on every one that is, for the rest of the session.
   */
  want: () => void;

  /**
   * The flow nodes and board pins the circuit is of. Builds it when the
   * circuit is {@link wanted}; otherwise they are kept for when it is. The
   * worker is created for the first build.
   */
  buildCircuit: (nodes: Node[], pins: Pin[]) => Promise<void>;

  /** Reset state (e.g. when leaving flow). Does not destroy the worker, and
   *  the circuit stays wanted. */
  reset: () => void;
};

// ============================================================================
// Store
// ============================================================================

export const useCircuitStore = create<CircuitState>()((set, get) => {
  let worker: CircuitWebWorker | null = null;

  async function getWorker(): Promise<CircuitWebWorker> {
    if (worker) return worker;
    // The worker's entrypoint is the installed package's, shipped as an asset
    // of the app. Without a URL `createCircuitWebWorker` fetches the `latest`
    // one from a CDN, which a desktop app that is offline cannot, and which is
    // not the version this app was built against.
    const [{ createCircuitWebWorker }, { default: webWorkerUrl }] = await Promise.all([
      import("@tscircuit/eval"),
      import("@tscircuit/eval/worker-entrypoint?url"),
    ]);
    worker = await createCircuitWebWorker({
      webWorkerUrl,
      projectConfig: {
        pcbDisabled: true,
        partsEngineDisabled: true,
        projectName: "Microflow circuit",
      },
    });
    return worker;
  }

  /** What {@link CircuitState.buildCircuit} was last handed, for this flow. */
  let latest: { nodes: Node[]; pins: Pin[] } | null = null;

  return {
    isPending: false,
    error: null,
    data: [],
    unsupported: [],
    wanted: false,

    want: () => {
      if (get().wanted) return;
      // Pending from here on: a build follows, now or once the flow is handed in.
      set({ wanted: true, isPending: true });
      if (latest) void get().buildCircuit(latest.nodes, latest.pins);
    },

    buildCircuit: async (nodes, pins) => {
      latest = { nodes, pins };
      if (!get().wanted) return;

      set({ isPending: true, error: null });

      const { code, componentCount, unsupported } = buildCircuitCode(nodes, pins);
      set({ unsupported });

      if (!componentCount) {
        set({ isPending: false, error: null, data: [] });
        return;
      }

      try {
        const w = await getWorker();
        await w.execute(code);
        await w.renderUntilSettled();
        const json = await w.getCircuitJson();
        if (json) {
          set({ isPending: false, error: null, data: json });
        } else {
          set({ isPending: false, error: null, data: [] });
        }
      } catch (e) {
        console.error("[CIRCUIT-STORE] Build error:", e);
        set({
          isPending: false,
          error: e instanceof Error ? e.message : "Failed to render circuit",
          data: [],
        });
      }
    },

    reset: () => {
      latest = null;
      // A circuit that is wanted is built for the next flow as soon as it is
      // handed in: pending until then.
      set({ isPending: get().wanted, error: null, data: [], unsupported: [] });
    },
  };
});
