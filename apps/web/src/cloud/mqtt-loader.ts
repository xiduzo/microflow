// `mqtt.js` on demand.
//
// The client is some 370 KB, and only a page that opens a broker connection
// uses it: a flow with a broker in use, the reachability probe of a configured
// broker, the Connection Console. So nothing imports it statically. Everything
// that connects asks for it here, and the bundler puts it in a chunk of its
// own that is fetched at the first connection (as ADR-0021 does for the LLM
// SDK).

/** The `mqtt.js` module: `connect` and the rest of its default export. */
export type Mqtt = typeof import("mqtt").default;

/**
 * The `mqtt.js` module, fetched on the first call. The module system keeps
 * it once it has it, so a later call costs a microtask. It rejects when the
 * chunk cannot be fetched (the page went offline before its first
 * connection). Nothing is kept of a failure here: every call asks the module
 * system again, so a later call can succeed. The caller decides when to call
 * again (`opening` in `mqtt-client.ts`).
 */
export async function loadMqtt(): Promise<Mqtt> {
  return (await import("mqtt")).default;
}
