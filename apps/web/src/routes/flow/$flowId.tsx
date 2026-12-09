import {
  authClient,
  getSession,
  isKnownSignedIn,
  refetchAuthSession,
} from "@/account/auth-client";
import { isSignedOut, isSigningOutHere } from "@/account/session-end";
import { useActiveFlowStore } from "@/flows/active-flow";
import { useCircuitStore } from "@/circuit/circuit-store";
import {
  FlowSessionProvider,
  confirmCloudAccess,
  purgeCachedFlow,
  purgeLocalCopy,
  seedCloudSession,
  useCloudSession,
  useSessionContent,
  useFlowSession,
  useFlowStructuralNodes,
  useLocalSession,
  type FlowRole,
  type FlowSession,
} from "@/session";
import { useFlowUpdateDispatcher } from "@/runtime/use-flow-update-dispatcher";
import { usePins, type Pin } from "@/board/board-store";
import { useDesktopFlowDocument } from "@/runtime/use-desktop-runtime-host";
import { useHotkeyEvents } from "@/runtime/use-hotkey-events";
import { useWarmRuntime } from "@/runtime/use-warm-runtime";
import { useDebouncer } from "@tanstack/react-pacer";
import { trpc } from "@/lib/trpc";
import { flowDetailOptions, markFlowListsStale, revalidateFlowAccess } from "@/lib/flow-cache";
import { PREFETCH_META } from "@/lib/query-error-toast";
import { createFileRoute, Navigate, Outlet } from "@tanstack/react-router";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { lazy, Suspense, useEffect, useMemo, useRef } from "react";
import { Group, Panel, Separator } from "react-resizable-panels";
import { useAskAiStore } from "@/ai/ask-ai-store";

const AskAiPanel = lazy(() =>
  import("@/ai/ask-ai-panel").then((m) => ({ default: m.AskAiPanel })),
);
import { env } from "@microflow/env/web";
import { ErrorState } from "@/ui/states/error-state";
import { LoadingState } from "@/ui/states/loading-state";
import { isDesktop } from "@/platform/platform";
import { toast } from "sonner";
import type { Node } from "@xyflow/react";

/**
 * Inside-provider listeners — what needs the session's FlowDocument: hotkeys,
 * the flow dispatch, and (desktop) attaching the document to the app-lifetime
 * Runtime Host, which applies the runtime's events whether or not this route
 * is mounted. Returns null; effects only.
 */
function FlowEventListeners() {
  const session = useFlowSession();
  useDesktopFlowDocument(session.doc);
  useHotkeyEvents();
  // Dispatch the live flow to the runtime — Tauri IPC on desktop, the in-browser
  // wasm runtime on web; the dispatcher picks the sender by platform.
  useFlowUpdateDispatcher(session);
  // Once the page is idle: the wasm a board connection would otherwise wait on.
  useWarmRuntime();
  return null;
}

/**
 * Listens to session doc nodes and board pins and hands them to the circuit
 * store, which builds the circuit once it is wanted: when the circuit tab is
 * hovered, focused or opened (`circuit.tsx`), and from then on in the
 * background. Mounted under /flow/$flowId so the store has the flow by then.
 */
function CircuitBuildListener() {
  const { doc } = useFlowSession();
  // Structural identity: a netlist is a function of which Nodes exist and how
  // they are configured, never of where they sit on the canvas, so dragging a
  // Node must not rebuild the circuit in the tscircuit worker.
  const nodes = useFlowStructuralNodes(doc);
  const pins = usePins();
  const buildCircuit = useCircuitStore((s) => s.buildCircuit);

  const debouncer = useDebouncer(
    (nodes: Node[], pins: Pin[]) => {
      buildCircuit(nodes, pins);
    },
    { wait: 1000 },
  );

  // `maybeExecute` is an instance-bound field on the Debouncer, so its
  // reference is stable for the lifetime of the component even though
  // `useDebouncer` hands back a fresh wrapper object each render.
  useEffect(() => {
    debouncer.maybeExecute(nodes, pins);
  }, [nodes, pins, debouncer.maybeExecute]);

  return null;
}

export const Route = createFileRoute("/flow/$flowId")({
  component: RouteComponent,
  // Nothing here waits on the network. The local flow needs no account, and a
  // cloud flow's layout resolves the signed-in user itself, so a hover preload
  // asks the auth server nothing either.
  // Not awaited: the flow starts loading on hover (`defaultPreload: "intent"`)
  // and on navigation, and the layout shows its own loading state meanwhile.
  // The local flow lives on this device and asks the server for nothing.
  // Only once this tab knows someone is signed in: before that, `flow.get`
  // could only answer "unauthorized".
  loader: ({ params, context }) => {
    if (params.flowId === "local" || !isKnownSignedIn()) return;
    void context.queryClient.prefetchQuery({
      ...flowDetailOptions(params.flowId),
      meta: PREFETCH_META,
    });
  },
});

function RouteComponent() {
  const { flowId } = Route.useParams();
  return flowId === "local" ? <LocalFlowLayout /> : <CloudFlowLayout />;
}

