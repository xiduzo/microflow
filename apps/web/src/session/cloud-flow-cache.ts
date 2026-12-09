import { IndexeddbPersistence } from "y-indexeddb";
import type * as Y from "yjs";
import { probeIndexedDb } from "./indexeddb-sync-adapter";

/**
 * The copy of a cloud flow kept on this device (ADR-0051).
 *
 * A read-through cache of the flow's Yjs document in IndexedDB, one database
 * per user and flow. A repeat open loads it into the session's document before
 * the network answers, so the canvas renders at once; the room then merges it
 * with the server's state through the normal Yjs sync. It decides nothing
 * about access: the room and `flow.get` do, and a copy is purged when either
 * refuses the user, when the flow is deleted, and when the user's sign-in ends.
 * A purge in one tab reaches the others: a tab lets go of a copy that is no
 * longer in the index (`letGoOfUnlisted`).
 *
 * Every copy is listed in an index (`localStorage`), because IndexedDB cannot
 * be asked portably which databases exist. A copy is only kept once it is
 * listed: where the index cannot be written, nothing is cached, so there is
 * never a copy that a purge cannot find.
 */

type IndexEntry = {
  userId: string;
  flowId: string;
  /**
   * The copy may hold edits the room has not confirmed it received. Decides
   * what happens when the room then grants read access only: see
   * `createCloudSession`.
   */
  unsynced?: boolean;
};

type Index = Record<string, IndexEntry>;

const INDEX_KEY = "microflow-cloud-flow-copies";
const DB_PREFIX = "microflow-cloud-flow";

/** The database name of one user's copy of one flow. */
export function cloudFlowCacheName(userId: string, flowId: string): string {
  return `${DB_PREFIX}:${encodeURIComponent(userId)}:${encodeURIComponent(flowId)}`;
}

function storage(): Storage | null {
  try {
    return (globalThis as { localStorage?: Storage }).localStorage ?? null;
  } catch {
    // A SecurityError where site data is blocked.
    return null;
  }
}

function readIndex(): Index {
  try {
    const raw = storage()?.getItem(INDEX_KEY);
    const parsed: unknown = raw ? JSON.parse(raw) : {};
    return typeof parsed === "object" && parsed !== null ? (parsed as Index) : {};
  } catch {
    return {};
  }
}

/** Whether the index now holds `index`. `false` where it cannot be written. */
function writeIndex(index: Index): boolean {
  try {
    const store = storage();
    if (!store) return false;
    store.setItem(INDEX_KEY, JSON.stringify(index));
    return true;
  } catch {
    return false;
  }
}

function updateEntry(name: string, entry: IndexEntry | null): boolean {
  const index = readIndex();
  if (entry) index[name] = entry;
  else delete index[name];
  return writeIndex(index);
}

/** The copies open in this tab, which must let go of their database before it is deleted. */
const open = new Map<string, Set<CloudFlowCache>>();

/**
 * Let go of every copy open in this tab that the index no longer lists:
 * another tab purged it (a sign-out there, a refusal, a deleted flow). The
 * session carries on from the network and keeps no copy, as after a purge of
 * its own, so its next edit does not list the copy again; and the other tab's
 * delete of the database, which waits for this tab's connection to it, goes
 * through.
 */
function letGoOfUnlisted(): void {
  const index = readIndex();
  // Copies of both, taken first: letting go of a copy takes it out of them.
  for (const [name, instances] of Array.from(open)) {
    if (name in index) continue;
    for (const instance of Array.from(instances)) instance.destroy();
  }
}

let followingIndex = false;

/** Hear of the index changing in another tab: `storage` fires in every tab but the one that wrote. */
function followIndex(): void {
  if (followingIndex) return;
  const scope = globalThis as { addEventListener?: (type: string, listener: (event: Event) => void) => void };
  if (typeof scope.addEventListener !== "function") return;
  followingIndex = true;
  scope.addEventListener("storage", (event) => {
    // `key` is `null` when the whole storage was cleared.
    const key = (event as StorageEvent).key;
    if (key === null || key === undefined || key === INDEX_KEY) letGoOfUnlisted();
  });
}

export class CloudFlowCache {
  private readonly name: string;
  private persistence: IndexeddbPersistence | null = null;
  private closed = false;
  private restored = false;
  private unsynced: boolean;

  /**
   * Resolves once the stored copy has been loaded into the document: `true`
   * when there was one, `false` when there was none or it could not be read.
   * Never rejects: a flow without a local copy opens from the network.
   */
  readonly whenRestored: Promise<boolean>;

