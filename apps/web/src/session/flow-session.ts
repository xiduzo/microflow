import * as Y from "yjs";
import {
  FlowDocument,
  SyncProvider,
  classifyClose,
  type SyncProviderEvents,
} from "@microflow/collab";
import { reportError } from "@/lib/report-error";
import { CloudFlowCache } from "./cloud-flow-cache";
import { startHandlePruning, type HandleSets } from "./handle-pruning";
import { IndexeddbSyncAdapter } from "./indexeddb-sync-adapter";
import { readOnlyDocument } from "./read-only-document";
import {
  SessionStatusMachine,
  bindSessionStatus,
  constantSessionStatus,
  initialSessionStatusState,
  localSessionStatus,
  type FlowSessionStatus,
  type SignInState,
  type SessionStatusSource,
  type SessionStatusStore,
} from "./session-status";
import type { RemoteSyncAdapter, SyncAdapter } from "./sync-adapter";

export type FlowMode = "local" | "cloud";

/**
 * The access level the local user has on this session's flow — mirrors the
 * server's Flow Role. `null` for surfaces where the notion doesn't apply
 * (local flows, previews); those are governed by `readOnly` alone.
 */
export type FlowRole = "viewer" | "editor" | "owner";

export type FlowSession = {
  readonly flowId: string;
  readonly mode: FlowMode;
  /** The local user's Flow Role on a cloud flow; `null` otherwise. */
  readonly role: FlowRole | null;
  /**
   * True when node components must not write back to the doc. Three sources:
   * preview/thumbnail surfaces, a cloud flow the local user only has Viewer
   * access to, and a live access change the room announced (demotion, or
   * access lost) — see `withLiveAccess`. The Yjs room drops a Viewer's writes,
   * so letting the editor accept them locally would silently diverge the two
   * documents.
   *
   * Consumed by `useNodeControls` (suppresses the Leva→Yjs commit effect),
   * `ReactFlowBridge` (suppresses structural writes) and the canvas
   * (disables dragging, connecting and deleting).
   */
  readonly readOnly: boolean;
  readonly doc: FlowDocument;
  readonly sync: SyncAdapter;
  /** Flow Session Status: connection, saving, access. See `session-status.ts`. */
  readonly status: SessionStatusStore;
  destroy(): void;
};

export function createLocalSession(): FlowSession {
  const doc = FlowDocument.createEmpty();
  doc.setMeta({ name: "Local Flow", description: "Local development flow" });
  const sync = new IndexeddbSyncAdapter(doc);
  return makeSession("local", "local", doc, sync, false, null, localSessionStatus(sync));
}

export type CreateCloudSessionOptions = {
  flowId: string;
  wsUrl: string;
  user: { id: string; name: string; color?: string; icon?: string; isSupporter?: boolean };
  /**
   * Bearer token reader, called before every connection attempt so a
   * refreshed token is picked up on reconnect. Desktop only; the web relies
   * on the session cookie.
   */
  getAuthToken?: () => string | undefined;
  /**
   * Ask the auth client to refresh the session after the server rejected it
   * (1008). Awaited before each bounded re-auth attempt. See `SyncProvider`.
   */
  refreshAuth?: () => Promise<unknown>;
  /** A server-side snapshot to seed the doc with before the socket syncs. */
  initialData?: Uint8Array;
  /** The local user's Flow Role, from `flow.get`. Viewers get a read-only session. */
  role?: FlowRole;
  /**
   * Open before the server has stated the user's access: the session is
   * read-only until `confirmCloudAccess` (the role `flow.get` returned) or the
   * room (its access message) says otherwise. Ignored when `role` is given.
   */
  awaitAccess?: boolean;
  /**
   * Keep a copy of the flow on this device (`CloudFlowCache`) and open from it:
   * a repeat open has content before the network answers.
   */
  localCopy?: boolean;
  /**
   * Open before the server has confirmed who is signed in: `user` is the one
   * this device remembers (a cold load). The session shows the copy on this
   * device read-only, joins no room, and asks `flow.get` nothing until
   * `setCloudSignIn(session, "confirmed")`.
   */
  awaitSignIn?: boolean;
};

/** Transaction origin of a server snapshot applied after the session was made. */
const SEED_ORIGIN = "seed";

