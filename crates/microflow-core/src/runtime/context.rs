//! The per-dispatch capability context and the side-effect record the host
//! applies after each turn.
//!
//! The runtime is sans-IO: a node never touches the serial port, a clock, or a
//! timer. Instead, during one `dispatch`/`on_pin_change`/`wake` it is handed a
//! [`RuntimeContext`] exposing a board writer (encodes bytes into a buffer), the
//! host clock (`now_ms`), and a wakeup scheduler (records requests). When the
//! turn drains, the runtime folds everything into one [`Effects`] the host
//! executes: write the bytes, dispatch the events to the UI, arm/cancel timers.

use crate::runtime::board::{BoardWriter, I2cBus};
use crate::runtime::value::ComponentEvent;
use serde::Serialize;
use std::sync::Arc;
use ts_rs::TS;

/// Opaque handle to a scheduled wakeup, so the host can cancel a specific timer.
pub type WakeupId = u64;

/// A future self-callback a timer node asked for. The host arms a timer for
/// `delay_ms`; when it fires it calls `FlowRuntime::wake(node_id, method)`.
///
/// `due_ms` is the same moment on the engine clock (the clock the host sets
/// with `set_now`), to the fraction of a millisecond: `delay_ms` is the wait
/// to it from the turn's `now`, rounded up to a whole one. A host whose
/// timers are finer than a millisecond arms for `due_ms`.
#[derive(Debug, Clone, PartialEq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, rename_all = "camelCase")]
pub struct Wakeup {
    // `u64` maps to `bigint` in ts-rs, but these cross the wire as JSON and
    // `JSON.parse` yields a plain `number` on both hosts — so `number` is the
    // honest TS type. Same for `Effects::cancellations` below.
    #[ts(type = "number")]
    pub id: WakeupId,
    pub node_id: String,
    pub method: String,
    #[ts(type = "number")]
    pub delay_ms: u64,
    pub due_ms: f64,
}

/// An outbound cloud call a node asked the host to perform (ADR-0009): the
/// sans-IO replacement for the old in-component `tokio::spawn`. A cloud node's
/// `dispatch` records one of these via [`RuntimeContext::request_cloud`] instead
/// of touching the network; the host's [`EffectsSink::perform_cloud`] performs
/// it, and any result re-enters through `FlowRuntime::inject_event` on `source`.
/// `source` (the node id) is the correlation key for that re-entry.
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, rename_all = "camelCase")]
pub struct CloudRequest {
    /// The node that issued the request; results re-enter via `inject_event`
    /// targeting this id.
    pub source: Arc<str>,
    #[serde(flatten)]
    pub kind: CloudRequestKind,
}

/// What kind of cloud I/O a [`CloudRequest`] is. Carries only plain data (no
/// service handles, no Tokio) so a cloud node stays fully sans-IO and unit-
/// testable by asserting the emitted request. The host maps each variant onto
/// its platform transport (desktop `rumqttc`/`reqwest`; browser WSS/`fetch`).
// `rename_all_fields` must sit on the serde attribute as well as the ts-rs one:
// on an enum `rename_all` only renames the variant tags, so without it the
// fields inside a variant reach JS as `broker_id` while the generated type
// promises `brokerId` (see `wire_tests`).
#[derive(Debug, Clone, Serialize, TS)]
#[serde(tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
#[ts(export, tag = "kind", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum CloudRequestKind {
    /// Fire-and-forget MQTT publish (the MQTT publish node and Figma's set-back).
    /// Nothing re-enters the runtime.
    MqttPublish {
        broker_id: String,
        topic: String,
        payload: Vec<u8>,
        retain: bool,
    },
    /// LLM text generation. The result re-enters on the node's `value` / `done`
    /// / `error` / `thinking` handles via `inject_event`.
    LlmGenerate {
        provider_id: String,
        model: String,
        system: Option<String>,
        prompt: String,
    },
    /// Fire-and-forget raw MIDI message (the `MidiOut` node) to every host MIDI
    /// output whose port name contains `device_name` ("" = all). Nothing
    /// re-enters the runtime.
    MidiSend { device_name: String, bytes: Vec<u8> },
    /// Play the `Music` node's audio file on the host's speakers, restarting it
    /// if it is already playing. The file itself is deliberately absent: the
    /// host resolves the node's `data.src` (a data URL, often megabytes) from
    /// the flow it already holds, keyed by `CloudRequest::source`. When the
    /// track ends the host dispatches `stop` on the node, so `value` falls to
    /// false without a second re-entry seam.
    AudioPlay {
        /// Which record to play: an index into the node's `data.tracks`.
        track: u32,
        /// 0.0-1.0, already clamped by the node.
        volume: f32,
        r#loop: bool,
    },
    /// Stop the `Music` node's playback (`CloudRequest::source` names it).
    AudioStop,
}