function FlowProviderShell({ session }: { session: FlowSession }) {
  return (
    <FlowSessionProvider session={session}>
      <FlowEventListeners />
      <CircuitBuildListener />
      <FlowWithAskAi />
    </FlowSessionProvider>
  );
}

/**
 * The flow view, with Ask AI as a resizable companion rather than a route of its
 * own — the assistant edits the canvas, so hiding the canvas to talk to it would
 * remove the only feedback that matters. Mounted here (not in `graph.tsx`) so it
 * survives switching between the graph, circuit and code tabs mid-conversation.
 *
 * Lazy-loaded: it pulls in TanStack AI and the OpenAI client, which no one who
 * never opens the panel should pay to download.
 */
function FlowWithAskAi() {
  const askAiOpen = useAskAiStore((state) => state.open);

  return (
    <Group orientation="horizontal" className="size-full">
      <Panel minSize="30%" className="relative min-w-0">
        <Outlet />
      </Panel>
      {askAiOpen && (
        <>
          <Separator className="bg-border hover:bg-primary w-px transition-colors" />
          <Panel defaultSize="26%" minSize="18%" maxSize="55%" className="min-w-0">
            <Suspense fallback={null}>
              <AskAiPanel />
            </Suspense>
          </Panel>
        </>
      )}
    </Group>
  );
}

function LocalFlowLayout() {
  const setActiveFlowId = useActiveFlowStore((s) => s.setActiveFlowId);
  const session = useLocalSession();

  useEffect(() => {
    setActiveFlowId("local");
  }, [setActiveFlowId]);

  return <FlowProviderShell session={session} />;
}

type AuthUser = { id: string; name?: string | null };

/**
 * A cloud flow needs to know who is signed in: the copy on this device is kept
 * per user, and the room wants an identity. The auth client holds the session
 * for the whole app, so this waits only on a cold page load; signed out, it
 * sends the visitor to sign in and back.
 */
function CloudFlowLayout() {
  const { flowId } = Route.useParams();
  const { data: authSession, error: authError, isPending } = authClient.useSession();

  // The user seen stays while the auth client is refetching or cannot reach
  // the server, so the flow is not torn down for a blip. It goes when the
  // server says the sign-in is over: it expired, or the user signed out in
  // another tab.
  const known = useRef<AuthUser | null>(null);
  if (authSession?.user) known.current ??= authSession.user;
  else if (isSignedOut({ data: authSession, error: authError, isPending })) known.current = null;
  const authUser = known.current;

  if (!authUser) {
    // A sign-out made in this tab navigates away by itself, and this must not
    // race it to the login page.
    if (isPending || isSigningOutHere()) return <LoadingState />;
    return <ToLogin flowId={flowId} />;
  }
  return <CloudFlow key={authUser.id} flowId={flowId} authUser={authUser} />;
}

/** Send the visitor to sign in, and back to this flow after. */
function ToLogin({ flowId }: { flowId: string }) {
  return <Navigate to="/login" search={{ redirect: `/flow/${flowId}` }} replace />;
}

/**
 * `flow.get` said nobody is signed in while this tab still holds a session.
 * Go and sign in, and on the way: have the auth client ask the server, so
 * the rest of the app learns the sign-in is over, and drop the refused
 * answer, so the flow is asked for afresh after the sign-in.
 */
function SessionOverToLogin({ flowId }: { flowId: string }) {
  const queryClient = useQueryClient();
  useEffect(() => {
    refetchAuthSession();
    return () => {
      queryClient.removeQueries({ queryKey: flowDetailOptions(flowId).queryKey, exact: true });
    };
  }, [queryClient, flowId]);
  return <ToLogin flowId={flowId} />;
}

function errorCode(error: unknown): string | undefined {
  return (error as { data?: { code?: string } } | null)?.data?.code;
}

/** `flow.get` answered that this user may not open the flow, or that it is gone. */
function isRefusal(error: unknown): boolean {
  const code = errorCode(error);
  return code === "FORBIDDEN" || code === "NOT_FOUND";
}

/** `flow.get` answered that nobody is signed in: the session this tab holds is over. */
function isUnauthorized(error: unknown): boolean {
  return errorCode(error) === "UNAUTHORIZED";
}

