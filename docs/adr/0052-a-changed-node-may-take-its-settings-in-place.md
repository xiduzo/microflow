# ADR-0052 — A changed node may take its settings in place

- **Status:** accepted (2026-12-09)
- **Date:** 2026-12-09
- **Deciders:** sander
- **Extends:** [ADR-0033](0033-one-node-config-resolution.md), [ADR-0043](0043-timed-nodes-share-one-bound-live-and-on-the-board.md)

> **Decision:** when a flow update changes a Node's `data`, the runtime first
> offers the change to the running component: `Component::reconfigure(data)`.
> A component that answers `true` now runs on the new `data` and keeps what it
> holds. The default answer is `false`, and then the component is destroyed and
> built fresh from `data`, starting from nothing. Oscillator, Smooth and
> Counter take a change in place. Every other node is built again.

## Context

A flow sync carries the nodes that changed (a delta) or the whole flow (a
snapshot, [ADR-0005 D7](0005-flow-update-dispatcher.md#flow-sync-snapshot-then-deltas)).
The runtime compares each node it receives with the one it holds, by id and
`data`: an unchanged node stays, a changed one is replaced. Replacing is right
for a node whose settings decide what it is wired to (a pin, a broker, a
topic), and it is the only safe default. For a node that holds a running
state it costs the user that state on every edit: an Oscillator whose
amplitude is dragged starts its wave again at each step of the drag, a Counter
that is renamed counts from 0 again, a Smooth whose factor is tuned forgets
the signal it was following.

## Decision

**D1 — One optional method, default "build me again".**
`Component::reconfigure(&mut self, data: &serde_json::Value) -> bool`
(`runtime/component.rs`) defaults to `false`. A component that overrides it
reads `data` through `config::resolve`, the one resolution step
([ADR-0033](0033-one-node-config-resolution.md)), and answers `false` for a
`data` it cannot read — so an unreadable config takes the build path and is
reported exactly as on a build.

**D2 — A flow sync asks before it replaces.** For a node whose `data`
changed and whose component is of the same type (`component_type()` equals the
node's instance name), `FlowRuntime::sync_flow` calls `reconfigure`. A delta
and a snapshot take this one path. On `true` the
component stays: it is not destroyed, not initialized and not started again
(`on_start` does not run), its pending wakeups stay armed, and the runtime
records the new `data` as the node's. On `false`, or for a node whose type
changed under its id, the component is removed and built again, as every
changed node is by default.

**D3 — What each node keeps.**

- **Oscillator:** a changed waveform, period, amplitude, phase or shift is
  taken in place. The node keeps running or stays stopped and keeps counting
  time from its start, so the wave continues instead of starting over. A
  changed `autoStart` is not taken in place: whether the node runs from the
  start is decided by starting it.
- **Smooth:** a changed `attenuation` or `windowSize` is taken in place. The
  running value and the window stay; a smaller window keeps its newest
  samples. A changed `type` is not taken in place: the two types hold
  different state.
- **Counter:** it has no setting that changes what it does, so any change to
  its `data` keeps the count.
- **Delay** is built again and starts empty
  ([ADR-0043](0043-timed-nodes-share-one-bound-live-and-on-the-board.md) D3).

**D4 — A node that took a change in place counts as changed.** A paused loop
is released when one of its nodes' `data` changed, in place or not: the
node's behaviour may have changed.

## Considered options

- **Rebuild every changed node.** One rule, and no state survives an edit.
- **Reconfigure every node in place.** Each node would have to say what of its
  state is still valid under any change of settings; for a hardware node that
  includes the board's pin modes and reporting. Opt-in keeps that question
  with the nodes for which the answer is short.
- **Carry state from the old component to the new one in the runtime.** The
  runtime would need to know each node's state. The node knows it.

## Consequences

- Editing an Oscillator, a Smooth or a Counter while the flow runs does not
  restart it.
- A node that takes a change in place is not started: a setting that only
  takes effect at the start has to answer `false`, as the Oscillator's
  `autoStart` does.
- The generated sketch is not affected: a sketch is built from the settings it
  is exported with.

## What this does NOT decide

- Which other nodes should keep state across an edit. A node opts in when it
  is written or changed.
- Whether a hardware node can change a pin without being built again. It
  cannot: it answers `false`.

## References

- `crates/microflow-core/src/runtime/component.rs` — `Component::reconfigure`.
- `crates/microflow-core/src/runtime/mod.rs` — `FlowRuntime::sync_flow` → `apply_change`, step 1.
- `crates/microflow-core/src/nodes/oscillator/runtime.rs`, `smooth/runtime.rs`, `counter/runtime.rs` — the three nodes.
- `crates/microflow-core/src/runtime/mod.rs` tests — `an_oscillator_whose_wave_changes_keeps_running_from_its_start` and its neighbours.