  /** The copy held unconfirmed edits when this session opened it. */
  readonly openedUnsynced: boolean;

  constructor(
    private readonly doc: Y.Doc,
    private readonly userId: string,
    private readonly flowId: string,
  ) {
    this.name = cloudFlowCacheName(userId, flowId);
    this.openedUnsynced = readIndex()[this.name]?.unsynced === true;
    this.unsynced = this.openedUnsynced;

    // Listed before anything is stored, so a purge always finds it.
    if (!updateEntry(this.name, { userId, flowId, unsynced: this.unsynced })) {
      this.closed = true;
      this.whenRestored = Promise.resolve(false);
      return;
    }

    followIndex();
    let instances = open.get(this.name);
    if (!instances) open.set(this.name, (instances = new Set()));
    instances.add(this);

    this.doc.on("update", this.noteRestore);
    this.whenRestored = probeIndexedDb().then(
      () => this.attach(),
      () => false,
    );
  }

  /** Whether a document change with this transaction origin is the stored copy loading. */
  isOrigin(origin: unknown): boolean {
    return this.persistence !== null && origin === this.persistence;
  }

  private noteRestore = (_update: Uint8Array, origin: unknown): void => {
    if (this.isOrigin(origin)) this.restored = true;
  };

  private attach(): Promise<boolean> {
    if (this.closed) return Promise.resolve(false);
    const persistence = new IndexeddbPersistence(this.name, this.doc);
    this.persistence = persistence;
    return new Promise<boolean>((resolve) => {
      persistence.once("synced", () => resolve(!this.closed && this.restored));
      // The probe passed but this store can still fail to open.
      persistence._db.catch(() => resolve(false));
    });
  }

  /**
   * Record whether the copy may hold edits the room has not confirmed. Written
   * only when it changes, so an edit does not cost a storage write.
   */
  setUnsynced(unsynced: boolean): void {
    if (this.closed || this.unsynced === unsynced) return;
    this.unsynced = unsynced;
    updateEntry(this.name, { userId: this.userId, flowId: this.flowId, unsynced });
  }

  get hasUnsynced(): boolean {
    return this.unsynced;
  }

  /** Delete the copy and stop keeping one. The session carries on from the network. */
  purge(): Promise<void> {
    if (this.closed) return Promise.resolve();
    this.close();
    const persistence = this.persistence;
    const released = persistence ? persistence.destroy().catch(() => {}) : Promise.resolve();
    return released
      .then(() => deleteDatabase(this.name))
      .then(() => {
        updateEntry(this.name, null);
      });
  }

  /** Stop following the document. The stored copy stays for the next open. */
  destroy(): void {
    if (this.closed) return;
    this.close();
    this.persistence?.destroy().catch(() => {});
  }

  private close(): void {
    this.closed = true;
    this.doc.off("update", this.noteRestore);
    const instances = open.get(this.name);
    instances?.delete(this);
    if (instances?.size === 0) open.delete(this.name);
  }
}

function deleteDatabase(name: string): Promise<void> {
  return new Promise<void>((resolve) => {
    try {
      const request = indexedDB.deleteDatabase(name);
      request.onsuccess = () => resolve();
      request.onerror = () => resolve();
      // Another tab holds it open; the delete completes when that tab lets go.
      request.onblocked = () => resolve();
    } catch {
      resolve();
    }
  });
}

async function purgeWhere(matches: (entry: IndexEntry) => boolean): Promise<void> {
  const names = Object.entries(readIndex())
    .filter(([, entry]) => matches(entry))
    .map(([name]) => name);
  await Promise.all(
    names.map(async (name) => {
      const instances = [...(open.get(name) ?? [])];
      await Promise.all(instances.map((instance) => instance.purge()));
      await deleteDatabase(name);
      updateEntry(name, null);
    }),
  );
}

/**
 * Delete the local copies of flow `flowId`: `userId`'s when access was refused
 * to that user, every user's when the flow itself is gone.
 */
export function purgeCachedFlow(flowId: string, userId?: string): Promise<void> {
  return purgeWhere(
    (entry) => entry.flowId === flowId && (userId === undefined || entry.userId === userId),
  );
}

/** Delete every local copy `userId` holds: they signed out of this device. */
export function purgeCachedFlowsOf(userId: string): Promise<void> {
  return purgeWhere((entry) => entry.userId === userId);
}