/** What a cloud session offers beyond `FlowSession`, reached through the functions below. */
type CloudSessionControls = {
  userId: string;
  content: ContentStore;
  signIn(state: SignInState): void;
  updateUser(user: CloudSessionUser): void;
  copyRestored: Promise<boolean>;
  confirmAccess(role: FlowRole): void;
  seed(snapshot: Uint8Array | undefined): void;
  purgeLocalCopy(): Promise<void>;
};

const cloudControls = new WeakMap<FlowSession, CloudSessionControls>();

/** Whether a session's document has something to show yet. */
type ContentStore = {
  getSnapshot(): boolean;
  subscribe(listener: () => void): () => void;
};

const ALWAYS_HAS_CONTENT: ContentStore = { getSnapshot: () => true, subscribe: () => () => {} };

/**
 * Whether the session's document holds the flow, from any source: the copy on
 * this device, a server snapshot, or the room's sync. `false` only for a cloud
 * session still waiting on all three; the editor shows a loading state then,
 * since an empty canvas would read as an empty flow.
 */
export function sessionContent(session: FlowSession): ContentStore {
  return cloudControls.get(session)?.content ?? ALWAYS_HAS_CONTENT;
}

/**
 * Tell a session opened with `awaitAccess` the role `flow.get` returned. The
 * room's own statement wins: once it has spoken this does nothing.
 */
export function confirmCloudAccess(session: FlowSession, role: FlowRole): void {
  cloudControls.get(session)?.confirmAccess(role);
}

/**
 * Hand a session the server snapshot `flow.get` returned. Applied while no
 * socket is open: with one, the room's sync carries the same state, and a
 * snapshot applied then would be sent straight back to the room as an edit.
 * A snapshot handed over while the socket is open and not in sync yet is held:
 * it is applied when that socket closes before the sync, and dropped when the
 * sync completes (`holdSeedWhileConnected`).
 */
export function seedCloudSession(session: FlowSession, snapshot: Uint8Array | undefined): void {
  cloudControls.get(session)?.seed(snapshot);
}

/**
 * Tell a session opened with `awaitSignIn` where the sign-in check stands.
 * `confirmed` joins the room; the session then gets its access as any other
 * (`confirmCloudAccess`, the room's access message). Once confirmed, later
 * calls do nothing.
 */
export function setCloudSignIn(session: FlowSession, state: SignInState): void {
  cloudControls.get(session)?.signIn(state);
}

/** How the local user appears to the room. */
export type CloudSessionUser = Omit<CreateCloudSessionOptions["user"], "id">;

/**
 * Show the room a name, colour or icon learnt after the session was built (the
 * profile loads after the canvas). Peers see the change at once.
 */
export function updateCloudUser(session: FlowSession, user: CloudSessionUser): void {
  cloudControls.get(session)?.updateUser(user);
}

/**
 * Resolves once the copy on this device has been read: `true` when it held
 * the flow, `false` when there was none (or no copy is kept).
 */
export function cloudCopyRestored(session: FlowSession): Promise<boolean> {
  return cloudControls.get(session)?.copyRestored ?? Promise.resolve(false);
}

/** The id of the user a cloud session was opened for; `null` for other sessions. */
export function cloudSessionUserId(session: FlowSession): string | null {
  return cloudControls.get(session)?.userId ?? null;
}

/** Delete this session's copy on the device, and keep none from here on. */
export function purgeLocalCopy(session: FlowSession): Promise<void> {
  return cloudControls.get(session)?.purgeLocalCopy() ?? Promise.resolve();
}

/**
 * The session never writes flow meta on open. The server seeds `meta.name`
 * when it creates the document and owns it from there; a client writing the
 * row's name back on every open was a second owner whose write raced the
 * seed, generated an update per open, and was dropped for Viewers anyway.
 */
