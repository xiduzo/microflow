# Desktop IPC: one frame, one message

On desktop the runtime lives on the actor thread (`apps/web/src-tauri/src/runtime/host.rs`)
and the canvas lives in the webview. Every value a node emits has to cross that boundary.
This document records what crosses it, when, in what order, and what a change must
preserve.

## One turn

An `ActorMsg` maps to one `FlowRuntime` entry point, which returns one `Effects`
(`Actor::handle_message`). `Actor::apply` hands it straight to `Effects::apply`
(`crates/microflow-core/src/runtime/context.rs`), which drives the `EffectsSink` hooks in
the canonical ADR-0008/0009 order:

| step | hook | desktop primitive | leaves |
| --- | --- | --- | --- |
| 1 | `write_bytes` | `serialport::write_all` | in the turn |
| 2 | `cancel_wakeup` | `AbortHandle::abort` | in the turn |
| 3 | `arm_wakeup` | Tokio `sleep` task sending `ActorMsg::Wake` | in the turn |
| 4 | `perform_cloud` | `MidiManager::send`, an `audio-request` / `llm-request` message, else `CloudPerformer` | in the turn |
| 5 | `dispatch_events` | `EventBatch::offer` | now, or with the frame's batch |
| 6 | `report_diagnostic` | one `node-diagnostic` message per diagnostic | in the turn |

Steps 1–4 and 6 are done before the turn returns: what the board, the timers and the
brokers see does not depend on the webview. Step 5 is display. The webview's stores keep
the latest value per key and paint once per animation frame, so component events are the
one effect that can wait for the frame.

## The frame batch

`EventBatch` (`apps/web/src-tauri/src/runtime/event_batch.rs`) sits between
`dispatch_events` and the `component-events` message. It sends at most one message per
`FLUSH_INTERVAL` (16 ms, one frame at 60 Hz):

- A turn that arrives 16 ms or more after the last message is sent at once, as its own
  message. A flow slower than the frame rate — one sensor at 50 Hz, a button — is not
  delayed at all.
- A turn that arrives sooner is held. Every held turn's events are appended to one buffer
  in the order `dispatch_events` received them, and the buffer goes out as a single
  message when the interval ends.
- A buffer that reaches `MAX_BUFFERED_EVENTS` (1024) goes out immediately. The turn that
  crosses the bound is not split. A runaway flow costs bounded memory, and one message
  stays near 100 kB of JSON.

Nothing is dropped, merged or reordered: the concatenation of the messages is exactly the
sequence of events the turns produced. The dev log and the wire animation see every
event.

16 ms is the frame. A shorter interval sends messages no frame shows; a longer one is a
frame of lag a person can see on a value that follows a knob. An event waits 16 ms at
most, and only while the flow is producing turns faster than the frame rate.

### The flush

The batch holds no timer and reads no clock; the actor does both.

- **Timer.** When the first turn of a batch is held, the actor arms one Tokio `sleep`
  task for the rest of the interval (`Actor::arm_flush_timer`). It posts
  `ActorMsg::FlushEvents` to the actor's own channel, the same way a wakeup posts
  `ActorMsg::Wake`, so it wakes an actor blocked in `blocking_recv` and takes its turn in
  the queue with the board's bytes and the wakes. An empty batch has no timer: an idle
  runtime arms nothing. `FlushEvents` names the batch it was armed for; a timer whose
  batch already went out sends nothing.
- **Deadline check.** Under a backlog the `FlushEvents` message waits behind the queue.
  `Actor::run` also compares the clock with the batch's deadline after every message, so
  a busy actor sends on time.
- **Edges.** The held events go out at once, without waiting for the interval, when the
  flow is updated or emptied (`FlowUpdate`, before its reply), the board connects or
  disconnects, a session ends on a read or write failure, the runtime restarts, the actor
  shuts down or its channel closes (`ActorMsg::ends_event_batch`, `Actor::run`).
- **Other webview events.** `node-diagnostic`, `audio-request`, `llm-request` and
  `runtime-crashed` are sent through `Actor::emit_in_order`, which sends the held
  component events first. The webview therefore receives every event of the actor's in
  the order the turns produced them, whatever was held.

## Transport: one channel

The actor does not use Tauri's global events. On start, `DesktopRuntimeHost` creates a
`Channel` and passes it to the `runtime_events_attach` command
(`subscribeOverChannel`, `apps/web/src/runtime/desktop-runtime-host.ts`).
`WebviewEvents` (`apps/web/src-tauri/src/runtime/webview_events.rs`) holds it and is the
actor's `HostEvents`: every actor event goes over that one channel as
`{ event, payload }`.

