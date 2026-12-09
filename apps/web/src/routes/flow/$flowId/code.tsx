import { createFileRoute } from "@tanstack/react-router";

// Who may open a flow is the parent `/flow/$flowId` route's business; this
// route adds nothing to wait on. Its component is in `code.lazy.tsx`.
export const Route = createFileRoute("/flow/$flowId/code")({});