/// Severity of a [`NodeDiagnostic`], mapped 1:1 onto the UI's existing per-node
/// `error` (red) / `warning` (amber) badge on `NodeContainer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, rename_all = "camelCase")]
pub enum DiagnosticLevel {
    Warning,
    Error,
}

/// Who raised a [`NodeDiagnostic`]. A node shows the most severe diagnostic of
/// either origin, and each origin raises and clears only its own — so the
/// runtime clearing a rejected input can never wipe an I2C NACK the node
/// reported, and vice versa.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, rename_all = "camelCase")]
pub enum DiagnosticOrigin {
    /// The node reported it about itself ([`RuntimeContext::report_diagnostic`]).
    Node,
    /// The runtime observed it: the node failed to build or start, rejected an
    /// input, or was paused by the turn budget.
    Runtime,
}

/// A runtime health signal about one node — surfaced on the node in the UI (not
/// routed across edges like a [`ComponentEvent`]). A hardware node uses this to
/// report a fault it can only see at runtime, e.g. an I2C device whose reads
/// never ACK ("too few bytes"); the runtime uses it for faults the node cannot
/// see itself. `message: None` clears that origin's diagnostic on the node
/// (recovery). Raised only on a state *transition* so a per-poll failure
/// doesn't spam the channel.
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, rename_all = "camelCase")]
pub struct NodeDiagnostic {
    /// The node the diagnostic is about (and displayed on).
    pub node: String,
    pub level: DiagnosticLevel,
    /// The message to show; `None` clears this origin's diagnostic on the node.
    pub message: Option<String>,
    /// Who raised it; a clear only clears the same origin.
    pub origin: DiagnosticOrigin,
}

/// Everything the host must do after one runtime turn. Bytes go to the serial
/// port, events to the UI stores, wakeups to host timers, cancellations clear
/// timers that are no longer wanted, cloud requests go to the network, node
/// diagnostics go to the node's badge in the UI.
#[derive(Debug, Default, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, rename_all = "camelCase")]
pub struct Effects {
    pub outbound_bytes: Vec<u8>,
    pub component_events: Vec<ComponentEvent>,
    pub wakeups: Vec<Wakeup>,
    #[ts(type = "Array<number>")]
    pub cancellations: Vec<WakeupId>,
    pub cloud_requests: Vec<CloudRequest>,
    pub node_diagnostics: Vec<NodeDiagnostic>,
}

/// The per-field hook surface a **Runtime Host** implements to apply one turn's
/// [`Effects`]. [`Effects::apply`] drives these hooks in the canonical order, so
/// the ordering *policy* lives here (core), once — not re-implemented across the
/// two hosts in two languages, where it already drifted (ADR-0008). The platform
/// *primitives* behind each hook stay genuinely per-host (Tokio `abort_handle`
/// vs `clearTimeout`); only the order is shared.
///
/// Adding a field to [`Effects`] adds a hook here — a compile error in every
/// sink until handled, never a silently-dropped field. (ADR-0009's
/// `perform_cloud` will land as exactly such a hook.)
pub trait EffectsSink {
    /// Write the turn's outbound serial bytes to the wire. Called at most once
    /// per turn, and only when there are bytes ([`Effects::apply`] guards empty).
    fn write_bytes(&mut self, bytes: &[u8]);
    /// Cancel a previously-armed host timer by id — a wakeup no longer wanted.
    fn cancel_wakeup(&mut self, id: WakeupId);
    /// Arm a host timer that calls `FlowRuntime::wake(node_id, method)` after
    /// `wakeup.delay_ms`.
    fn arm_wakeup(&mut self, wakeup: &Wakeup);
    /// Perform an outbound cloud call (ADR-0009); any result re-enters via
    /// `FlowRuntime::inject_event`. Sequenced before `dispatch_event` so a
    /// request issued this turn is launched before the turn's UI events leave.
    fn perform_cloud(&mut self, request: &CloudRequest);
    /// Deliver a component event to the UI (desktop Tauri `emit`, browser store
    /// ingest). These leave the runtime and do not feed back this turn.
    fn dispatch_event(&mut self, event: &ComponentEvent);
    /// Deliver the turn's component events to the UI as one batch, in emission
    /// order. The default loops [`dispatch_event`](Self::dispatch_event); a host
    /// whose per-event UI hop is expensive (desktop: one Tauri IPC message plus a
    /// webview `JSON.parse` each) overrides this to make one hop per turn, or one
    /// for several turns' events in order. Called
    /// only when there is at least one event ([`Effects::apply`] guards empty).
    fn dispatch_events(&mut self, events: &[ComponentEvent]) {
        for event in events {
            self.dispatch_event(event);
        }
    }
    /// Surface a node's runtime health on its UI badge (desktop Tauri `emit`,
    /// browser store write). `message: None` clears the node's diagnostic.
    fn report_diagnostic(&mut self, diagnostic: &NodeDiagnostic);
}