- **One channel for every event.** Tauri evaluates a message under 8192 bytes of JSON
  directly in the webview, and hands a larger one over by a fetch the webview makes
  (`tauri::ipc::channel`, `MAX_JSON_DIRECT_EXECUTE_THRESHOLD`). A large batch therefore
  completes after a small message sent later. The webview `Channel` re-orders by message
  index, so delivery order is send order, but only within one channel. An actor event on
  a second transport could overtake a large batch.
- **Lifetime.** A new attach replaces the channel before it (a hot reload's new host). A
  detach names its channel id, so a retired host's late detach leaves its successor
  attached. A document load in the webview (a reload) drops the channel
  (`WebviewEvents::page_gone`, from `on_page_load`). With no channel, the actor's events
  are dropped. A send to a closed webview is an error that is logged, never a panic.
- **Unsubscribe.** The web adapter stops passing messages to the host at once, before
  the detach reaches Rust.

### Why a channel

Tauri's `emit` (tauri 2.11 `Manager::emit` → `Listeners::emit_js` →
`event::emit_js_script`) evaluates the payload as a JavaScript object literal inside a
dispatch function, in every webview with a listener. A channel message under 8 kB is a
top-level `runCallback(id, { message, index })` script. A larger one is parsed by
`response.json()` (`scripts/ipc-protocol.js`).

Rust-side cost per batch, serialize and script assembly, the platform `eval` excluded
(both paths are dominated by `serde_json`):

| events (JSON bytes) | `emit` | channel |
| --- | --- | --- |
| 5 (475 B) | 0.9 µs | 1.0 µs |
| 80 (7.6 kB) | 10.5 µs | 9.6 µs |
| 1024 (98 kB) | 111 µs | 108 µs |

Webview-side cost per batch in JavaScriptCore (Bun 1.4, the engine WKWebView uses on
macOS): the script's parse and evaluation and the dispatch to the handler. The fetch path
row is `JSON.parse` alone. The `ipc://` round trip is not in it.

| events (JSON bytes) | `emit` eval | channel eval (< 8 kB) | channel fetch (≥ 8 kB) |
| --- | --- | --- | --- |
| 1 (94 B) | 8.1 µs | 4.6 µs | — |
| 5 (498 B) | 16.9 µs | 9.3 µs | — |
| 20 (2 kB) | 38.5 µs | 27.0 µs | — |
| 256 (27 kB) | 433 µs | — | 37 µs |
| 1024 (109 kB) | 1.78 ms | — | 0.15 ms |

At 64 full batches a second (a runaway flow) the `emit` path parses for about 115 ms of
every second on the webview's main thread. The channel path parses for about 10 ms, plus
64 `ipc://` round trips. The small-batch gain depends on how the script is evaluated:
under a `new Function` harness both eval paths cost the same.


## Wire contract

Each channel message is `{ event, payload }` (`RuntimeEventMessage`):

| `event` | `payload` | sent |
| --- | --- | --- |
| `component-events` | `ComponentEvent[]` | at most once per 16 ms while turns produce events; early on a full batch or an edge |
| `node-diagnostic` | `NodeDiagnostic` | once per diagnostic |
| `audio-request`, `llm-request` | `CloudRequest` | once per request |
| `runtime-crashed` | `RuntimeCrash` | once per panic |

`ComponentEvent` and `NodeDiagnostic` are the ts-rs-generated types
(`crates/microflow-core/src/runtime/value.rs`, `context.rs`); see
[07-generated-wire-types.md](07-generated-wire-types.md).

The array holds the events of one or more whole turns, in emission order — the order the
runtime folded them into `Effects::component_events`, turn after turn — and the webview
must apply it in that order (`DesktopRuntimeHost` loops `ingest` over it). Array index
carries meaning; `ComponentEvent::sequence` is the runtime's own stamp and is not a
substitute for position. A message boundary carries none: it is not a turn boundary.

An empty turn sends nothing: `Effects::apply` guards on
`!self.component_events.is_empty()` before calling the hook, so an idle turn costs zero
IPC and arms no timer.

## The batch hook

`EffectsSink::dispatch_events` is a defaulted trait method whose default loops
`dispatch_event`. A host pays the per-event hook unless it overrides. The desktop sink
overrides it and routes its own `dispatch_event` through it with a one-element slice, so
`component-events` is the only shape the webview sees from this host. The browser host
takes the default: its UI hop is a store write in the same process, where batching buys
nothing.