export function createCloudSession(options: CreateCloudSessionOptions): FlowSession {
  const doc = FlowDocument.createEmpty();
  // Registered before the provider's own listener, so that when the provider
  // reports a change as a local edit, the origin of that change is known here.
  let lastOrigin: unknown = null;
  doc.doc.on("update", (_update: Uint8Array, origin: unknown) => {
    lastOrigin = origin;
  });
  let hasContent = options.initialData !== undefined;
  const contentListeners = new Set<() => void>();
  const gotContent = () => {
    if (hasContent) return;
    hasContent = true;
    for (const listener of contentListeners) listener();
  };
  // Seed before the socket syncs, and keep the seed out of the undo history
  // so ctrl-Z cannot unwind into an empty document. A seed persisted before
  // ADR-0019 is deliberately NOT upgraded here: the server upgrades the room
  // when it loads it and syncs that down, and a second, client-side upgrade
  // would race it (two maps per node; the loser's pre-sync edits dropped).
  // `FlowDocument` reads the old shape until the server's upgrade arrives.
  if (options.initialData) {
    Y.applyUpdate(doc.doc, options.initialData);
    doc.clearHistory();
  }
  const provider = new SyncProvider({
    flowId: options.flowId,
    doc: doc.doc,
    wsUrl: options.wsUrl,
    user: options.user,
    authToken: options.getAuthToken,
    refreshAuth: options.refreshAuth,
    // A user the server has not confirmed joins no room: the socket would
    // carry whatever sign-in the browser holds, which may be someone else's.
    connect: !options.awaitSignIn,
  });
  // `SyncProvider` satisfies the adapter port directly; the annotation is the
  // compile-time proof.
  const sync: RemoteSyncAdapter = provider;
  const role = options.role ?? null;
  const awaitingAccess = options.awaitAccess === true && options.role === undefined;
  const readOnly = awaitingAccess || role === "viewer";

  const cache = options.localCopy
    ? new CloudFlowCache(doc.doc, options.user.id, options.flowId)
    : null;

  // The stored copy loading and a server snapshot are the document catching
  // up, not edits the room is waiting for: the status must not count them.
  const isCatchUp = (origin: unknown) => origin === SEED_ORIGIN || cache?.isOrigin(origin) === true;
  const source: SessionStatusSource = {
    get state() {
      return provider.state;
    },
    get access() {
      return provider.access;
    },
    on: (event, callback) => {
      if (event !== "localUpdate") return provider.on(event, callback as never);
      return provider.on("localUpdate", () => {
        if (isCatchUp(lastOrigin)) return;
        cache?.setUnsynced(true);
        (callback as () => void)();
      });
    },
  };

  let signInPending = options.awaitSignIn === true;
  const status = new SessionStatusMachine(
    initialSessionStatusState({ readOnly, signIn: signInPending ? "checking" : "confirmed" }),
  );
  const unbindStatus = bindSessionStatus(status, source);

  const unbindCache = cache ? followLocalCopy(cache, provider, status, gotContent) : () => {};
  const offSynced = provider.on("synced", gotContent);
  const seeding = holdSeedWhileConnected(provider, (snapshot) => {
    if (snapshot) Y.applyUpdate(doc.doc, snapshot, SEED_ORIGIN);
    gotContent();
  });

  const session = makeSession("cloud", options.flowId, doc, sync, readOnly, role, status, () => {
    unbindStatus();
    unbindCache();
    offSynced();
    seeding.stop();
    contentListeners.clear();
    cache?.destroy();
  });

  cloudControls.set(session, {
    userId: options.user.id,
    signIn: (state) => {
      if (!signInPending) return;
      status.dispatch({ type: "sign-in", state });
      if (state !== "confirmed") return;
      signInPending = false;
      provider.connect();
    },
    updateUser: (user) => provider.updateLocalUser(user),
    copyRestored: cache?.whenRestored ?? Promise.resolve(false),
    content: {
      getSnapshot: () => hasContent,
      subscribe: (listener) => {
        contentListeners.add(listener);
        return () => contentListeners.delete(listener);
      },
    },
    confirmAccess: (confirmed) => {
      if (provider.access !== null) return;
      status.dispatch({ type: "access", access: confirmed === "viewer" ? "read" : "write" });
    },
    seed: seeding.seed,
    purgeLocalCopy: () => cache?.purge() ?? Promise.resolve(),
  });
  return session;
}

/** The slice of `SyncProvider` a held seed follows. A fake satisfies it in tests. */
export type SeedSource = Pick<SyncProvider, "isSynced" | "isConnected"> & {
  on(event: "state", callback: SyncProviderEvents["state"]): () => void;
};

/**
 * Decide when a server snapshot may be applied to a session's document
 * (`seedCloudSession`).
 *
 * - No socket is open: `apply` it now.
 * - The room is in sync: the document has the room's state, which is newer
 *   than any snapshot. The snapshot is dropped.
 * - A socket is open and the sync has not completed: the snapshot is held.
 *   Applied now it would go to the room as an edit. When the socket then
 *   closes before the sync, the snapshot is all there is, and it is applied;
 *   when the sync completes, it is dropped.
 *
 * `apply` is also called for an `undefined` snapshot: the server has no
 * document for the flow, which is an answer too (an empty flow).
 */