impl Effects {
    /// True when the turn produced nothing for the host to do.
    ///
    /// The overwhelmingly common turn: a Firmata analog report arrives whose pin
    /// value has not moved, so nothing is emitted, written, armed, or cancelled.
    /// Hosts that have to marshal `Effects` across a language boundary (the wasm
    /// shim serialises to JSON, the browser parses it back) check this first and
    /// skip the whole round trip — the boundary cost, not the engine, dominates
    /// there.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.outbound_bytes.is_empty()
            && self.component_events.is_empty()
            && self.wakeups.is_empty()
            && self.cancellations.is_empty()
            && self.cloud_requests.is_empty()
            && self.node_diagnostics.is_empty()
    }

    /// Apply this turn's effects to `sink` in the **canonical order** (ADR-0008,
    /// extended by ADR-0009): `outbound_bytes → cancellations → wakeups →
    /// cloud_requests → component_events → node_diagnostics`.
    ///
    /// - Bytes first: lowest wire latency for the turn's hardware writes.
    /// - Cancel before arm: a cancel + re-arm of the same logical timer in one
    ///   turn must clear the old timer before the new one is set — the safe
    ///   default (and the browser host's pre-existing order).
    /// - Cloud requests launched before UI events leave, so an outbound call
    ///   issued this turn is in flight before the turn's events exit the runtime.
    /// - UI events last: they exit the runtime and never feed back this turn.
    ///   The whole turn's events go out in one [`EffectsSink::dispatch_events`]
    ///   call, in emission order, so a host can make a single UI hop per turn.
    ///
    /// The desktop host calls this directly; the browser reactor cannot (it is
    /// TypeScript) and mirrors the same order + hook shape, held to it by a
    /// shared conformance test.
    pub fn apply<S: EffectsSink + ?Sized>(&self, sink: &mut S) {
        if !self.outbound_bytes.is_empty() {
            sink.write_bytes(&self.outbound_bytes);
        }
        for &id in &self.cancellations {
            sink.cancel_wakeup(id);
        }
        for wakeup in &self.wakeups {
            sink.arm_wakeup(wakeup);
        }
        for request in &self.cloud_requests {
            sink.perform_cloud(request);
        }
        if !self.component_events.is_empty() {
            sink.dispatch_events(&self.component_events);
        }
        for diagnostic in &self.node_diagnostics {
            sink.report_diagnostic(diagnostic);
        }
    }
}

/// One timer request a node made during dispatch, about the wakeup of one of
/// its own methods.
#[derive(Debug)]
pub(super) enum TimerRequest {
    /// Arm a future wake, in place of any pending one: `delay_ms` from the
    /// turn's `now`, which is `due_ms` on the engine clock.
    Schedule { node_id: String, method: String, delay_ms: u64, due_ms: f64 },
    /// Cancel any pending wake.
    Cancel { node_id: String, method: String },
}

/// Per-turn collector of scheduling requests made by nodes during dispatch.
/// The `FlowRuntime` resolves these into concrete [`Wakeup`] ids / cancellations
/// against its outstanding-wakeup table once the turn drains.
#[derive(Debug, Default)]
pub struct ScheduleRequests {
    /// The timer requests, in the order the nodes made them: a schedule
    /// followed by a cancel of the same timer leaves nothing armed, the other
    /// way round leaves one.
    pub(super) timers: Vec<TimerRequest>,
    /// `(node_id, kind)` — outbound cloud calls a node asked the host to perform
    /// this turn (ADR-0009). Resolved into [`Effects::cloud_requests`] when the
    /// turn drains.
    pub cloud_requests: Vec<(String, CloudRequestKind)>,
    /// Runtime health signals nodes raised about themselves this turn. Resolved
    /// into [`Effects::node_diagnostics`] when the turn drains.
    pub diagnostics: Vec<NodeDiagnostic>,
}

