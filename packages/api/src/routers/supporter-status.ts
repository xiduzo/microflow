/**
 * A user's Supporter status, remembered per user for a few minutes.
 *
 * The status lives at the payment provider, and asking for it is a network
 * round trip. The web app asks on every page that shows a supporter badge, so
 * without this each of those requests waited on the provider.
 *
 * Kept free of the provider client and the server env so it runs in tests
 * with a fake lookup and a fake clock; `supporters.ts` wires the real ones.
 */

export type SupporterStatus = { isSupporter: boolean; since: string | null };

export const NOT_A_SUPPORTER: SupporterStatus = { isSupporter: false, since: null };

export type SupporterStatusCacheOptions = {
  /**
   * Ask the provider. Resolves with the status (a definite "not a supporter"
   * included); throws when the provider could not answer.
   */
  lookup(userId: string): Promise<SupporterStatus>;
  /** How long a "supporter" answer is served. */
  ttlMs?: number;
  /**
   * How long a "not a supporter" answer is served. Shorter, because nothing
   * tells this process when a user subscribes: it is how long someone who
   * just paid can still be shown as not supporting.
   */
  negativeTtlMs?: number;
  /** Users remembered at once; the oldest entry goes first. */
  maxEntries?: number;
  now?: () => number;
};

type Entry = {
  status: Promise<SupporterStatus>;
  /** `Infinity` while the lookup is in flight. */
  expiresAt: number;
};

export function createSupporterStatusCache(options: SupporterStatusCacheOptions) {
  const {
    lookup,
    ttlMs = 5 * 60 * 1000,
    negativeTtlMs = 60 * 1000,
    maxEntries = 5_000,
    now = Date.now,
  } = options;
  // Insertion-ordered, so the first key is the oldest entry.
  const entries = new Map<string, Entry>();

  function makeRoom() {
    if (entries.size < maxEntries) return;
    const at = now();
    for (const [userId, entry] of entries) {
      if (entry.expiresAt <= at) entries.delete(userId);
    }
    while (entries.size >= maxEntries) {
      const oldest = entries.keys().next();
      if (oldest.done) break;
      entries.delete(oldest.value);
    }
  }

  return {
    /**
     * The user's status. Never rejects: a provider failure reads as "not a
     * supporter" for this call only and is not remembered, so the next call
     * asks again. Concurrent calls for one user share a single lookup.
     */
    get(userId: string): Promise<SupporterStatus> {
      const cached = entries.get(userId);
      if (cached && cached.expiresAt > now()) return cached.status;

      entries.delete(userId);
      makeRoom();

      const entry: Entry = {
        expiresAt: Number.POSITIVE_INFINITY,
        status: lookup(userId).then(
          (status) => {
            entry.expiresAt = now() + (status.isSupporter ? ttlMs : negativeTtlMs);
            return status;
          },
          () => {
            // Only if it is still ours: an invalidate may have replaced it.
            if (entries.get(userId) === entry) entries.delete(userId);
            return NOT_A_SUPPORTER;
          },
        ),
      };
      entries.set(userId, entry);
      return entry.status;
    },

    /** Forget a user, so their next `get` asks the provider. */
    invalidate(userId: string): void {
      entries.delete(userId);
    },

    /** Entries held, expired ones included until they are swept. */
    get size(): number {
      return entries.size;
    },
  };
}