export function holdSeedWhileConnected(
  provider: SeedSource,
  apply: (snapshot: Uint8Array | undefined) => void,
): { seed(snapshot: Uint8Array | undefined): void; stop(): void } {
  let held: { snapshot: Uint8Array | undefined } | null = null;
  const settle = () => {
    if (!held) return;
    if (provider.isSynced) {
      held = null;
      return;
    }
    if (provider.isConnected()) return;
    const { snapshot } = held;
    held = null;
    apply(snapshot);
  };
  const off = provider.on("state", settle);
  return {
    seed(snapshot) {
      held = { snapshot };
      settle();
    },
    stop() {
      off();
      held = null;
    },
  };
}

/** The slice of `SyncProvider` a local copy follows. A fake satisfies it in tests. */
export type LocalCopySource = Pick<SyncProvider, "access" | "isSynced"> & {
  on<K extends "accessDenied" | "access" | "ack">(
    event: K,
    callback: SyncProviderEvents[K],
  ): () => void;
};

/**
 * Keep a session's local copy honest about the server's authority (ADR-0051).
 *
 * - The copy has content: the session has something to show.
 * - The room refuses the user for good (a terminal close): the copy is deleted.
 * - The copy holds edits the room never confirmed, and the room grants read
 *   access only: those edits will not be accepted, so the copy is deleted (a
 *   reload shows the server's flow) and the status counts them as unsaved.
 * - The room confirms it stored what this client sent: nothing is unconfirmed.
 */
export function followLocalCopy(
  cache: CloudFlowCache,
  provider: LocalCopySource,
  status: SessionStatusMachine,
  gotContent: () => void,
): () => void {
  let live = true;
  void cache.whenRestored.then((restored) => {
    if (!live || !restored) return;
    gotContent();
    // Edits from an earlier session that never reached the room are still
    // only here. Count them, so "unsynced" is true until the room takes them.
    if (cache.openedUnsynced) status.dispatch({ type: "local-update" });
    if (provider.access === "read") dropUnconfirmed();
  });

  const dropUnconfirmed = () => {
    if (cache.hasUnsynced) void cache.purge();
  };
  const unsubs = [
    provider.on("accessDenied", (_reason, code) => {
      if (classifyClose(code) === "terminal") void cache.purge();
    }),
    provider.on("access", (access) => {
      if (access === "read") dropUnconfirmed();
    }),
    provider.on("ack", () => {
      // The room acks on join too, before it has this client's edits, and it
      // acks a reader whose edits it dropped. Neither confirms anything.
      const { unsyncedChanges, readOnly } = status.getSnapshot();
      if (provider.isSynced && provider.access === "write" && !readOnly && unsyncedChanges === 0) {
        cache.setUnsynced(false);
      }
    }),
  ];
  return () => {
    live = false;
    unsubs.forEach((unsub) => unsub());
  };
}

/** The writable document behind a session, for `withLiveAccess`. */
const writableDocs = new WeakMap<FlowSession, FlowDocument>();

/** What sessions made from here on prune vanished handles with. See {@link provideHandleSets}. */
let handleSets: HandleSets | null = null;

/**
 * Tell the session vertical which handles a node offers, so that sessions can
 * remove the edges of a handle that vanishes (`startHandlePruning`).
 *
 * The session knows documents and nothing about nodes, and must not import
 * them, so the app's entry point hands this in once, before the first session
 * is made (`main.tsx` passes `nodeHandles`). It is app-wide and not a
 * parameter of each session because every maker of a session has to agree:
 * sessions are shared through the registry, and one made without it (to save
 * a template into the local flow, say) is the same session the editor then
 * opens.
 *
 * A session reads it when it starts pruning. Without it a session repairs
 * dangling edges only, which is a wiring mistake and is reported as one (see
 * `reportMissingHandleSets`). Pass `null` to take it away again (tests).
 */
export function provideHandleSets(of: HandleSets | null): void {
  handleSets = of;
  missingHandleSetsReported = false;
}

let missingHandleSetsReported = false;