/// When the tick after the one nearest to `now_ms` is due, on the engine
/// clock, for a timer ticking every `period_ms` from `origin_ms`
/// ([`RuntimeContext::schedule_periodic`]): between half a period and a period
/// and a half after `now_ms`.
#[allow(clippy::cast_precision_loss)]
pub(super) fn periodic_due_ms(origin_ms: f64, now_ms: f64, period_ms: u64) -> f64 {
    let period = period_ms.max(1) as f64;
    let elapsed = (now_ms - origin_ms).max(0.0);
    let this_tick = (elapsed / period).round();
    origin_ms + (this_tick + 1.0) * period
}

/// The wait from `now_ms` to `due_ms` as a whole number of milliseconds:
/// rounded up, so the wakeup is never ahead of its moment.
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
pub(super) fn delay_to_ms(due_ms: f64, now_ms: f64) -> u64 {
    (due_ms - now_ms).ceil().max(1.0) as u64
}

/// The wait, from `now_ms`, for [`periodic_due_ms`].
#[cfg(test)]
pub(super) fn periodic_delay_ms(origin_ms: f64, now_ms: f64, period_ms: u64) -> u64 {
    delay_to_ms(periodic_due_ms(origin_ms, now_ms, period_ms), now_ms)
}

/// Capabilities handed to a component for the duration of one dispatch call:
/// the sans-IO board writer, the host clock, and the wakeup scheduler. The node
/// id is implicit, so `schedule_wakeup` / `cancel_wakeup` target the caller.
pub struct RuntimeContext<'a> {
    board: &'a mut dyn BoardWriter,
    now_ms: f64,
    node_id: &'a str,
    requests: &'a mut ScheduleRequests,
}

impl<'a> RuntimeContext<'a> {
    pub fn new(
        board: &'a mut dyn BoardWriter,
        now_ms: f64,
        node_id: &'a str,
        requests: &'a mut ScheduleRequests,
    ) -> Self {
        Self { board, now_ms, node_id, requests }
    }

    /// The sans-IO board writer. Calls encode Firmata bytes into the turn's
    /// outbound buffer; nothing crosses the wire until the host applies `Effects`.
    pub fn board(&mut self) -> &mut dyn BoardWriter {
        self.board
    }

    /// The I2C subset of the board writer — a narrower handle than
    /// [`board`](Self::board) for I2C device drivers, exposing only the six bus
    /// operations ([`I2cBus`]). Upcast from the same underlying writer, so encoded
    /// bytes still land in this turn's outbound buffer.
    pub fn i2c(&mut self) -> &mut dyn I2cBus {
        self.board
    }

    /// Host-supplied monotonic clock in milliseconds.
    #[must_use]
    pub fn now_ms(&self) -> f64 {
        self.now_ms
    }

    /// Ask the host to call back `dispatch_internal(method, …)` on this node
    /// after `delay_ms`. Replaces `std::thread::sleep` for timer nodes. A node
    /// has one wakeup per method: scheduling it again replaces the pending one.
    #[allow(clippy::cast_precision_loss)]
    pub fn schedule_wakeup(&mut self, method: &str, delay_ms: u64) {
        self.requests.timers.push(TimerRequest::Schedule {
            node_id: self.node_id.to_string(),
            method: method.to_string(),
            delay_ms,
            due_ms: self.now_ms + delay_ms as f64,
        });
    }

    /// Ask for the next wakeup of a timer that ticks every `period_ms`, counted
    /// from `origin_ms` on the engine clock: tick `k` is due at
    /// `origin_ms + k * period_ms`. Called at the start (the first tick is one
    /// period away) and again from each tick.
    ///
    /// A wakeup arrives a little after the tick it was asked for, never on it.
    /// The call it arrives in is taken to be the tick nearest to now, and the
    /// wakeup asked for is the remainder up to the tick after that one — so a
    /// late tick shortens the wait for the next instead of pushing every later
    /// tick back, and the cadence does not drift. A wakeup that arrives more
    /// than half a period late has missed ticks: they are skipped, not sent in
    /// a burst, and the timer is back on its ticks with the next one.
    pub fn schedule_periodic(&mut self, method: &str, origin_ms: f64, period_ms: u64) {
        let due_ms = periodic_due_ms(origin_ms, self.now_ms, period_ms);
        self.requests.timers.push(TimerRequest::Schedule {
            node_id: self.node_id.to_string(),
            method: method.to_string(),
            delay_ms: delay_to_ms(due_ms, self.now_ms),
            due_ms,
        });
    }

