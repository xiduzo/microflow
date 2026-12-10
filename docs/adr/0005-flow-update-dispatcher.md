# ADR-0005 — `FlowUpdateDispatcher` class with injected `Sender`, `Scheduler`, and `NodeAdapterRegistry`

- **Status:** accepted
- **Date:** 2026-05-23
- **Deciders:** sander

## Context

[ADR-0003](0003-flow-session-seam.md) extracted the editing + sync layer
into `FlowSession` and reserved the name `FlowUpdateDispatcher` for the
desktop-only observer that pushes `FlowUpdate` payloads to the native
runtime. The actual dispatcher remained a placeholder hook
(`apps/web/src/runtime/use-flow-update-dispatcher.ts`) wrapping the
legacy `flow-store.setupDocSync` logic verbatim — observer + debounced
async callback + direct calls into `useMqttBrokerStore.getState()`,
`useFigmaStore.getState()`, dynamic `import("@/ai/llm-provider")`,
and `invokeCommand("flow_update", ...)`.

That placeholder had three concrete problems:

- **Untestable.** Verifying "remote collaborator update also dispatches
  to runtime" or "credential rotation takes effect on the next call"
  required mounting React, mocking Tauri, mocking zustand stores, and
  awaiting a 500ms debounce. The thing being tested — a payload built
  from doc state + host snapshot, sent through a transport — is
  ordinary logic that should be vitest-able.
- **Tightly coupled to module-load env.** The hook imported the
  codegen'd `NODE_REGISTRY` directly. `NODE_REGISTRY` imports every
  node component, several of which transitively import
  `@/account/auth-client` → `@microflow/env/web` → fails at module load
  when `VITE_SERVER_URL` isn't set. Tests for the dispatcher couldn't
  load the file without the whole web env in scope.
- **Two responsibilities tangled.** The hook simultaneously: (a)
  decided when to dispatch (debounce), (b) gathered host state from
  three sibling stores, (c) walked the node registry to apply host
  adapter patches, (d) built the wire payload, (e) called the IPC
  transport. No name for any of (a)–(e); changing the debounce
  strategy required reading the gathering logic; changing the
  transport required reading the debounce logic.

ADR-0003 D6 promised: *"a follow-up ADR will deepen the dispatcher,
name its internal `FlowUpdate` builder, and decide where
broker/provider gathering belongs."* This ADR delivers that.

## Decision

Replace the placeholder hook with a `FlowUpdateDispatcher` class that
takes five injected dependencies, plus a set of pure helpers that
compose into a `buildFlowUpdate` function.

```text
┌─ Pure helpers (composable, testable) ─────────────────────┐
│  applyHostAdapterPatches(nodes, hostState, registry)       │
│      → { nodes, brokerIds }                                │
│  gatherBrokers(brokerIds, allBrokers) → DispatchedBroker[] │
│  gatherProviders(allProviders) → DispatchedProvider[]      │
│  buildFlowUpdate(doc, snapshot, registry) → FlowUpdate     │
│  FlowSyncBuilder.build(...) → { sync: FlowSync | null }    │
└────────────────────────────────────────────────────────────┘
┌─ FlowUpdateSender (transport seam) ───────────────────────┐
│  interface FlowUpdateSender { send(dispatch) → Promise }   │
│  class TauriFlowUpdateSender (production, wraps IPC)       │
│  class RecordingFlowUpdateSender (test, captures + scripts)│
└────────────────────────────────────────────────────────────┘
┌─ DispatchScheduler (timing seam) ─────────────────────────┐
│  interface DispatchScheduler { schedule, cancel }          │
│  class LeadingEdgeScheduler (production, 100ms window)     │
│  class ManualDispatchScheduler (test, .flush() helper)     │
└────────────────────────────────────────────────────────────┘
┌─ FlowUpdateDispatcher class ──────────────────────────────┐
│  constructor(session, snapshotProvider, sender,            │
│              scheduler, registry)                          │
│      - subscribes to session.doc.onAnyChange               │
│      - fires one immediate dispatch on construction        │
│  private requestDispatch() → scheduler.schedule(...)       │
│  async dispatchNow() → snapshot + sender.send              │
│  destroy() → unobserve + scheduler.cancel; idempotent      │
└────────────────────────────────────────────────────────────┘
┌─ React adapter (thin) ────────────────────────────────────┐
│  useFlowUpdateDispatcher(session) — useState lazy init +   │
│  useEffect cleanup; wires production sender + scheduler +  │
│  NODE_REGISTRY; isDesktop-gated at the route, not here.    │
└────────────────────────────────────────────────────────────┘
```