function CloudFlow({ flowId, authUser }: { flowId: string; authUser: AuthUser }) {
  const setActiveFlowId = useActiveFlowStore((s) => s.setActiveFlowId);

  const { data: flow, error } = useQuery(flowDetailOptions(flowId));

  const queryClient = useQueryClient();
  // An answer from a while ago (a preload, an earlier visit) may carry a role
  // the user no longer has, or a flow that is gone. Asked once more as the
  // flow opens; the answer changes the role or refuses, and never the
  // document of a connected session (`seedCloudSession`).
  useEffect(() => {
    revalidateFlowAccess(queryClient, flowId);
  }, [queryClient, flowId]);

  useEffect(() => {
    setActiveFlowId(flowId);
    return () => {
      useCircuitStore.getState().reset();
      // Editing happens over Yjs, so no mutation tells the lists that this
      // flow's thumbnail and "edited" time moved. The next page that shows a
      // list refetches it.
      markFlowListsStale(queryClient);
    };
  }, [flowId, setActiveFlowId, queryClient]);

  // On the web, offer to open the flow in the desktop app. Once per flow per
  // session so it doesn't nag. The desktop build never hits this branch.
  useEffect(() => {
    if (isDesktop()) return;
    const key = `open-in-app:${flowId}`;
    if (sessionStorage.getItem(key)) return;
    sessionStorage.setItem(key, "1");
    toast("Open this flow in Microflow Studio?", {
      duration: 10000,
      action: {
        label: "Open app",
        onClick: () => {
          window.location.href = `microflow://flow/${flowId}`;
        },
      },
    });
  }, [flowId]);

  const profile = useQuery(trpc.profile.get.queryOptions());

  const { data: supporterStatus } = useQuery({
    ...trpc.supporters.myStatus.queryOptions(),
    staleTime: 5 * 60 * 1000,
  });
  const isSupporter = supporterStatus?.isSupporter ?? false;

  const user = useMemo(
    () => ({
      id: authUser.id,
      name: authUser.name ?? "Anonymous",
      color: profile.data?.settings.collabColor,
      icon: profile.data?.settings.collabIcon,
      isSupporter,
    }),
    [
      authUser.id,
      authUser.name,
      profile.data?.settings.collabColor,
      profile.data?.settings.collabIcon,
      isSupporter,
    ],
  );

  const snapshot = useMemo(() => {
    if (!flow?.ydocBase64) return undefined;
    return Uint8Array.from(atob(flow.ydocBase64), (c) => c.charCodeAt(0));
  }, [flow?.ydocBase64]);

  // The session shows the user's colour and icon to everyone in the room and
  // reads them once, when it is built; so it waits for the profile (already
  // loaded by the sidebar on any navigation inside the app). It does not wait
  // for `flow.get`: the socket opens alongside it.
  if (profile.isPending) return <LoadingState />;

  return (
    <CloudFlowSessionMount
      flowId={flowId}
      user={user}
      flow={flow}
      snapshot={snapshot}
      error={error}
    />
  );
}

/**
 * The desktop bearer token, read at each connection attempt rather than once:
 * the auth client rotates it in `localStorage`, and a captured copy expires.
 * The web authenticates the socket with its session cookie instead.
 */
function readDesktopAuthToken(): string | undefined {
  if (!isDesktop()) return undefined;
  return localStorage.getItem("bearer_token") ?? undefined;
}

/** The room's address: the server's origin, over WebSocket. */
function roomUrl(): string {
  const serverUrl = new URL(env.VITE_SERVER_URL);
  serverUrl.protocol = serverUrl.protocol === "https:" ? "wss:" : "ws:";
  return serverUrl.origin;
}

/**
 * Opens the flow from whichever source has it first (ADR-0051): the copy on
 * this device, the snapshot `flow.get` returns, or the room's sync. The socket
 * and `flow.get` run side by side. Until the server has stated the user's
 * access the session is read-only, and the status in the editor header says
 * where the connection stands.
 */
function CloudFlowSessionMount(props: {
  flowId: string;
  user: { id: string; name: string; color?: string; icon?: string; isSupporter?: boolean };
  /** `flow.get`, once it has answered. */
  flow: { role: FlowRole } | undefined;
  snapshot: Uint8Array | undefined;
  error: unknown;
}) {
  const { flowId, user, flow, snapshot, error } = props;
  // Read once per flow, when the session is built: a `flow.get` already in the
  // cache (preloaded on hover) gives the session its role and snapshot from
  // the start, as if it had been waited for.
  const session = useCloudSession({
    flowId,
    wsUrl: roomUrl(),
    user,
    getAuthToken: readDesktopAuthToken,
    // `getSession` round-trips the auth client, which stores a rotated desktop token.
    refreshAuth: getSession,
    initialData: snapshot,
    role: flow?.role,
    awaitAccess: true,
    localCopy: true,
  });
  const hasContent = useSessionContent(session);

  const role = flow?.role;
  useEffect(() => {
    if (role === undefined) return;
    confirmCloudAccess(session, role);
    seedCloudSession(session, snapshot);
  }, [session, role, snapshot]);

  // The server is the authority on access: when it refuses, the copy on this
  // device goes, whatever it holds.
  const refused = error != null && isRefusal(error);
  useEffect(() => {
    if (!refused) return;
    void purgeLocalCopy(session);
    void purgeCachedFlow(flowId, user.id);
  }, [refused, session, flowId, user.id]);

  // The sign-in this tab holds is over (it expired, or the user signed out
  // elsewhere): sign in, and come back to this flow.
  if (isUnauthorized(error)) return <SessionOverToLogin flowId={flowId} />;

  // A refusal always shows, even over a copy already on screen. Any other
  // failure (offline, say) only when there is nothing to show instead; with a
  // copy on screen the status in the header reports the connection.
  if (error != null && (refused || !hasContent)) {
    return <ErrorState title="Failed to load flow" error={error as Error} />;
  }
  if (!hasContent) return <LoadingState />;

  return <FlowProviderShell session={session} />;
}