    /// Cancel a pending wakeup previously scheduled for this node + method
    /// (e.g. a re-triggered delay or a stopped interval).
    pub fn cancel_wakeup(&mut self, method: &str) {
        self.requests.timers.push(TimerRequest::Cancel {
            node_id: self.node_id.to_string(),
            method: method.to_string(),
        });
    }

    /// Record an outbound cloud call for the host to perform after the turn
    /// drains (ADR-0009). The caller (a cloud node) is the implicit `source`, so
    /// any result re-enters via `FlowRuntime::inject_event` on this node. The
    /// node never touches the network — it stays sans-IO and testable.
    pub fn request_cloud(&mut self, kind: CloudRequestKind) {
        self.requests
            .cloud_requests
            .push((self.node_id.to_string(), kind));
    }

    /// Raise a runtime diagnostic on this node (shown on its UI badge). Use for a
    /// fault the node can only detect at runtime — e.g. an I2C read that never
    /// ACKs. Raise on a state *transition* only, so a per-poll failure doesn't
    /// spam. Clear with [`clear_diagnostic`](Self::clear_diagnostic) on recovery.
    pub fn report_diagnostic(&mut self, level: DiagnosticLevel, message: impl Into<String>) {
        self.requests.diagnostics.push(NodeDiagnostic {
            node: self.node_id.to_string(),
            level,
            message: Some(message.into()),
            origin: DiagnosticOrigin::Node,
        });
    }

    /// Clear any diagnostic previously shown on this node (recovery).
    pub fn clear_diagnostic(&mut self) {
        self.requests.diagnostics.push(NodeDiagnostic {
            node: self.node_id.to_string(),
            level: DiagnosticLevel::Error,
            message: None,
            origin: DiagnosticOrigin::Node,
        });
    }
}

#[cfg(test)]
mod apply_tests {
    use super::*;
    use crate::runtime::value::ComponentValue;
    use std::sync::Arc;

    /// One recorded hook invocation — enough to assert order + that nothing
    /// double-fires. The Rust side of the ADR-0008 conformance scenario; the
    /// browser mirror lives in `apps/web/src/runtime/effects-sink.test.ts`.
    #[derive(Debug, PartialEq)]
    enum Call {
        Write(usize),
        Cancel(WakeupId),
        Arm(WakeupId),
        Cloud(String),
        Event(String),
        Diagnostic(String),
    }

    #[derive(Default)]
    struct Recorder {
        calls: Vec<Call>,
    }

    impl EffectsSink for Recorder {
        fn write_bytes(&mut self, bytes: &[u8]) {
            self.calls.push(Call::Write(bytes.len()));
        }
        fn cancel_wakeup(&mut self, id: WakeupId) {
            self.calls.push(Call::Cancel(id));
        }
        fn arm_wakeup(&mut self, wakeup: &Wakeup) {
            self.calls.push(Call::Arm(wakeup.id));
        }
        fn perform_cloud(&mut self, request: &CloudRequest) {
            self.calls.push(Call::Cloud(request.source.to_string()));
        }
        fn dispatch_event(&mut self, event: &ComponentEvent) {
            self.calls.push(Call::Event(event.source_handle.to_string()));
        }
        fn report_diagnostic(&mut self, diagnostic: &NodeDiagnostic) {
            self.calls.push(Call::Diagnostic(diagnostic.node.clone()));
        }
    }

    fn event(handle: &str) -> ComponentEvent {
        ComponentEvent {
            source: Arc::from("n"),
            source_handle: Arc::from(handle),
            value: ComponentValue::Bool(true),
            edge_id: None,
            sequence: 0,
        }
    }