Seven sub-decisions:

- **D1 — Class with injected dependencies, not closures over module
  imports.** Matches the
  [`ReactFlowBridge`](0004-react-flow-bridge.md) pattern and the
  per-capability service-trait discipline from
  [ADR-0025](0025-per-capability-service-traits.md). Lifecycle
  (observer + scheduler + sender) lives on the class with `destroy()`
  as the single cleanup entry point. Hook owns wiring + React-tied
  side effects; class owns the dispatch logic.

- **D2 — `FlowUpdateSender` interface, with production + recording
  adapters from day one.** `TauriFlowUpdateSender` wraps the IPC
  call; `WasmFlowUpdateSender` hands the sync to the browser runtime;
  `RecordingFlowUpdateSender` captures every `FlowDispatch`, applies it
  to a `FlowMirror` (so a test reads the whole flow the runtime holds)
  and accepts scripted errors via `scriptError(msg)`.
  Mirrors `RemoteSyncAdapter` / `RecordingSyncAdapter` from
  [ADR-0025](0025-per-capability-service-traits.md). Production and
  test paths are split across two files (`flow-update-sender.ts`,
  `tauri-flow-update-sender.ts`) so the test bundle doesn't import
  Tauri / `@microflow/env`.

- **D3 — `DispatchScheduler` interface for the dispatch timing.**
  Production uses `LeadingEdgeScheduler` with a 100 ms window: the
  first edit is sent on the next microtask, and further edits inside
  the window coalesce into one trailing dispatch of the latest state,
  which opens the next window. A discrete edit reaches the runtime at
  once; typing or a slider drag sends at most one update per 100 ms,
  and the final value always lands. Edits that change nothing the
  runtime reads (a node move or selection) build an empty sync and
  send nothing (D7), not by the scheduler. The same scheduler
  serves the browser (wasm) runtime and the desktop host: both sit
  behind `FlowUpdateSender`. `ManualDispatchScheduler` exposes a
  `.flush()` method for tests so they can drive dispatch timing
  deterministically. The dispatcher itself knows nothing about timing —
  it just calls `scheduler.schedule(cb)`.

- **D4 — `HostSnapshotProvider: () => HostSnapshot` re-read on every
  dispatch, not snapshotted at construction.** Live MQTT broker
  configs and LLM provider credentials change while the dispatcher
  lives (user adds a broker, rotates an API key). The provider
  function returns the current `HostSnapshot` at each dispatch — same
  pattern as the Rust side's [`LlmRegistry`](../../apps/web/src-tauri/src/runtime/services/llm.rs)
  "live `Arc<dyn Trait>`, not value snapshot" decision in
  [ADR-0025 D2](0025-per-capability-service-traits.md). The hook
  reads from `useMqttBrokerStore.getState()` /
  `useLlmProviderStore.getState()` / `useFigmaStore.getState()`
  inside the provider closure.

- **D5 — `NodeAdapterRegistry` injected, not imported from codegen.**
  The dispatcher's `buildFlowUpdate` walks per-node `NodeHostAdapter`s
  to apply `prepareData` patches and collect broker IDs. Directly
  importing `NODE_REGISTRY` would pull every generated node component
  module into the dispatcher's import graph — including ones that
  transitively touch `@microflow/env/web` and crash in test
  environments without `VITE_SERVER_URL`. The dispatcher accepts a
  minimal `Record<instance, { adapter? }>` shape and the production
  hook passes `NODE_REGISTRY`; tests pass `{}` or hand-built stubs
  that exercise specific adapter behaviour. This decouples the
  dispatcher module from the generated registry.

- **D6 — Pure helpers as named exports, dispatcher composes them.**
  `applyHostAdapterPatches`, `gatherBrokers`, `gatherProviders`,
  `buildFlowUpdate` are all pure functions in
  `flow-update-dispatcher.ts`, individually testable. Reading the
  dispatcher's `dispatchNow()` is a four-line composition; reading
  the helpers tells you *what* each step does. The current
  implementation had all four jobs inlined in one debounced
  async callback.