/**
 * A writable session is starting and nobody has said what a node's handles
 * are. Nothing else would show it: the session works, and edges at handles a
 * settings change removes simply stay. So it goes to the app's failure surface
 * (`reportError`, ADR-0029), once, not once per session.
 */
function reportMissingHandleSets(): null {
  if (!missingHandleSetsReported) {
    missingHandleSetsReported = true;
    reportError(
      new Error(
        "A writable flow session started before provideHandleSets was called: edges at handles a settings change removes will not be pruned.",
      ),
      { source: "action" },
    );
  }
  return null;
}

export function makeSession(
  mode: FlowMode,
  flowId: string,
  doc: FlowDocument,
  sync: SyncAdapter,
  readOnly: boolean,
  role: FlowRole | null = null,
  status: SessionStatusStore = constantSessionStatus(readOnly),
  onDestroy: () => void = () => {},
): FlowSession {
  let destroyed = false;
  const stopEdgePruning = pruneWhileWritable(doc, status);
  const session: FlowSession = {
    flowId,
    mode,
    role,
    readOnly,
    // One write-guard for every call site that reaches the doc directly.
    doc: readOnly ? readOnlyDocument(doc) : doc,
    sync,
    status,
    destroy(): void {
      if (destroyed) return;
      destroyed = true;
      stopEdgePruning();
      onDestroy();
      sync.destroy();
      doc.destroy();
    },
  };
  writableDocs.set(session, doc);
  return session;
}

/**
 * Whether a change that arrives from outside is a peer editing right now: the
 * session is in sync with its room. In every other state what arrives is the
 * document loading or catching up (a local flow has no peers at all). Handle
 * pruning treats the two differently; see `startHandlePruning`.
 */
function peersAreLive(status: FlowSessionStatus): boolean {
  return status.kind === "connected" || status.kind === "saving" || status.kind === "saved";
}

/**
 * Keep `doc` free of edges that attach to nothing, for as long as this client
 * may write. Two repairs run side by side:
 *
 * - dangling edges: a node delete racing a peer's new edge
 *   (`FlowDocument.startEdgePruning`);
 * - vanished handles: a settings change that takes a handle off a node
 *   (`startHandlePruning`), with the handle sets the app provided
 *   (`provideHandleSets`).
 *
 * Pruning belongs to the session, not the canvas: an Editor's document must
 * repair itself whether or not a canvas is mounted. It follows the live
 * `readOnly` of the session status, so a Viewer never prunes, a demotion or a
 * lost access stops it, and a promotion starts it. Previews are constant
 * read-only and never prune. Returns the stop function for `destroy`.
 */
function pruneWhileWritable(doc: FlowDocument, status: SessionStatusStore): () => void {
  let stop: (() => void) | null = null;
  const follow = () => {
    const writable = !status.getSnapshot().readOnly;
    if (writable && stop === null) {
      const stopEdges = doc.startEdgePruning();
      const stopHandles = handleSets
        ? startHandlePruning(doc, handleSets, {
            isLive: () => peersAreLive(status.getSnapshot()),
            subscribe: (listener) => status.subscribe(listener),
          })
        : reportMissingHandleSets();
      stop = () => {
        stopEdges();
        stopHandles?.();
      };
    } else if (!writable && stop !== null) {
      stop();
      stop = null;
    }
  };
  follow();
  const unsubscribe = status.subscribe(follow);
  return () => {
    unsubscribe();
    stop?.();
    stop = null;
  };
}

/**
 * The session as the editor should see it, given the access the room states
 * right now.
 *
 * A session is built with the role `flow.get` returned at page load. The room
 * can change that live (ADR-0015): a demotion must stop the canvas accepting
 * edits the room will drop, and a promotion should let a Viewer edit without a
 * reload. Returns `session` itself when nothing differs, otherwise a view that
 * shares its doc, sync and status — never destroy the view; the registry owns
 * the original.
 */
export function withLiveAccess(session: FlowSession, readOnly: boolean): FlowSession {
  if (session.readOnly === readOnly) return session;
  const writable = writableDocs.get(session);
  if (!writable) return session;
  let role = session.role;
  if (readOnly && role !== null) role = "viewer";
  if (!readOnly && role === "viewer") role = "editor";
  return {
    ...session,
    role,
    readOnly,
    doc: readOnly ? readOnlyDocument(writable) : writable,
    destroy: () => {},
  };
}