    #[test]
    fn apply_drives_hooks_in_canonical_order() {
        // The ADR-0008/0009 scenario: a turn that cancels one timer, re-arms
        // another, writes bytes, issues a cloud call, and emits — all five fields
        // present. The contract is the order (bytes → cancel → arm → cloud →
        // event) and that each fires exactly once.
        let effects = Effects {
            outbound_bytes: vec![0x90, 0x01, 0x00],
            component_events: vec![event("value")],
            wakeups: vec![Wakeup {
                id: 9,
                node_id: "t".to_string(),
                method: "_tick".to_string(),
                delay_ms: 100,
                due_ms: 100.0,
            }],
            cancellations: vec![7],
            cloud_requests: vec![CloudRequest {
                source: Arc::from("llm"),
                kind: CloudRequestKind::LlmGenerate {
                    provider_id: "p".to_string(),
                    model: "m".to_string(),
                    system: None,
                    prompt: "hi".to_string(),
                },
            }],
            node_diagnostics: vec![NodeDiagnostic {
                node: "i2c".to_string(),
                level: DiagnosticLevel::Error,
                message: Some("no ACK".to_string()),
                origin: DiagnosticOrigin::Node,
            }],
        };

        let mut rec = Recorder::default();
        effects.apply(&mut rec);

        assert_eq!(
            rec.calls,
            vec![
                Call::Write(3),
                Call::Cancel(7),
                Call::Arm(9),
                Call::Cloud("llm".to_string()),
                Call::Event("value".to_string()),
                Call::Diagnostic("i2c".to_string()),
            ],
            "effects must apply in the canonical order with no double-fire"
        );
    }

    /// A sink that takes the batched hook — the desktop shape (one UI hop per
    /// turn). `singles` must stay empty: overriding `dispatch_events` means the
    /// per-event hook is never reached.
    #[derive(Default)]
    struct BatchRecorder {
        batches: Vec<Vec<String>>,
        singles: Vec<String>,
    }

    impl EffectsSink for BatchRecorder {
        fn write_bytes(&mut self, _bytes: &[u8]) {}
        fn cancel_wakeup(&mut self, _id: WakeupId) {}
        fn arm_wakeup(&mut self, _wakeup: &Wakeup) {}
        fn perform_cloud(&mut self, _request: &CloudRequest) {}
        fn dispatch_event(&mut self, event: &ComponentEvent) {
            self.singles.push(event.source_handle.to_string());
        }
        fn dispatch_events(&mut self, events: &[ComponentEvent]) {
            self.batches
                .push(events.iter().map(|e| e.source_handle.to_string()).collect());
        }
        fn report_diagnostic(&mut self, _diagnostic: &NodeDiagnostic) {}
    }

    #[test]
    fn batched_dispatch_delivers_the_same_events_in_the_same_order() {
        // A host that batches must observe exactly what a host that takes the
        // default per-event hook observes: same events, same order, one turn.
        let effects = Effects {
            component_events: vec![event("a"), event("b"), event("c")],
            ..Effects::default()
        };
        let expected = vec!["a".to_string(), "b".to_string(), "c".to_string()];

        let mut per_event = Recorder::default();
        effects.apply(&mut per_event);
        assert_eq!(
            per_event.calls,
            expected.iter().cloned().map(Call::Event).collect::<Vec<_>>()
        );

        let mut batched = BatchRecorder::default();
        effects.apply(&mut batched);
        assert_eq!(batched.batches, vec![expected], "one turn is one batch, in order");
        assert!(batched.singles.is_empty(), "the batched hook replaces the per-event one");
    }

    #[test]
    fn apply_skips_dispatch_when_no_component_events() {
        // No events must not reach the sink at all — the host's UI hop (Tauri
        // `emit` / store ingest) is skipped rather than sent an empty batch.
        let effects = Effects { outbound_bytes: vec![0xF0], ..Effects::default() };

        let mut batched = BatchRecorder::default();
        effects.apply(&mut batched);

        assert!(batched.batches.is_empty(), "{:?}", batched.batches);
        assert!(batched.singles.is_empty(), "{:?}", batched.singles);
    }

    #[test]
    fn apply_skips_write_when_no_outbound_bytes() {
        // Empty outbound must not call `write_bytes` at all — the host's write
        // path (port flush / `connection.write`) is skipped on idle turns.
        let effects = Effects {
            component_events: vec![event("value")],
            ..Effects::default()
        };

        let mut rec = Recorder::default();
        effects.apply(&mut rec);

        assert_eq!(rec.calls, vec![Call::Event("value".to_string())]);
    }
}