`context::apply_tests` asserts both paths observe the same events in the same order
(`batched_dispatch_delivers_the_same_events_in_the_same_order`), that a turn is one
`dispatch_events` call, and that an eventless turn reaches neither hook
(`apply_skips_dispatch_when_no_component_events`). The canonical-order scenario runs in
the same module and is mirrored in TypeScript at
`apps/web/src/lib/firmata/__tests__/effects-sink.test.ts`.

## Measured

`component-events` messages per second; a message per turn is the cost without the batch.

| load | a message per turn | batched |
| --- | --- | --- |
| 50 one-event turns/s (simulated clock) | 50 | 50 |
| 300 turns/s (simulated clock) | 300 | 64 |
| 1000 turns/s (simulated clock) | 1000 | 64 |
| 300 turns/s through the actor thread, channel and Tokio timers | 300 | 55 |
| Arduino Nano: 60 Hz Oscillator on the LED + a floating `A0` Sensor | 109 | 56 |

On the Nano the batched session carried the same 170 events a second. A pin-state query
took 3.9 ms (median) to answer either way: the serial path is not touched. A Sensor
reading reached its message 0.06 ms (median) after the read with a message per turn, and
9.2 ms (median), 18.8 ms (p99) after it batched, under that load.

The simulated rows are `event_batch::tests::a_300_turn_per_second_load_is_at_most_one_message_per_interval`.
The actor row is `ipc_messages_per_second_under_a_300_turn_per_second_load` (`#[ignore]`d,
one second of wall clock; run it by name with `--ignored --nocapture`). The Nano row is
`hardware_smoke::batching_cuts_the_messages_and_leaves_the_wire_alone`
(`bun run smoke:hardware`).

## MIDI listener cache

Inbound MIDI (CC sweeps, aftertouch) arrives at up to ~1 kHz, and each message fans out
to every `Midi` in-node whose device filter matches. The listener list is derived state:
it changes only when the flow changes.

The actor holds it as `midi_listeners: Rc<[MidiListener]>` (`host.rs:187`).
`ActorMsg::MidiMessage` reads it through an `Rc::clone` (`host.rs:339`) — the clone is a
refcount bump, and it lets the fan-out hold the list while each `deliver_message` turn
mutates the actor.

Invalidation has exactly one site: `ActorMsg::FlowUpdate` (`host.rs:315`) rebuilds the
cache from `FlowRuntime::collect_midi_listeners` and passes the same list to
`MidiManager::reconcile` (`host.rs:316`), so the open `midir` input connections and the
routing table are always derived from one list. `ActorMsg::Connect` re-applies
`last_flow` to a fresh runtime (`host.rs:296-299`); the component set is unchanged, so
the cache stays correct without a rebuild.

## Invariants

- At most one `component-events` message per `FLUSH_INTERVAL` while the flow runs; a
  full batch or an edge may add one. Emitting per turn or per event puts the IPC hop back
  on the emission hot path.
- The concatenated arrays are the apply order. Anything that reorders, dedupes, or
  coalesces events inside or across batches changes runtime semantics, not just
  transport. Collapsing to the latest value is the webview stores' job, after the dev
  log and the wire animation have seen every event.
- Only component events are held. Serial writes, timer arm/cancel and cloud requests
  leave in the turn that produced them.
- Every other webview event the actor sends goes through `Actor::emit_in_order`. A send
  that bypasses it can overtake held component events.
- Every actor event goes over the one attached channel. A second transport for any of
  them (a global `emit`, a second channel) can overtake a large batch that is still being
  fetched.
- Held events never outlive a run of flow turns: each edge in
  `ActorMsg::ends_event_batch` flushes. A new message that stops or replaces the flow,
  the board or the runtime belongs in that list.
- The flush timer exists only while events are held. A timer that re-arms itself is a
  poll.
- `Effects::apply` owns the sequence (ADR-0008). Transport changes belong in the sink
  hooks; the order stays in `context.rs`.
- A new `Effects` field adds a required `EffectsSink` hook. `dispatch_events` is defaulted
  *because* `dispatch_event` already covers it — a genuinely new field must not be
  defaulted, or it lands silently unhandled.
- The MIDI cache is only as correct as its single invalidation site. Any new path that can
  change the component set must rebuild it next to `MidiManager::reconcile`, not instead
  of it.
