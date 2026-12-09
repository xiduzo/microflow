import { createFileRoute } from "@tanstack/react-router";
import { useCircuitStore } from "@/circuit/circuit-store";

// Who may open a flow is the parent `/flow/$flowId` route's business; this
// route adds nothing to wait on. Its component is in `circuit.lazy.tsx`.
export const Route = createFileRoute("/flow/$flowId/circuit")({
  // The circuit is built on demand. The router runs this when the tab is
  // opened and when a link to it is hovered or focused (`defaultPreload:
  // "intent"`), so the build starts then, and not for a flow nobody asks the
  // circuit of. Not awaited.
  loader: () => useCircuitStore.getState().want(),
});