/// The `Effects` JSON is what both hosts' TypeScript reads, typed by the ts-rs
/// bindings in `apps/web/src/lib/bindings/`. Those bindings are camelCase, so a
/// `snake_case` key on the wire is a field the webview silently reads as
/// `undefined` (it broke MQTT publish, the LLM node and MIDI device routing).
#[cfg(test)]
mod wire_tests {
    use super::*;
    use std::sync::Arc;

    fn snake_case_keys(value: &serde_json::Value, path: &str, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, child) in map {
                    let at = format!("{path}.{key}");
                    if key.contains('_') {
                        out.push(at.clone());
                    }
                    snake_case_keys(child, &at, out);
                }
            }
            serde_json::Value::Array(items) => {
                for (i, child) in items.iter().enumerate() {
                    snake_case_keys(child, &format!("{path}[{i}]"), out);
                }
            }
            _ => {}
        }
    }

    fn request(kind: CloudRequestKind) -> CloudRequest {
        CloudRequest { source: Arc::from("node-1"), kind }
    }

    #[test]
    fn effects_reach_the_webview_in_camel_case() {
        let effects = Effects {
            wakeups: vec![Wakeup { id: 1, node_id: "node-1".into(), method: "tick".into(), delay_ms: 10, due_ms: 10.0 }],
            cloud_requests: vec![
                request(CloudRequestKind::MqttPublish {
                    broker_id: "b1".into(),
                    topic: "t".into(),
                    payload: vec![1],
                    retain: false,
                }),
                request(CloudRequestKind::LlmGenerate {
                    provider_id: "p1".into(),
                    model: "m".into(),
                    system: None,
                    prompt: "hi".into(),
                }),
                request(CloudRequestKind::MidiSend { device_name: "d".into(), bytes: vec![144] }),
                request(CloudRequestKind::AudioPlay { track: 0, volume: 1.0, r#loop: false }),
                request(CloudRequestKind::AudioStop),
            ],
            node_diagnostics: vec![NodeDiagnostic {
                node: "node-1".into(),
                level: DiagnosticLevel::Warning,
                message: None,
                origin: DiagnosticOrigin::Runtime,
            }],
            ..Effects::default()
        };
        let json = serde_json::to_value(&effects).expect("Effects serializes");

        let mut snake = Vec::new();
        snake_case_keys(&json, "effects", &mut snake);
        assert!(snake.is_empty(), "snake_case keys on the Effects wire (the TS bindings read camelCase): {snake:?}");

        let requests = json["cloudRequests"].as_array().expect("cloudRequests is an array");
        assert_eq!(requests[0]["brokerId"], "b1");
        assert_eq!(requests[1]["providerId"], "p1");
        assert_eq!(requests[2]["deviceName"], "d");
        assert_eq!(requests[3]["kind"], "audioPlay");
        assert_eq!(requests[3]["loop"], false);
    }

    #[test]
    fn a_periodic_wakeup_is_the_remainder_to_the_next_tick() {
        // On time: a whole period.
        assert_eq!(periodic_delay_ms(0.0, 0.0, 16), 16);
        assert_eq!(periodic_delay_ms(1000.0, 1016.0, 16), 16);
        // Late: the next tick is that much nearer, so the lateness is not
        // carried into every later tick.
        assert_eq!(periodic_delay_ms(0.0, 19.0, 16), 13);
        assert_eq!(periodic_delay_ms(0.0, 16.4, 16), 16, "rounded up: never ahead of the tick");
        // A hair early (a host clock that rounds): still this tick, not a
        // second wakeup for it a moment later.
        assert_eq!(periodic_delay_ms(0.0, 15.9, 16), 17);
    }

    #[test]
    fn a_periodic_wakeup_skips_the_ticks_it_missed() {
        // 460 ms into a 100 ms timer: ticks 1–4 are gone, 5 is the nearest,
        // and the next wakeup is for 6 — one wakeup, not a burst of five.
        assert_eq!(periodic_delay_ms(0.0, 460.0, 100), 140);
        // Whatever the lateness, the wait is between half a period and a
        // period and a half, and it lands on a tick.
        for late in 0..1000u32 {
            let now = f64::from(late);
            let wait = periodic_delay_ms(0.0, now, 100);
            assert!((50..=150).contains(&wait), "{late} ms in: waits {wait}");
            assert!(((now + wait as f64) % 100.0).abs() < f64::EPSILON, "{late} ms in: off the ticks");
        }
        // A period of 0 cannot spin.
        assert_eq!(periodic_delay_ms(0.0, 5.0, 0), 1);
    }
}