- <a id="flow-sync-snapshot-then-deltas"></a>**D7 — Flow sync: a
  snapshot, then deltas.** What crosses to the runtime is a `FlowSync`
  (`crates/microflow-core/src/flow_sync.rs`, ts-rs bound), tagged `kind`:

  ```text
  { kind: "snapshot", version, flow: { nodes, edges } }
  { kind: "delta", base, version, nodes, removedNodes, edges, removedEdges }
  ```

  A delta carries each added or changed node whole (by `id`) and each
  added or changed edge whole (by its key: the edge `id`, or
  `source/sourceHandle/target/targetHandle` when it has none), plus the
  ids and keys that went. A changed item keeps its place in the order;
  a new one goes last; a snapshot sets the order. Edge order is fan-out
  order, so a flow reached by deltas routes exactly as the same flow
  sent whole.

  `FlowSyncBuilder` keeps what it last sent: per node, the projection
  (`type`, host-adapter-patched `data`) keyed by the node's object
  identity in `FlowDocument` and by the host state the adapters read, so
  only a node the edit touched is projected and compared. A move or a
  selection changes neither, and builds no sync. Host state an adapter
  patches in (the Figma Bridge ID) changes the host key and re-sends the
  nodes it patches. Brokers and providers travel beside every sync
  (D4); a change to them alone sends an empty delta.

  **Versions and resync.** Each sync is one version past the last; a
  delta names its `base`. `FlowModel` in core holds the flow and its
  version, and applies a delta only on that base. A delta on another
  base changes nothing and is refused with an error that starts with
  `RESYNC_PREFIX` (`"flow version mismatch"`); the browser runtime
  answers `syncFlow` with `{ kind: "resync" }` in place of the effects.
  A snapshot is never refused. The editor sends a snapshot:

  - on its first dispatch, and on `dispatchNow()`;
  - after any failed send (a dead actor, a refused flow, a fault), as
    the runtime may not hold what the failed send carried;
  - after a `resync` answer, at once and on the current doc.

  The runtime side keeps the flow too. The desktop actor holds a
  `FlowModel` and starts a rebuilt runtime (board connect, respawn after
  a panic) on `to_snapshot()` at the same version, so the next delta
  still applies. The browser `BoardController` holds a `FlowMirror` and
  starts each reactor it attaches on its snapshot.

  **Core applies a delta in O(changed).** `FlowModel::apply` returns
  the `FlowChange` (nodes upserted or removed, edges in and out);
  `FlowRuntime::sync_flow` builds, reconfigures
  ([ADR-0052](0052-a-changed-node-may-take-its-settings-in-place.md)) or
  removes only those nodes, updates the router edge by edge, judges pins
  again only for nodes whose node or incoming edges changed, and plans
  the board again only when a touched node's wiring changed. Both hosts
  run this one path. `FlowRuntime::update_flow` (a whole flow) is a
  snapshot one version on.

## Consequences

**Positive**

- **17 vitest cases**, all green, exercising every leg: pure helpers
  (`gatherBrokers`, `gatherProviders`, `buildFlowUpdate`, three
  `applyHostAdapterPatches` cases), dispatcher integration (initial
  dispatch, mutation-triggered, coalescing across mutations, credential
  rotation, scripted error, destroy + idempotent destroy,
  dispatchNow-after-destroy returns error, remote-origin parity).
  None require React, Tauri, or the env module to load.
- **Production parity.** `useFlowUpdateDispatcher` is a 35-LOC hook
  that constructs the dispatcher with production sender +
  scheduler + `NODE_REGISTRY`. The route still gates on `isDesktop`.
  Existing call sites unchanged.
- **Sender + Scheduler are real seams.** Two adapters each
  (production + recording / leading-edge + manual) from day one — per the
  "one adapter = hypothetical, two = real" rule in
  [`LANGUAGE.md`](../../.claude/skills/improve-codebase-architecture/LANGUAGE.md).
  Adding a `BatchingScheduler` (e.g. coalesce by structural-change
  count) or a `ReplayingFlowUpdateSender` (e.g. log to disk for
  post-mortem) is template work.
- **Credential rotation now testable.** Test
  `"snapshot provider re-read on every dispatch"` proves it: vary the
  closed-over API key between dispatches, assert each payload carries
  the latest. The Rust-side `LlmRegistry`
  ([ADR-0025 D2](0025-per-capability-service-traits.md)) is now
  paired with a host-side dispatcher that also doesn't snapshot.
- **Deletion test passes.** Removing `flow-update-dispatcher.ts` +
  `flow-update-sender.ts` + `tauri-flow-update-sender.ts` re-inlines
  five named operations into one anonymous debounced async callback
  with three direct store reads, a dynamic import, and a stringly-typed
  IPC call. ~130 LOC of structure reappears with no name.

