/**
 * A small in-process cache: each key's value is loaded once and served for
 * `ttlMs`, and at most `maxEntries` keys are held (the least recently used
 * goes first).
 *
 * The promise is what is cached, so callers that ask for a key while it is
 * loading share the one load. A load that fails is not kept. `clear()` drops
 * everything, including loads still in flight: what they read may predate
 * the change that called for the clear.
 */
export class TimedCache<V> {
  private readonly entries = new Map<string, { expiresAt: number; value: Promise<V> }>();

  constructor(
    private readonly options: { ttlMs: number; maxEntries: number; now?: () => number },
  ) {}

  private now(): number {
    return this.options.now?.() ?? Date.now();
  }

  get size(): number {
    return this.entries.size;
  }

  get(key: string, load: () => Promise<V>): Promise<V> {
    const hit = this.entries.get(key);
    if (hit && hit.expiresAt > this.now()) {
      // Re-insert: a Map iterates in insertion order, so the first key is
      // always the least recently used.
      this.entries.delete(key);
      this.entries.set(key, hit);
      return hit.value;
    }

    const entry = { expiresAt: this.now() + this.options.ttlMs, value: load() };
    this.entries.delete(key);
    this.entries.set(key, entry);
    entry.value.catch(() => {
      if (this.entries.get(key) === entry) this.entries.delete(key);
    });

    while (this.entries.size > this.options.maxEntries) {
      const oldest = this.entries.keys().next().value;
      if (oldest === undefined) break;
      this.entries.delete(oldest);
    }
    return entry.value;
  }

  clear(): void {
    this.entries.clear();
  }
}