**Negative**

- **Constructor takes five arguments.** Long parameter list, but each
  arg names a distinct seam. An options-bag form (`new Dispatcher({...})`)
  was considered and rejected — positional args make the dependency
  set visible at every construction site, and there are only two
  (production hook, tests).
- **`NodeAdapterRegistry` type is wider than what the production
  `NODE_REGISTRY` is.** Production registry has many other fields
  (`Component`, `defaults`, etc); the dispatcher only needs `adapter`.
  The narrower type accepts the wider production value via TypeScript
  structural typing, but it does mean the test-stub type is less
  strict than the production type. Acceptable; the dispatcher really
  doesn't need the other fields.

**Neutral**

- **Hook signature unchanged.** `useFlowUpdateDispatcher(session)` is
  still the call from
  [`routes/flow/$flowId.tsx`](../../apps/web/src/routes/flow/$flowId.tsx).
  The hook's internals were rewritten; no migration at call sites.
- **`TauriFlowUpdateSender` is a thin pass-through.** It sends the
  `FlowDispatch` over IPC and marks a `RESYNC_PREFIX` error as `resync`.
- **Cost of one settings change (D7).** 232 B cross per dispatch at any
  flow size (the whole flow was 10 KB at 50 nodes, 215 KB at 1000), and
  core applies it in about 2 µs at 50 to 1000 nodes. The editor still
  walks the node and edge list by object identity to find the change,
  and the desktop host still reconciles MQTT and MIDI subscriptions over
  the whole flow per update.
- **A sync that waits for a broker can be replaced.** While a broker
  comes up, a newer `flow_update` replaces the waiting one on the
  desktop; when a delta is replaced, the next one is on a base the actor
  never saw and is answered with a resync, so that edit costs one
  snapshot.

## Glossary

New terms recorded in [`CONTEXT.md`](../../CONTEXT.md) (`FlowUpdateDispatcher`
section rewritten):

- **FlowUpdateDispatcher** — Desktop-only class that observes a
  `FlowSession`'s `FlowDocument` and ships `FlowUpdate` payloads to the
  native runtime through an injected `FlowUpdateSender`, scheduled by
  an injected `DispatchScheduler`.
- **FlowUpdateSender** — Transport interface. Implemented by
  `TauriFlowUpdateSender` (production) and `RecordingFlowUpdateSender`
  (tests).
- **DispatchScheduler** — Dispatch-timing interface. Implemented by
  `LeadingEdgeScheduler` (production: leading edge at once, 100 ms
  trailing window) and `ManualDispatchScheduler` (tests, with
  `.flush()`).
- **HostSnapshot / HostSnapshotProvider** — Live read of MQTT brokers,
  LLM providers, and Figma uniqueId. Provider function re-invoked on
  every dispatch so credential rotation takes effect on the next call.
- **NodeAdapterRegistry** — Minimal `Record<instance, { adapter? }>`
  shape the dispatcher needs from the codegen'd `NODE_REGISTRY`.
  Injected to decouple the dispatcher module from the generated
  registry's transitive imports.
- **applyHostAdapterPatches / gatherBrokers / gatherProviders /
  buildFlowUpdate** — Pure composable helpers. Each independently
  testable.

## References

- `apps/web/src/runtime/flow-update-dispatcher.ts` — class + pure
  helpers + `ManualDispatchScheduler`.
- `apps/web/src/runtime/flow-update-sender.ts` — interface + types +
  `RecordingFlowUpdateSender`.
- `apps/web/src/runtime/tauri-flow-update-sender.ts` — production
  sender (split file so tests don't pull Tauri / env).
- `apps/web/src/runtime/use-flow-update-dispatcher.ts` — production
  React adapter wiring.
- `apps/web/src/runtime/flow-update-dispatcher.test.ts` —
  17 cases.
- [ADR-0025](0025-per-capability-service-traits.md) — sender / scheduler
  patterns mirror the Rust-side capability-trait + recording-test
  discipline; `HostSnapshotProvider` mirrors the live-registry
  decision in D2.
- [ADR-0003 D6](0003-flow-session-seam.md) — committed this follow-up
  ADR.
- [ADR-0004](0004-react-flow-bridge.md) — same class+thin-hook +
  `useState` lazy init + `useEffect` cleanup pattern.
- `CONTEXT.md` § FlowUpdateDispatcher (rewritten).
