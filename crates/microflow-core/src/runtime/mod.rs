//! The live flow runtime — a synchronous, sans-IO node-graph interpreter shared
//! by the desktop app and (via `microflow-runtime-wasm`) the browser.
//!
//! One inbound stimulus (`feed_bytes`, `update_flow`, `wake`, `dispatch`) drives
//! the executor: it gate-checks staleness, branches hardware/internal callbacks,
//! echoes `set_value` on the source, routes via [`FlowRouter`], and dispatches.
//! Components emit into a shared [`EventSink`] queue that the runtime drains to
//! completion synchronously (replacing the desktop's channel + pump thread).
//! Every turn returns one [`Effects`]: Firmata bytes to write, UI events, and
//! timer wakeups/cancellations for the host to apply. No threads, no serial
//! port, no clock live here — those belong to the host.
//!
//! Stage 2 wires the executor, the emit drain, and the inbound decode. Component
//! nodes and the full incremental `update_flow` diff land in Stage 3.

pub mod board;
pub mod component;
pub mod context;
pub mod error;
mod health;
pub mod host_input;
mod pin_check;
pub mod pin_mode;
pub mod reconcile;
pub mod registry;
pub mod router;
pub(crate) mod i2c_throttle;
mod session;
#[cfg(test)]
mod sync_tests;
pub mod subscriptions;
pub mod turn_budget;
pub mod value;
pub mod wiring;

// The component nodes themselves live in `crate::nodes::<node>::runtime`
// (ADR-0026). `cloud` holds the test support shared by the cloud nodes, behind
// the same gate as their runtimes — they are sans-IO (they emit `CloudRequest`s
// the host performs), so the gate keeps them out of codegen-only consumers, not
// out of any host: both the desktop bin and the browser wasm build enable
// `cloud` (ADR-0009).
#[cfg(feature = "cloud")]
pub mod cloud;

// Pin string-or-number serde helpers moved to the ungated `config::serde_utils`
// (so shared configs can use them without the `runtime` feature); re-exported
// here so existing `crate::runtime::serde_utils` references keep resolving.
pub use crate::config::serde_utils;
pub use board::{analog_write_like_arduino, BoardWriter, BufferBoardWriter, I2cBus};
pub use component::{
    Component, ComponentBase, ComponentBuilder, EventSink, HardwareComponent,
};
pub use reconcile::{plan_board, BoardPlan, DesiredBoard};
pub use context::{
    CloudRequest, CloudRequestKind, DiagnosticLevel, DiagnosticOrigin, Effects, EffectsSink, NodeDiagnostic,
    RuntimeContext, ScheduleRequests, Wakeup, WakeupId,
};
pub use error::{HardwareError, RuntimeError};
pub use host_input::midi_device_matches;
pub use registry::ComponentRegistry;
pub use router::{ComponentLookup, DispatchCall, EdgeTarget, FlowRouter};
pub use subscriptions::{
    bridge_uid, figma_announce_actions, reconcile_desired, DesiredSub, FigmaPublish, SubKind,
};
pub use turn_budget::TURN_BUDGET;
pub use value::{ComponentEvent, ComponentValue, PinConfig};
pub use wiring::{BoardWiring, I2cPoll, I2cRead, ListenerWiring, SubscriberWiring};

#[cfg(feature = "cloud")]
pub use error::MqttError;

use crate::firmata::FirmataClient;
use crate::flow::{FlowEdge, FlowNode, FlowUpdate};
use crate::flow_sync::{FlowChange, FlowModel, FlowSync, FlowSyncError};
use context::TimerRequest;
use health::NodeHealth;
use rustc_hash::FxHashMap;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

/// The engine-clock timer a polled I2C read runs on, on the id of the node it
/// is polled for (see `reconcile` and `i2c_throttle`). Handled by the runtime,
/// never dispatched to the node.
const I2C_POLL_METHOD: &str = "_i2c_poll";

/// How many I2C streams Microflow's firmware holds (`I2C_MAX_QUERIES` in the
/// sketch). A flow that reads more distinct registers polls them all from the
/// host instead.
pub const I2C_STREAM_SLOTS: usize = 12;

/// Reserved runtime handle names — the `source_handle`s the executor treats as
/// plumbing rather than edge **Port**s. All are [`INTERNAL_PREFIX`]-prefixed
/// (see `CONTEXT.md` § Internal Event / Hardware Callback), so
/// [`FlowRuntime::process_event`] can branch them off the Port path in one
/// check; the two hardware-callback names additionally route to typed
/// [`HardwareComponent`] methods rather than the generic `dispatch_internal`
/// catch-all. Naming them here keeps the reserved set discoverable in one place
/// instead of as bare string literals at each emit and match site.
///
/// A third hardware handle, `"stepper_reply"`, is reserved for stepper sysex
/// replies but has **no emission path yet** (see [`crate::nodes::stepper::runtime`] and
/// `CONTEXT.md` § Hardware Callback); it is intentionally not named as a const
/// here until that wiring lands, so an unused const can't masquerade as a live
/// route.
mod reserved_handles {
    /// Marks a `source_handle` as runtime plumbing (Internal Event or Hardware
    /// Callback), never an edge Port. Stripped before `dispatch_internal`.
    pub(crate) const INTERNAL_PREFIX: char = '_';
    /// Board digital/analog pin change → [`super::HardwareComponent::on_pin_change`].
    pub(crate) const PIN_CHANGE: &str = "_pin_change";
    /// Board I2C reply → [`super::HardwareComponent::on_i2c_reply`].
    pub(crate) const I2C_REPLY: &str = "_i2c_reply";

    use std::sync::{Arc, OnceLock};

    /// The two hardware-callback handles are stamped on every inbound pin change
    /// and I2C reply — the highest-frequency events in the system. Interning them
    /// once turns each stamp into a refcount bump instead of an `Arc<str>`
    /// allocation plus string copy per event per listener.
    static PIN_CHANGE_ARC: OnceLock<Arc<str>> = OnceLock::new();
    static I2C_REPLY_ARC: OnceLock<Arc<str>> = OnceLock::new();

    pub(crate) fn pin_change_arc() -> Arc<str> {
        Arc::clone(PIN_CHANGE_ARC.get_or_init(|| Arc::from(PIN_CHANGE)))
    }

    pub(crate) fn i2c_reply_arc() -> Arc<str> {
        Arc::clone(I2C_REPLY_ARC.get_or_init(|| Arc::from(I2C_REPLY)))
    }
}

/// Adapter that lets [`FlowRouter`] read the runtime's component map without
/// seeing its shape. Lives for the scope of one `route` call.
struct ComponentMapLookup<'a> {
    components: &'a FxHashMap<String, Box<dyn Component>>,
}

impl ComponentLookup for ComponentMapLookup<'_> {
    fn aggregates(&self, id: &str) -> bool {
        self.components.get(id).is_some_and(|c| c.aggregates_inputs())
    }

    fn value_of(&self, id: &str) -> Option<ComponentValue> {
        self.components.get(id).map(|c| c.value())
    }
}

/// A runtime's answer to a [`FlowSync`], as a host hands it to the editor: the
/// turn's effects, or — for a delta on a version it does not hold — a request
/// for the whole flow.
#[derive(Debug, Clone, serde::Serialize, ts_rs::TS)]
#[serde(tag = "kind", rename_all = "camelCase")]
#[ts(export)]
pub enum FlowSyncReply {
    Applied { effects: Effects },
    Resync { message: String },
}

/// The synchronous, single-threaded flow runtime.
pub struct FlowRuntime {
    /// Sans-IO Firmata codec: encodes outbound ops, decodes inbound bytes, and
    /// holds the pin table (seeded from the detection handshake).
    client: FirmataClient,
    /// Edge fanout planner.
    router: FlowRouter,
    /// Catalog factory: builds components from instance name + node data.
    registry: ComponentRegistry,
    /// Live component instances keyed by node id. Looked up several times per
    /// event, so it hashes with `Fx` rather than `SipHash`. Its iteration order
    /// means nothing: whatever is built by walking it is sorted by the builder
    /// (`reconcile::gather_wiring`, `plan_board`, `session`, `host_input`).
    components: FxHashMap<String, Box<dyn Component>>,
    /// The flow as the editor last synced it, with its version (ADR-0005).
    flow: FlowModel,
    /// The `data` each running component was built (or reconfigured) on.
    node_data: HashMap<String, serde_json::Value>,
    /// Each component's wiring as the last board reconcile gathered it, for
    /// the components that wire anything: a flow update reconciles the board
    /// only when a component it touched wires differently.
    wiring: FxHashMap<String, (Vec<ListenerWiring>, BoardWiring)>,
    /// The board's pins were re-seeded: the next flow update judges every
    /// node's pins again, not only the changed ones.
    pins_changed: bool,
    /// Pins currently reporting, with their analog/digital kind. The
    /// reconciliation target diffed on each `update_flow`.
    report_set: HashMap<u8, bool>,
    /// The bus config on the board and the I2C reads being polled — what each
    /// `update_flow` diffs its plan against.
    bus: reconcile::AppliedBus,
    /// Polled reads slowed to a probe because nothing answers them (see
    /// `i2c_throttle`).
    no_ack: i2c_throttle::NoAckThrottle,
    /// Engine-clock time each node's poll started its cadence at, by node id.
    /// A node is in it exactly while its read is polled on a host timer.
    poll_origin: HashMap<String, f64>,
    /// The I2C streams on the board (Microflow firmware), by `(address,
    /// register)`: `(length, interval ms)`. Empty while the host polls.
    streams: std::collections::BTreeMap<(u8, u8), (u8, u32)>,
    /// Shared emit queue every component pushes into; drained per turn.
    sink: EventSink,
    /// Flow version, bumped on every `update_flow`; stamps inbound events so
    /// leftover events from a previous flow are gated out as stale.
    current_sequence: u64,
    /// Host clock (ms), refreshed by `set_now` / each entry point.
    now_ms: f64,
    /// Last-observed value per pin, for inbound change detection.
    pin_values: FxHashMap<u8, u16>,
    /// Pins with at least one listener — the inbound scan set. Empty ⇒ scan all.
    active_pins: HashSet<u8>,
    /// Pin → listening component ids (the inbound `_pin_change` routing table).
    pin_listeners: HashMap<u8, Vec<Arc<str>>>,
    /// I2C address → listening component ids.
    i2c_listeners: HashMap<u8, Vec<(u8, Arc<str>)>>,
    /// Hotkey accelerator (lowercased) → listening component ids, sorted.
    key_listeners: HashMap<String, Vec<Arc<str>>>,
    /// MIDI in-nodes as `(component id, folded device filter)`, sorted by id.
    midi_listeners: Vec<(Arc<str>, String)>,
    /// Monotonic id source for wakeups handed to the host.
    next_wakeup_id: WakeupId,
    /// Outstanding wakeups keyed by node id, then method, so a re-schedule or
    /// cancel can target the right host timer. Nested (rather than a
    /// `(String, String)` tuple key) so the hot `wake` path can look an entry up
    /// from `&str`s without allocating the two `String`s a tuple key would need.
    outstanding: FxHashMap<String, FxHashMap<String, WakeupId>>,
    /// Scratch buffer `process_event` plans each routed event's calls into, so
    /// an event with targets does not allocate a fresh `Vec` for them.
    route_scratch: Vec<DispatchCall>,
    /// Scratch buffer reused by `detect_pin_changes` so the per-chunk inbound
    /// scan does not allocate a fresh index vector on every serial read.
    pin_scan_scratch: Vec<usize>,
    /// Dispatch errors seen during the current turn, rolled into the `flow tick`
    /// wide event and reset to 0 at the end of every `finish`.
    tick_errors: u32,
    /// Monotonic per-turn id, stamped on every `flow tick` event and its nested
    /// per-event traces so a turn's records correlate in a flat log/sink.
    run_seq: u64,
    /// Last `STRING_DATA` diagnostic logged, to dedupe a per-poll failure
    /// (e.g. a non-ACKing I2C device) into a single line until it changes.
    last_firmata_string: Option<String>,
    /// What the runtime knows is wrong with each node (build, start, rejected
    /// input, runaway loop) — flushed into `Effects::node_diagnostics` per turn.
    health: NodeHealth,
    /// Nodes paused by the turn budget: their Port emits are not routed, which
    /// breaks the loop that blew the budget. Released by a flow update that
    /// reshapes the loop (see `release_paused`).
    paused: HashSet<Arc<str>>,
    /// The edges among `paused` when they were paused — the loop's shape.
    paused_edges: Vec<[String; 4]>,
    /// Re-announces seen recently, and the outputs held at the safe state while
    /// the board keeps resetting (see `session`).
    reset_guard: session::ResetGuard,
}

impl FlowRuntime {
    #[must_use]
    pub fn new() -> Self {
        Self {
            client: FirmataClient::new(),
            router: FlowRouter::new(),
            registry: ComponentRegistry::new(),
            components: FxHashMap::default(),
            flow: FlowModel::new(),
            node_data: HashMap::new(),
            wiring: FxHashMap::default(),
            pins_changed: false,
            report_set: HashMap::new(),
            bus: reconcile::AppliedBus::default(),
            no_ack: i2c_throttle::NoAckThrottle::default(),
            poll_origin: HashMap::new(),
            streams: std::collections::BTreeMap::new(),
            sink: EventSink::default(),
            current_sequence: 0,
            now_ms: 0.0,
            pin_values: FxHashMap::default(),
            active_pins: HashSet::new(),
            pin_listeners: HashMap::new(),
            i2c_listeners: HashMap::new(),
            key_listeners: HashMap::new(),
            midi_listeners: Vec::new(),
            next_wakeup_id: 1,
            outstanding: FxHashMap::default(),
            route_scratch: Vec::new(),
            pin_scan_scratch: Vec::new(),
            tick_errors: 0,
            run_seq: 0,
            last_firmata_string: None,
            health: NodeHealth::default(),
            paused: HashSet::new(),
            paused_edges: Vec::new(),
            reset_guard: session::ResetGuard::default(),
        }
    }

    /// Register a hand-written node factory on this runtime — for host tests
    /// that need a node no catalog entry has (one that fails to start, or one
    /// that panics in dispatch to exercise a host's supervision).
    #[cfg(any(test, feature = "test-nodes"))]
    pub fn register_test_factory(&mut self, name: &str, factory: registry::Factory) {
        self.registry.register_test_factory(name, factory);
    }

    /// Advance the host clock. Timer nodes read this via `RuntimeContext::now_ms`.
    pub fn set_now(&mut self, ms: f64) {
        self.now_ms = ms;
    }

    /// Seed the board's pin profile from the connection handshake
    /// ([`PinInfo`](crate::firmata::PinInfo)`[]`, the `FirmataSession.pinsJson`
    /// shape both hosts project from their detection codec). The browser's
    /// detection session consumes the capability response before the runtime
    /// attaches, so without this the runtime would not know the board's pins:
    /// inbound messages would have nowhere to land, `A<n>` labels and analog
    /// channels would assume an Uno, and no pin could be judged.
    ///
    /// # Errors
    /// Returns the parse error if `pins_json` is not the expected array shape.
    pub fn seed_pins(&mut self, pins_json: &str) -> Result<(), serde_json::Error> {
        let infos: Vec<crate::firmata::PinInfo> = serde_json::from_str(pins_json)?;
        self.client.set_profile(crate::firmata::PinProfile::from_pin_infos(&infos));
        self.pins_changed = true;
        Ok(())
    }

    // --- Host entry points (each returns the turn's Effects) -----------------

    /// Apply one flow sync from the editor (ADR-0005): a snapshot, or a delta
    /// on the version this runtime holds. What changed — and only that — is
    /// reconciled: see [`update_flow`](Self::update_flow) for the steps.
    ///
    /// # Errors
    /// [`FlowSyncError::VersionMismatch`] for a delta not built on the held
    /// version. Nothing changes; the editor answers with a snapshot.
    pub fn sync_flow(&mut self, sync: FlowSync) -> Result<Effects, FlowSyncError> {
        let change = self.flow.apply(sync)?;
        Ok(self.apply_change(&change))
    }

    /// [`sync_flow`](Self::sync_flow) as a [`FlowSyncReply`].
    pub fn sync_flow_reply(&mut self, sync: FlowSync) -> FlowSyncReply {
        match self.sync_flow(sync) {
            Ok(effects) => FlowSyncReply::Applied { effects },
            Err(e) => FlowSyncReply::Resync { message: e.to_string() },
        }
    }

    /// Apply a whole flow as a snapshot one version past the held one, for a
    /// caller that keeps no version of its own (tests, benches, tools).
    ///
    /// Either way a flow update bumps the sequence (so leftover events gate
    /// out as stale), builds and destroys the components of the nodes that
    /// were added, removed or changed (a changed node may take its new data in
    /// place, ADR-0052), routes the edges that changed, judges the pins of the
    /// nodes whose node or incoming edges changed, reconciles Firmata
    /// reporting and the I2C bus when a component's wiring changed, and
    /// initializes the newly built hardware. Returns the setup `Effects`.
    pub fn update_flow(&mut self, update: FlowUpdate) -> Effects {
        let version = self.flow.version().map_or(1, |v| v + 1);
        let change = self.flow.apply_snapshot(version, update);
        self.apply_change(&change)
    }

    /// The flow this runtime holds, with its version.
    #[must_use]
    pub fn flow(&self) -> &FlowModel {
        &self.flow
    }

    /// Reconcile the runtime to one applied [`FlowChange`]. Its cost follows
    /// the change, not the flow: nothing here walks every node or edge except
    /// the board reconcile, and that only when a component's wiring changed.
    fn apply_change(&mut self, change: &FlowChange) -> Effects {
        self.current_sequence += 1;
        let mut out = Vec::new();
        let mut reqs = ScheduleRequests::default();

        // 1. Diff: removed = left the flow; to_add = new or data-changed. A
        //    data-changed node whose component takes the change in place
        //    (`Component::reconfigure`) is neither: it stays as it is, on its
        //    new `data`. `changed` names every data-changed node, kept or not.
        let mut removed: Vec<String> =
            change.removed.iter().filter(|id| self.components.contains_key(id.as_str())).cloned().collect();
        let mut to_add: Vec<String> = Vec::new();
        let mut changed: Vec<String> = Vec::new();
        let mut reconfigured: Vec<String> = Vec::new();
        for id in &change.upserted {
            let Some(node) = self.flow.node(id) else { continue };
            if self.node_data.get(id).is_some_and(|d| d == &node.data) {
                continue;
            }
            changed.push(id.clone());
            if let Some(component) = self.components.get_mut(id) {
                // Only the same kind of node can take the change: a node whose
                // type changed under its id is another component.
                if component.component_type() == node_instance(node) && component.reconfigure(&node.data) {
                    self.node_data.insert(id.clone(), node.data.clone());
                    reconfigured.push(id.clone());
                    continue;
                }
                removed.push(id.clone());
            }
            to_add.push(id.clone());
        }

        // 2. Route the edges that changed: the ones the update named, and the
        //    ones a node arriving or leaving brought to life or left dangling.
        //    Every node whose own node or incoming edges changed is judged again.
        let mut rejudge: BTreeSet<String> = change.upserted.iter().cloned().collect();
        let edges_changed = self.route_changed_edges(change, &mut rejudge);

        // 3. Destroy removed / replaced. A paused loop is released first when
        //    this update reshapes it; a fan-out warning is re-judged by the
        //    next turn that runs long, so every update clears it. Nodes that
        //    left the flow lose any badge the runtime put on them — including
        //    ones that never built.
        self.release_paused(change, &changed);
        self.health.clear_overloads();
        self.end_reset_storm();
        for id in &removed {
            self.remove_component(id);
            self.node_data.remove(id);
        }
        for id in &change.removed {
            self.health.removed(id);
        }

        // 4. Build added / replaced. A node that fails to build is not running,
        //    so the failure goes on its badge, not only into the log. It never
        //    enters `node_data`, so the next update that names it tries again.
        for id in &to_add {
            let Some(node) = self.flow.node(id) else { continue };
            let instance = node_instance(node).to_string();
            let data = node.data.clone();
            self.health.rebuilt(id);
            match self.registry.create(id, &instance, &data) {
                Ok(mut component) => {
                    if let Some(hw) = component.as_hardware_mut() {
                        hw.bind_pins(&self.client.profile);
                    }
                    self.add_component(id, component);
                    self.node_data.insert(id.clone(), data);
                }
                Err(e) => {
                    tracing::warn!(node = %id, instance, error = %e, "failed to build component");
                    self.health.build_failed(id, build_failure_message(&instance, &e));
                }
            }
        }

        // 4b. Judge running nodes' pins against the board: the nodes whose node
        //     or incoming edges changed (a newly wired edge can change what a
        //     pin must do — a Led's `value` port drives PWM), or every node
        //     when the edges were replaced whole or the board's pins changed.
        let judge_all = change.edges_reset || std::mem::take(&mut self.pins_changed);
        let judged: Vec<String> =
            if judge_all { self.flow.nodes().map(|n| n.id.clone()).collect() } else { rejudge.into_iter().collect() };
        for id in judged {
            if !self.components.contains_key(&id) {
                continue;
            }
            let Some(node) = self.flow.node(&id) else { continue };
            let fault = pin_check::problem(node, &self.flow.live_edges_at(&id), &self.client.profile);
            self.health.pin_fault(&id, fault);
        }

        // 5. Reconcile the board — only when a component's wiring changed (a
        //    node with a pin or a bus address arrived, left, or was set to
        //    another): the listener tables and the desired board are then
        //    gathered from every component, and the plan is diffed against
        //    what the board holds. An unchanged wiring plans nothing.
        let rewire = removed.iter().chain(&to_add).chain(&reconfigured).any(|id| self.wiring_changed(id));
        let plan = if rewire {
            let (tables, desired) = self.gather_wiring();
            // A throttled read stays throttled for as long as the flow polls it.
            self.no_ack.settle(desired.i2c_polls.values().map(|p| &p.read));
            let plan = reconcile::plan_board(&self.report_set, &self.bus, &desired);
            self.bus = self.bus.after(&desired);
            // 5a. Setup phase — BEFORE per-node initialize, so reporting is off
            //     and the bus config is live before any device's power-on
            //     writes. Reporting is switched on in the arm phase.
            plan.encode_setup(&mut BufferBoardWriter::new(&mut self.client, &mut out));
            self.active_pins = desired.report.keys().copied().collect();
            self.pin_values.retain(|pin, _| desired.report.contains_key(pin));
            self.pin_listeners = tables.pin_listeners;
            self.i2c_listeners = tables.i2c_listeners;
            self.key_listeners = tables.key_listeners;
            self.midi_listeners = tables.midi_listeners;
            self.report_set = desired.report;
            Some(plan)
        } else {
            None
        };

        // 6. Initialize newly-built hardware (pin modes + initial output state).
        for id in &to_add {
            self.start_node(id, &mut out, &mut reqs);
        }

        // 6b. Arm phase — AFTER per-node initialize so each input pin is in its
        //     mode before it reports. Then the polls that started get their
        //     timers (the first read one interval away, after each device's
        //     `device_init_writes`) and the ones that ended lose them.
        if let Some(plan) = plan {
            plan.encode_arm(&mut BufferBoardWriter::new(&mut self.client, &mut out));
            self.start_and_stop_polls(&plan, &mut out, &mut reqs);
        }

        // 7. A rejected input that no edge feeds any more stops being reported
        //    — removing the bad edge is how the user fixes it.
        if edges_changed {
            let router = &self.router;
            self.health.retain_inputs(|node, method| {
                method.starts_with(reserved_handles::INTERNAL_PREFIX) || router.feeds(node, method)
            });
        }
        self.finish("update_flow", out, reqs)
    }

    /// Bring the router in line with the flow's live edges after `change`;
    /// whether any routed edge changed. The targets of the edges that changed
    /// go into `rejudge`.
    fn route_changed_edges(&mut self, change: &FlowChange, rejudge: &mut BTreeSet<String>) -> bool {
        if change.edges_reset {
            self.router.clear();
            for (key, order, edge) in self.flow.live_edges() {
                self.router.insert(key.to_string(), order, edge.clone());
            }
            let dangling = self.flow.edge_count() - self.router.edge_count();
            if dangling > 0 {
                // A shared document can hold them (a node deleted while a
                // collaborator wired it, or a flow persisted by an older
                // client). They are inert — they never fire and an aggregating
                // input skips them — so they stay out of the router and out of
                // loop detection, and get no badge.
                tracing::warn!(dropped = dangling, "dropped edges to nodes not in the flow");
            }
            return true;
        }
        let mut changed = false;
        for (key, old) in &change.edges_out {
            if self.router.remove(key).is_some() {
                rejudge.insert(old.target.clone());
                changed = true;
            }
        }
        let mut keys: BTreeSet<&str> = change.edges_in.iter().map(String::as_str).collect();
        for id in change.upserted.iter().chain(&change.removed) {
            keys.extend(self.flow.incident(id));
        }
        for key in keys {
            match (self.router.contains(key), self.flow.live_edge(key)) {
                (true, None) => {
                    if let Some(edge) = self.router.remove(key) {
                        rejudge.insert(edge.target);
                        changed = true;
                    }
                }
                (false, Some((order, edge))) => {
                    rejudge.insert(edge.target.clone());
                    self.router.insert(key.to_string(), order, edge.clone());
                    changed = true;
                }
                _ => {}
            }
        }
        changed
    }

    /// Whether `id`'s component (or its absence) wires differently from what
    /// the last board reconcile gathered for it.
    fn wiring_changed(&self, id: &str) -> bool {
        let now = self.components.get(id).map(|c| (c.listener_wiring(), c.board_wiring())).filter(wires);
        now.as_ref() != self.wiring.get(id)
    }

    /// Gather every component's wiring into the inbound routing tables and the
    /// [`DesiredBoard`], and remember each component's share of it.
    fn gather_wiring(&mut self) -> (reconcile::ListenerTables, DesiredBoard) {
        // In node-id order: where two nodes want one pin differently, the
        // outcome must not follow the component map's iteration order.
        let mut wirings: Vec<(&str, Vec<ListenerWiring>, BoardWiring)> = self
            .components
            .iter()
            .map(|(id, c)| (id.as_str(), c.listener_wiring(), c.board_wiring()))
            .collect();
        wirings.sort_unstable_by(|a, b| a.0.cmp(b.0));
        self.wiring = wirings
            .iter()
            .map(|(id, listeners, board)| ((*id).to_string(), (listeners.clone(), *board)))
            .filter(|(_, w)| wires(w))
            .collect();
        let (tables, mut desired) = reconcile::gather_wiring(wirings);
        // Only Microflow's firmware takes a bus clock; on it the bus runs fast
        // when every device on it does.
        if self.client.has_i2c_streams() && desired.has_i2c_listeners {
            desired.i2c_clock_khz =
                Some(if desired.i2c_fast_ok { reconcile::I2C_FAST_KHZ } else { reconcile::I2C_STANDARD_KHZ });
        }
        (tables, desired)
    }
    /// `initialize` (hardware) then `on_start` one freshly built node, putting a
    /// failure on its badge.
    fn start_node(&mut self, id: &str, out: &mut Vec<u8>, reqs: &mut ScheduleRequests) {
        let mut writer = BufferBoardWriter::new(&mut self.client, out);
        let mut ctx = RuntimeContext::new(&mut writer, self.now_ms, id, reqs);
        if let Some(component) = self.components.get_mut(id) {
            if let Some(hw) = component.as_hardware_mut() {
                if let Err(e) = hw.initialize(&mut ctx) {
                    tracing::warn!(node = %id, error = %e, "initialize failed");
                    self.health.start_failed(id, format!("Could not set up on the board: {e}"));
                }
            }
            if let Err(e) = component.on_start(&mut ctx) {
                tracing::warn!(node = %id, error = %e, "on_start failed");
                self.health.start_failed(id, format!("Failed to start: {e}"));
            }
        }
    }

    /// Feed raw inbound serial bytes: decode via the codec, diff the pin table,
    /// resolve listeners, stamp the live sequence, and drain the cascade. A
    /// firmware announcement on the live session means the board rebooted, and
    /// the flow is re-applied to it in this turn (see `session`).
    pub fn feed_bytes(&mut self, bytes: &[u8]) -> Effects {
        let parsed = self.client.feed(bytes);
        let mut out = Vec::new();
        let mut reqs = ScheduleRequests::default();
        let dropped = self.client.take_dropped_bytes();
        if dropped > 0 {
            log::warn!("firmata stream: dropped {dropped} bytes of a frame that never completed");
        }
        if Self::is_reannounce(&parsed) {
            self.board_reannounced(&mut out, &mut reqs);
        } else {
            self.resume_after_reset_storm(&mut out, &mut reqs);
        }
        self.detect_pin_changes();
        self.drain_i2c_replies(&mut out, &mut reqs);
        self.drain_firmata_strings();
        self.finish("feed_bytes", out, reqs)
    }

    /// Surface the board's `STRING_DATA` diagnostics (e.g. "I2C: Too few bytes
    /// received" when a device never ACKs). These were silently dropped before;
    /// logging them turns an invisible bus failure into an actionable line.
    /// Deduped against the last message so a per-poll failure doesn't spam.
    fn drain_firmata_strings(&mut self) {
        for s in self.client.strings.drain(..) {
            if self.last_firmata_string.as_deref() != Some(s.as_str()) {
                log::warn!("firmata board says: {s}");
                self.last_firmata_string = Some(s);
            }
        }
    }

    /// A host timer fired: deliver `method` to `node_id` as an internal event
    /// (e.g. `_tick`). The outstanding entry is cleared first so the node may
    /// re-schedule from within its handler.
    pub fn wake(&mut self, node_id: &str, method: &str) -> Effects {
        Self::take_outstanding(&mut self.outstanding, node_id, method);
        let value = self
            .components
            .get(node_id)
            .map_or_else(ComponentValue::default, |c| c.value());
        let mut out = Vec::new();
        let mut reqs = ScheduleRequests::default();
        if method == I2C_POLL_METHOD {
            // The runtime's own timer, on the node's id: never the node's.
            self.poll_i2c(node_id, &mut out, &mut reqs);
        } else if method.starts_with(reserved_handles::INTERNAL_PREFIX) {
            // Every timer a node arms is an internal method, and an internal
            // event stamped with the live sequence goes straight to its node:
            // deliver it there without building the event (two `Arc<str>`s and
            // a second copy of the value) only to take it apart again.
            self.dispatch_internal(node_id, method, value, &mut out, &mut reqs);
        } else {
            let event = ComponentEvent {
                source: Arc::from(node_id),
                source_handle: Arc::from(method),
                value,
                edge_id: None,
                sequence: self.current_sequence,
            };
            self.process_event(&event, &mut out, &mut reqs);
        }
        self.finish("wake", out, reqs)
    }

    /// Inject an external call at a component's input (the `component_call`
    /// equivalent): dispatch directly, then drain the cascade.
    pub fn dispatch(&mut self, id: &str, method: &str, value: ComponentValue) -> Effects {
        let mut out = Vec::new();
        let mut reqs = ScheduleRequests::default();
        self.dispatch_to(id, method, value, &mut out, &mut reqs);
        self.finish("dispatch", out, reqs)
    }

    // --- Graph mutation helpers (used by the Stage-3 registry + by tests) ----

    /// Insert (or replace) a component instance and wire it to the emit queue.
    pub fn add_component(&mut self, id: &str, mut component: Box<dyn Component>) {
        component.set_sink(self.sink.clone());
        self.components.insert(id.to_string(), component);
    }

    /// Remove a component, running its `destroy` hook.
    pub fn remove_component(&mut self, id: &str) {
        if let Some(mut component) = self.components.remove(id) {
            component.destroy();
        }
    }

    /// Replace the edge set.
    pub fn set_edges(&mut self, edges: Vec<FlowEdge>) {
        self.router.set_edges(edges);
    }

    /// Register a component as a listener for a digital/analog pin's changes.
    pub fn register_pin_listener(&mut self, pin: u8, component_id: &str) {
        self.active_pins.insert(pin);
        self.pin_listeners
            .entry(pin)
            .or_default()
            .push(Arc::from(component_id));
    }

    /// Register a component as a listener for an I2C address's replies on a
    /// specific `register` (replies are demuxed by register in `drain_i2c_replies`).
    pub fn register_i2c_listener(&mut self, address: u8, register: u8, component_id: &str) {
        self.i2c_listeners
            .entry(address)
            .or_default()
            .push((register, Arc::from(component_id)));
    }

    /// Set the current flow sequence (used by the desktop host + tests to drive
    /// stale-gating directly).
    pub fn set_sequence(&mut self, sequence: u64) {
        self.current_sequence = sequence;
    }

    /// Deliver an inbound external message (MQTT / Figma broker payload) to a
    /// subscribe component by id; it updates + emits, then the cascade drains.
    /// The host names the component because the broker subscription it holds
    /// has exactly one owner; host input with several listeners (keys, MIDI)
    /// goes through [`host_input`] instead.
    pub fn deliver_message(&mut self, component_id: &str, topic: &str, payload: &[u8]) -> Effects {
        if let Some(component) = self.components.get_mut(component_id) {
            component.receive_raw_message(topic, payload);
        }
        self.finish("deliver", Vec::new(), ScheduleRequests::default())
    }

    /// Fold an asynchronous cloud-node result back into the runtime as if the
    /// node had emitted `value` on `source_handle`. Cloud nodes do network I/O on
    /// a spawned task whose result cannot touch the `!Send` emit queue directly;
    /// the host receives `(source, handle, value)` over the node's `CloudEmitter`
    /// and calls this on the runtime's owner thread. Stamped `sequence: 0`
    /// (component logic, never stale), exactly like a synchronous emit — the
    /// event is surfaced to the UI and the downstream cascade drains.
    pub fn inject_event(
        &mut self,
        source: &str,
        source_handle: &str,
        value: ComponentValue,
    ) -> Effects {
        self.sink.borrow_mut().push_back(ComponentEvent {
            source: Arc::from(source),
            source_handle: Arc::from(source_handle),
            value,
            edge_id: None,
            sequence: 0,
        });
        self.finish("inject", Vec::new(), ScheduleRequests::default())
    }

    /// Every active component's subscriber wiring paired with its id — the host
    /// uses this to (un)subscribe brokers as the flow changes.
    #[must_use]
    pub fn collect_subscriber_wirings(&self) -> Vec<(String, SubscriberWiring)> {
        let mut out = Vec::new();
        for (id, component) in &self.components {
            for wiring in component.subscriber_wiring() {
                out.push((id.clone(), wiring));
            }
        }
        out
    }

    // --- Inbound decode ------------------------------------------------------

    /// Diff the codec's pin table against the last-seen values and push a
    /// seq-stamped `_pin_change` event per listening component. Ported from the
    /// desktop `BoardConnection::detect_and_emit_changes`.
    fn detect_pin_changes(&mut self) {
        // Reuse the scan buffer across calls — `feed_bytes` runs it once per
        // inbound serial chunk, so a fresh `Vec` here was an allocation per read.
        let mut indices = std::mem::take(&mut self.pin_scan_scratch);
        indices.clear();
        if self.active_pins.is_empty() {
            indices.extend(0..self.client.pins.len());
        } else {
            indices.extend(self.active_pins.iter().map(|&p| p as usize));
        }

        let mut changes: Vec<(u8, u16, bool)> = Vec::new();
        for &index in &indices {
            let Some(pin) = self.client.pins.get(index) else { continue };
            let pin_num = index as u8;
            let current = pin.value as u16;
            // What the pin is doing now, not what it could do: A0 used as a
            // Button is a digital input and reports a Bool.
            let is_analog = pin.mode == crate::firmata::MODE_ANALOG;

            let last = self.pin_values.get(&pin_num).copied();
            if last == Some(current) {
                continue;
            }
            let should_emit = if is_analog {
                match last {
                    Some(prev) => (i32::from(current) - i32::from(prev)).unsigned_abs() as u16 >= 1,
                    None => true,
                }
            } else {
                true
            };
            if should_emit {
                self.pin_values.insert(pin_num, current);
                changes.push((pin_num, current, is_analog));
            }
        }

        for (pin, value, is_analog) in changes {
            let Some(listeners) = self.pin_listeners.get(&pin) else { continue };
            let value = if is_analog {
                ComponentValue::Number(f64::from(value))
            } else {
                ComponentValue::Bool(value > 0)
            };
            for component_id in listeners {
                self.sink.borrow_mut().push_back(ComponentEvent {
                    source: Arc::clone(component_id),
                    source_handle: reserved_handles::pin_change_arc(),
                    value: value.clone(),
                    edge_id: None,
                    sequence: self.current_sequence,
                });
            }
        }

        self.pin_scan_scratch = indices;
    }

    /// Drain decoded I2C replies into seq-stamped `_i2c_reply` events, and
    /// judge each against the polled read it answers (see `i2c_throttle`).
    fn drain_i2c_replies(&mut self, out: &mut Vec<u8>, reqs: &mut ScheduleRequests) {
        if self.client.i2c_data.is_empty() {
            return;
        }
        let replies = std::mem::take(&mut self.client.i2c_data);
        for reply in replies {
            let address = reply.address as u8;
            let register = reply.register as u8;
            let polled = self.bus.i2c_polls.values().map(|p| &p.read);
            match self.no_ack.reply(polled, address, register, reply.data.len()) {
                i2c_throttle::Verdict::Nothing => {}
                i2c_throttle::Verdict::Throttle(read) => {
                    log::warn!(
                        "I2C 0x{:02X} register 0x{:02X}: no answer to {} reads in a row; asking once every {} ms until it answers",
                        read.address,
                        read.register,
                        i2c_throttle::NO_ACK_LIMIT,
                        i2c_throttle::PROBE_INTERVAL_MS,
                    );
                    self.reschedule_polls_of(read, out, reqs);
                }
                i2c_throttle::Verdict::Resume(read) => {
                    log::info!("I2C 0x{:02X} register 0x{:02X} answers again; polling it at its interval", read.address, read.register);
                    self.reschedule_polls_of(read, out, reqs);
                }
            }
            let Some(listeners) = self.i2c_listeners.get(&address) else { continue };
            let data: Vec<ComponentValue> = reply
                .data
                .iter()
                .map(|&b| ComponentValue::Number(f64::from(b)))
                .collect();
            // Demux by register: the reply frame carries the register the read
            // asked for, so a node only receives replies for the register it
            // reads — two nodes on one address reading
            // different registers (MPU6050 accel 0x3B + gyro 0x43, SHT2x temp 0xF3
            // + humidity 0xF5) no longer clobber each other's value. Fallback: if
            // NO listener on this address matches the register, deliver to all of
            // them, so a device whose reply register is unexpected still updates
            // rather than going silent (never narrower than the old address-only
            // routing).
            let register_matched = listeners.iter().any(|(reg, _)| *reg == register);
            for (reg, component_id) in listeners {
                if register_matched && *reg != register {
                    continue;
                }
                self.sink.borrow_mut().push_back(ComponentEvent {
                    source: Arc::clone(component_id),
                    source_handle: reserved_handles::i2c_reply_arc(),
                    value: ComponentValue::Array(data.clone()),
                    edge_id: None,
                    sequence: self.current_sequence,
                });
            }
        }
    }

    /// Start the polls the plan started and stop the ones it stopped: as
    /// streams on the board when its firmware has them and they fit
    /// ([`I2C_STREAM_SLOTS`]), else on host timers, each on its own cadence
    /// from now. A flow that crosses the slot count moves every poll across.
    fn start_and_stop_polls(&mut self, plan: &reconcile::BoardPlan, out: &mut Vec<u8>, reqs: &mut ScheduleRequests) {
        for id in &plan.i2c_polls_stopped {
            self.cancel_poll_timer(id, reqs);
        }
        let streaming = self.streams_fit();
        for (id, poll) in &plan.i2c_polls_started {
            if streaming {
                self.cancel_poll_timer(id, reqs);
            } else {
                self.poll_origin.insert(id.clone(), self.now_ms);
                self.schedule_poll(id, *poll, reqs);
            }
        }
        if streaming {
            let timed: Vec<String> = self.poll_origin.keys().cloned().collect();
            for id in timed {
                self.cancel_poll_timer(&id, reqs);
            }
        } else {
            let untimed: Vec<(String, I2cPoll)> = self
                .bus
                .i2c_polls
                .iter()
                .filter(|(id, _)| !self.poll_origin.contains_key(*id))
                .map(|(id, p)| (id.clone(), *p))
                .collect();
            for (id, poll) in untimed {
                self.poll_origin.insert(id.clone(), self.now_ms);
                self.schedule_poll(&id, poll, reqs);
            }
        }
        self.sync_streams(out);
    }

    fn cancel_poll_timer(&mut self, node_id: &str, reqs: &mut ScheduleRequests) {
        if self.poll_origin.remove(node_id).is_some() {
            reqs.timers.push(TimerRequest::Cancel { node_id: node_id.to_string(), method: I2C_POLL_METHOD.to_string() });
        }
    }

    /// Whether the polled reads run as streams on the board: its firmware has
    /// them, and the distinct registers read fit its slots.
    fn streams_fit(&self) -> bool {
        if !self.client.has_i2c_streams() {
            return false;
        }
        let registers: BTreeSet<(u8, u8)> =
            self.bus.i2c_polls.values().map(|p| (p.read.address, p.read.register)).collect();
        registers.len() <= I2C_STREAM_SLOTS
    }

    /// The streams the board should run: one per register read, at the
    /// fastest interval any node polls it at, its longest length, and the
    /// probe interval while nothing answers it (`i2c_throttle`).
    fn wanted_streams(&self) -> std::collections::BTreeMap<(u8, u8), (u8, u32)> {
        let mut wanted = std::collections::BTreeMap::new();
        if !self.streams_fit() {
            return wanted;
        }
        for poll in self.bus.i2c_polls.values() {
            let interval = if self.no_ack.is_throttled(poll.read) {
                u32::try_from(i2c_throttle::PROBE_INTERVAL_MS).unwrap_or(u32::MAX)
            } else {
                poll.interval_ms
            };
            let entry = wanted.entry((poll.read.address, poll.read.register)).or_insert((poll.read.length, interval));
            entry.0 = entry.0.max(poll.read.length);
            entry.1 = entry.1.min(interval);
        }
        wanted
    }

    /// Bring the board's streams in line with [`wanted_streams`](Self::wanted_streams):
    /// stop the ones no node reads, arm (or re-arm in place) the new and the
    /// changed ones. A stream that did not change keeps its cadence.
    fn sync_streams(&mut self, out: &mut Vec<u8>) {
        let wanted = self.wanted_streams();
        for &(address, register) in self.streams.keys() {
            if !wanted.contains_key(&(address, register)) {
                out.extend(self.client.encode_i2c_stop_stream(i32::from(address), i32::from(register)));
            }
        }
        for (&(address, register), &(length, interval)) in &wanted {
            if self.streams.get(&(address, register)) != Some(&(length, interval)) {
                out.extend(self.client.encode_i2c_stream(
                    i32::from(address),
                    i32::from(register),
                    i32::from(length),
                    interval,
                ));
            }
        }
        self.streams = wanted;
    }

    /// Ask for `node_id`'s next poll: on its own cadence (engine clock, no
    /// drift), or a probe interval away while nothing answers its read.
    fn schedule_poll(&self, node_id: &str, poll: I2cPoll, reqs: &mut ScheduleRequests) {
        #[allow(clippy::cast_precision_loss)]
        let due_ms = if self.no_ack.is_throttled(poll.read) {
            self.now_ms + i2c_throttle::PROBE_INTERVAL_MS as f64
        } else {
            let origin = self.poll_origin.get(node_id).copied().unwrap_or(self.now_ms);
            context::periodic_due_ms(origin, self.now_ms, u64::from(poll.interval_ms))
        };
        reqs.timers.push(TimerRequest::Schedule {
            node_id: node_id.to_string(),
            method: I2C_POLL_METHOD.to_string(),
            delay_ms: context::delay_to_ms(due_ms, self.now_ms),
            due_ms,
        });
    }

    /// `node_id`'s poll is due: ask the board for its read once, and for the
    /// next one. A timer that outlived its poll asks nothing.
    fn poll_i2c(&mut self, node_id: &str, out: &mut Vec<u8>, reqs: &mut ScheduleRequests) {
        let Some(&poll) = self.bus.i2c_polls.get(node_id) else { return };
        if !self.poll_origin.contains_key(node_id) {
            // Streamed by the board since this timer was armed.
            return;
        }
        out.extend_from_slice(&self.client.encode_i2c_read_register(
            i32::from(poll.read.address),
            i32::from(poll.read.register),
            i32::from(poll.read.length),
        ));
        self.schedule_poll(node_id, poll, reqs);
    }

    /// `read` was throttled or answered again: every node polling it is put on
    /// its new pace now. A resumed read starts its cadence over.
    fn reschedule_polls_of(&mut self, read: I2cRead, out: &mut Vec<u8>, reqs: &mut ScheduleRequests) {
        if !self.streams.is_empty() {
            // The board re-arms the stream at its new pace; a resumed one
            // starts its cadence over.
            let key = (read.address, read.register);
            self.streams.remove(&key);
            self.sync_streams(out);
            return;
        }
        let resumed = !self.no_ack.is_throttled(read);
        let polls: Vec<(String, I2cPoll)> =
            self.bus.i2c_polls.iter().filter(|(_, p)| p.read == read).map(|(id, p)| (id.clone(), *p)).collect();
        for (id, poll) in polls {
            if resumed {
                self.poll_origin.insert(id.clone(), self.now_ms);
            }
            self.schedule_poll(&id, poll, reqs);
        }
    }

    // --- The executor + drain ------------------------------------------------

    /// Drain the emit queue to completion, accumulating side effects, then
    /// resolve the turn's scheduling requests into concrete wakeups.
    fn finish(&mut self, stimulus: &'static str, out: Vec<u8>, reqs: ScheduleRequests) -> Effects {
        self.finish_fed(stimulus, out, reqs, |_, _, _| false)
    }

    /// [`finish`](Self::finish) for a turn whose input arrives in pieces: each
    /// time the queue runs dry, `feed` delivers the next piece (its emits are
    /// drained before it is asked again) and returns `false` once there is
    /// none left.
    ///
    /// The pieces share the turn's [`Effects`] and nothing else. Each piece's
    /// cascade has the whole [`TURN_BUDGET`]: one that spends it is stopped
    /// like a runaway turn, and the next piece is fed all the same. And each
    /// piece's timer requests are resolved before the next piece is fed, so
    /// what the host is left to arm is what one turn per piece would have left.
    /// A turn that is never fed is one piece, which is every other entry point.
    fn finish_fed(
        &mut self,
        stimulus: &'static str,
        mut out: Vec<u8>,
        mut reqs: ScheduleRequests,
        mut feed: impl FnMut(&mut Self, &mut Vec<u8>, &mut ScheduleRequests) -> bool,
    ) -> Effects {
        // One `flow_tick` span per turn; the per-event `trace!`s below nest under
        // it, and the host subscriber (desktop fmt / browser `tracing-web`) times
        // the drain. No clock lives here — `now_ms` is host-fed and `Instant` is
        // absent on wasm — so duration is left to the subscriber's timestamps.
        self.run_seq += 1;
        let run_id = self.run_seq;
        let span = tracing::debug_span!("flow_tick", run_id, stimulus, seq = self.current_sequence);
        let _enter = span.enter();
        let mut events = Vec::new();
        let mut wakeups = Vec::new();
        let mut cancellations = Vec::new();
        // Events drained by the whole turn, and by the piece being drained now:
        // the budget is the piece's.
        let mut drained = 0u32;
        let mut spent = 0u32;
        // Emitters seen in the last `TRACE_TAIL` events before the budget — only
        // filled once a piece is already close to running away.
        let mut tail: HashSet<Arc<str>> = HashSet::new();
        loop {
            // Pop in its own scope so a component is free to push during dispatch.
            let next = self.sink.borrow_mut().pop_front();
            let Some(event) = next else {
                // This piece has settled (or was stopped): its timers are
                // resolved before the next piece can ask for its own.
                self.resolve_schedule(&mut reqs, &mut wakeups, &mut cancellations);
                if feed(self, &mut out, &mut reqs) {
                    spent = 0;
                    tail.clear();
                    continue;
                }
                break;
            };
            drained += 1;
            spent += 1;
            if spent > TURN_BUDGET - turn_budget::TRACE_TAIL {
                if spent > TURN_BUDGET {
                    // The queue is empty now, so the loop falls through to the
                    // next piece, if the turn is fed one.
                    self.stop_runaway_turn(&tail, &event.source);
                    continue;
                }
                tail.insert(Arc::clone(&event.source));
            }
            // Highest-cardinality flow signal: which node emitted on which handle,
            // and whether it's UI-visible or internal plumbing. TRACE so it's
            // opt-in and silent by default.
            tracing::trace!(
                run_id,
                source = %event.source,
                handle = %event.source_handle,
                seq = event.sequence,
                internal = event.source_handle.starts_with(reserved_handles::INTERNAL_PREFIX),
                "drain",
            );
            self.process_event(&event, &mut out, &mut reqs);
            // Internal/hardware events (`_`-prefixed) are runtime plumbing the
            // UI never renders — keep them out of `component_events`. Moved in
            // after dispatch (the cascade it triggers is drained on later
            // iterations, so the order is unchanged) to keep this handoff a
            // move rather than a deep clone of the event.
            if !event.source_handle.starts_with(reserved_handles::INTERNAL_PREFIX) {
                events.push(event);
            }
        }
        // Cloud requests a node asked for this turn (ADR-0009), resolved into the
        // host-facing `Effects` shape. `source` (node id) is the correlation key
        // for any result that re-enters via `inject_event`.
        let cloud_requests: Vec<CloudRequest> = reqs
            .cloud_requests
            .drain(..)
            .map(|(source, kind)| CloudRequest { source: Arc::from(source.as_str()), kind })
            .collect();
        // What nodes reported about themselves, then the runtime's own badge
        // transitions. Each carries its origin, so the order does not matter:
        // neither origin's clear can touch the other's diagnostic.
        let mut node_diagnostics = std::mem::take(&mut reqs.diagnostics);
        self.health.flush(&mut node_diagnostics);
        // One wide event per turn that *did something* — drained an event, wrote
        // bytes, (re)armed a timer, issued a cloud call, or hit a dispatch error.
        // Truly-idle turns (pin scans with no change) stay silent to bound volume.
        // The single line is self-explaining: what triggered the turn, what it
        // produced, what failed.
        let errors = self.tick_errors;
        self.tick_errors = 0;
        let produced = drained > 0
            || !out.is_empty()
            || !wakeups.is_empty()
            || !cancellations.is_empty()
            || !cloud_requests.is_empty()
            || !node_diagnostics.is_empty()
            || errors > 0;
        if produced {
            tracing::debug!(
                run_id,
                stimulus,
                drained,
                component_events = events.len(),
                outbound_bytes = out.len(),
                wakeups = wakeups.len(),
                cancellations = cancellations.len(),
                errors,
                "flow tick",
            );
        }
        Effects {
            outbound_bytes: out,
            component_events: events,
            wakeups,
            cancellations,
            cloud_requests,
            node_diagnostics,
        }
    }

    /// The turn (or, in a fed turn, the piece being drained) spent
    /// [`TURN_BUDGET`] events: drop the rest of the queue (the runtime stays
    /// alive and the turn's effects so far still apply), then decide why it ran
    /// long. `tail` holds the emitters of the last events.
    ///
    /// - If they sit on a cycle of the flow's edges, every node of that cycle
    ///   is paused, so the next stimulus cannot spin again.
    /// - If not, the flow is acyclic and merely fans out too much: nothing is
    ///   paused — pausing would silently cut a wire that is not a loop — and
    ///   the node whose event found the budget spent carries a warning until
    ///   the next flow update.
    fn stop_runaway_turn(&mut self, tail: &HashSet<Arc<str>>, last: &Arc<str>) {
        let dropped = {
            let mut queue = self.sink.borrow_mut();
            let n = queue.len() + 1;
            queue.clear();
            n
        };
        let members = turn_budget::loop_members(tail, self.router.edges());
        if members.is_empty() {
            tracing::warn!(
                run_id = self.run_seq,
                budget = TURN_BUDGET,
                dropped,
                node = %last,
                "turn budget spent without a loop; turn ended",
            );
            self.health.overloaded(
                last,
                Some(format!(
                    "Too many events in one step (more than {TURN_BUDGET}): the flow fans out \
                     too much from here, so the rest of that step was dropped."
                )),
            );
            return;
        }
        tracing::warn!(
            run_id = self.run_seq,
            budget = TURN_BUDGET,
            dropped,
            nodes = ?members,
            "turn budget spent; pausing runaway loop",
        );
        let message = format!(
            "Paused: this node is in a loop that never settles (more than {TURN_BUDGET} \
             events in one step). Change the loop to resume it."
        );
        for id in members {
            self.health.runaway(&id, Some(message.clone()));
            self.paused.insert(id);
        }
        self.paused_edges = turn_budget::edges_touching(&self.paused, self.router.edges());
    }

    /// Release every paused node when a flow update reshapes their loop: a
    /// paused node is removed, or its `data` changed (its behaviour may have
    /// changed, whether it was rebuilt or took the change in place), or an
    /// edge touching one of them is added, removed or re-pointed. Otherwise the
    /// loop is exactly as runaway as it was, and releasing it would only spend
    /// another full budget on the next stimulus. A released loop that still
    /// runs away is caught and paused again by the next turn.
    fn release_paused(&mut self, change: &FlowChange, changed: &[String]) {
        if self.paused.is_empty() {
            return;
        }
        let reshaped = change.removed.iter().any(|id| self.paused.contains(id.as_str()))
            || changed.iter().any(|id| self.paused.contains(id.as_str()))
            || turn_budget::edges_touching(&self.paused, self.router.edges()) != self.paused_edges;
        if !reshaped {
            return;
        }
        for id in self.paused.drain() {
            self.health.runaway(&id, None);
        }
        self.paused_edges.clear();
    }

    /// Gate stale events, branch internal/hardware callbacks, echo `set_value`
    /// on the source, route, and dispatch. Ported from the desktop
    /// `FlowExecutor::process_event`.
    fn process_event(&mut self, event: &ComponentEvent, out: &mut Vec<u8>, reqs: &mut ScheduleRequests) {
        // Stale-event gate. sequence == 0 means "unsequenced" (component logic,
        // never stale). Only drop events carrying a non-zero sequence older than
        // the current flow version (leftover board events from an old flow).
        if event.sequence > 0 && event.sequence < self.current_sequence {
            tracing::trace!(
                run_id = self.run_seq,
                source = %event.source,
                handle = %event.source_handle,
                seq = event.sequence,
                current = self.current_sequence,
                "stale event dropped",
            );
            return;
        }

        // Internal-event branch (underscore-prefixed handle): hardware callbacks
        // (`_pin_change`/`_i2c_reply`) → typed methods, other `_method` →
        // `dispatch_internal`. Never flows through the router (source == target).
        if event.source_handle.starts_with(reserved_handles::INTERNAL_PREFIX) {
            self.dispatch_internal(&event.source, &event.source_handle, event.value.clone(), out, reqs);
            return;
        }

        // A node paused by the turn budget still runs and still shows its value,
        // but its Port emits go nowhere — that is what keeps its loop broken.
        if !self.paused.is_empty() && self.paused.contains(event.source.as_ref()) {
            return;
        }

        // Echo `set_value` on the source so a subsequent snapshot delivery
        // (aggregating target) reads the just-emitted value, not stale state.
        // Skipped when it would be a no-op, which is the common case: the
        // emitter that set this value already stored it.
        if let Some(component) = self.components.get_mut(event.source.as_ref()) {
            if component.base().value != event.value {
                component.set_value(event.value.clone());
            }
        }

        // Planned into the runtime's scratch buffer: `dispatch_to` only queues
        // what a target emits, so no second event is routed while this plan is
        // being walked.
        let mut plan = std::mem::take(&mut self.route_scratch);
        {
            let lookup = ComponentMapLookup { components: &self.components };
            self.router.route_into(event, &lookup, &mut plan);
        }
        tracing::trace!(
            run_id = self.run_seq,
            source = %event.source,
            handle = %event.source_handle,
            targets = plan.len(),
            "routed",
        );
        for call in plan.drain(..) {
            self.dispatch_to(call.target_id.as_ref(), call.target_handle.as_ref(), call.args, out, reqs);
        }
        self.route_scratch = plan;
    }

    /// Dispatch one edge-input call to a component, building its per-call
    /// [`RuntimeContext`] (board writer over the codec + this turn's buffer).
    fn dispatch_to(
        &mut self,
        id: &str,
        method: &str,
        value: ComponentValue,
        out: &mut Vec<u8>,
        reqs: &mut ScheduleRequests,
    ) {
        let mut errored = None;
        if let Some(component) = self.components.get_mut(id) {
            let mut writer = BufferBoardWriter::new(&mut self.client, out);
            let mut ctx = RuntimeContext::new(&mut writer, self.now_ms, id, reqs);
            match component.dispatch(method, value, &mut ctx) {
                Ok(()) => self.health.input_accepted(id, method),
                Err(e) => errored = Some(e),
            }
        }
        // Counted into the turn's `flow tick` wide event and emitted on the tracing
        // pipeline so it nests under the `flow_tick` span — the browser has no
        // `log` subscriber, so the old `log::warn!` here was invisible there. The
        // node's badge says which input it rejected until that input succeeds.
        if let Some(e) = errored {
            tracing::warn!(node = id, method, error = %e, "dispatch failed");
            self.tick_errors += 1;
            self.health.input_rejected(id, method, format!("Input \"{method}\" failed: {e}"));
        }
    }

    /// Deliver an internal/hardware event's `value` to its (self-)target
    /// component `id`. `handle` carries the [`reserved_handles::INTERNAL_PREFIX`].
    fn dispatch_internal(
        &mut self,
        id: &str,
        handle: &str,
        value: ComponentValue,
        out: &mut Vec<u8>,
        reqs: &mut ScheduleRequests,
    ) {
        let mut errored = None;
        if let Some(component) = self.components.get_mut(id) {
            let mut writer = BufferBoardWriter::new(&mut self.client, out);
            let mut ctx = RuntimeContext::new(&mut writer, self.now_ms, id, reqs);
            let result = match handle {
                reserved_handles::PIN_CHANGE => component
                    .as_hardware_mut()
                    .map_or(Ok(()), |hw| hw.on_pin_change(value, &mut ctx)),
                reserved_handles::I2C_REPLY => {
                    // Unmarshal the `Array` transport to raw bytes ONCE here so
                    // every I2C driver's `on_i2c_reply` receives a slice rather
                    // than re-unwrapping `ComponentValue` itself (the old clone).
                    let bytes = value.as_byte_vec();
                    component
                        .as_hardware_mut()
                        .map_or(Ok(()), |hw| hw.on_i2c_reply(&bytes, &mut ctx))
                }
                other => component.dispatch_internal(&other[1..], value, &mut ctx),
            };
            match result {
                Ok(()) => self.health.input_accepted(id, handle),
                Err(e) => errored = Some(e),
            }
        }
        if let Some(e) = errored {
            tracing::warn!(node = %id, handle = %handle, error = %e, "internal dispatch failed");
            self.tick_errors += 1;
            let what = match handle {
                reserved_handles::PIN_CHANGE => "Reading its pin".to_string(),
                reserved_handles::I2C_REPLY => "Reading its I2C device".to_string(),
                other => format!("Internal step \"{}\"", &other[1..]),
            };
            self.health.input_rejected(id, handle, format!("{what} failed: {e}"));
        }
    }

    /// Resolve the timer requests gathered in `reqs` since the last call, in
    /// the order the nodes made them, into the turn's host-facing `wakeups`
    /// and the ids of the host's timers that are no longer wanted. A schedule
    /// of an outstanding `(node, method)` replaces the prior timer.
    ///
    /// The host applies a turn's cancellations before its wakeups, so a
    /// cancellation cannot stop a timer of the same turn. A timer this turn
    /// asked for that is cancelled or re-scheduled later in the turn — in the
    /// same cascade, or in a later piece of a fed turn — is therefore
    /// withdrawn from `wakeups` and never reaches the host; only a timer an
    /// earlier turn handed over is cancelled. What the host is left holding is
    /// what it would hold had each request reached it on its own.
    ///
    /// Called once per piece of a fed turn (so once for any other turn), with
    /// the turn's one `wakeups` list.
    fn resolve_schedule(
        &mut self,
        reqs: &mut ScheduleRequests,
        wakeups: &mut Vec<Wakeup>,
        cancellations: &mut Vec<WakeupId>,
    ) {
        for request in reqs.timers.drain(..) {
            let (previous, wakeup) = match request {
                TimerRequest::Cancel { node_id, method } => {
                    (Self::take_outstanding(&mut self.outstanding, &node_id, &method), None)
                }
                TimerRequest::Schedule { node_id, method, delay_ms, due_ms } => {
                    let id = self.next_wakeup_id;
                    self.next_wakeup_id += 1;
                    // The previous timer for this `(node, method)`, if any, is
                    // replaced where it sits: a key is cloned only for a slot
                    // that does not exist yet.
                    let previous = if let Some(methods) = self.outstanding.get_mut(node_id.as_str()) {
                        match methods.get_mut(method.as_str()) {
                            Some(slot) => Some(std::mem::replace(slot, id)),
                            None => methods.insert(method.clone(), id),
                        }
                    } else {
                        self.outstanding.entry(node_id.clone()).or_default().insert(method.clone(), id);
                        None
                    };
                    (previous, Some(Wakeup { id, node_id, method, delay_ms, due_ms }))
                }
            };
            if let Some(old) = previous {
                // Ids only grow, so the turn's wakeups are in id order.
                match wakeups.binary_search_by_key(&old, |w| w.id) {
                    Ok(at) => {
                        wakeups.remove(at);
                    }
                    Err(_) => cancellations.push(old),
                }
            }
            wakeups.extend(wakeup);
        }
    }

    /// Remove one outstanding timer, pruning the node's sub-map when it empties.
    /// Takes the map rather than `&mut self` so callers keep their other borrows.
    fn take_outstanding(
        outstanding: &mut FxHashMap<String, FxHashMap<String, WakeupId>>,
        node_id: &str,
        method: &str,
    ) -> Option<WakeupId> {
        let methods = outstanding.get_mut(node_id)?;
        let id = methods.remove(method);
        if methods.is_empty() {
            outstanding.remove(node_id);
        }
        id
    }
}

impl Default for FlowRuntime {
    fn default() -> Self {
        Self::new()
    }
}

/// The catalog instance name for a node: `data.instance` if present, else the
/// node's `type`, else empty (unknown — skipped by the registry).
fn node_instance(node: &FlowNode) -> &str {
    node.data
        .get("instance")
        .and_then(serde_json::Value::as_str)
        .or(node.node_type.as_deref())
        .unwrap_or("")
}

/// Whether a component's wiring asks anything of the board or the host.
fn wires(wiring: &(Vec<ListenerWiring>, BoardWiring)) -> bool {
    !wiring.0.is_empty() || wiring.1 != BoardWiring::default()
}

/// The badge text for a node the registry could not build. The node is not
/// running at all, so the message says so first, then why.
fn build_failure_message(instance: &str, error: &RuntimeError) -> String {
    match error {
        RuntimeError::ComponentNotFound(_) if instance.is_empty() => {
            "Not running: this node has no type".to_string()
        }
        RuntimeError::ComponentNotFound(_) => {
            format!("Not running: \"{instance}\" is not a node type this runtime knows")
        }
        RuntimeError::ConfigDeserialize { source, .. } => {
            format!("Not running: its settings could not be read ({source})")
        }
        other => format!("Not running: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::component::ComponentBase;
    use std::borrow::Cow;

    // --- Tiny hand-built components (the registry that builds real nodes from
    // JSON lands in Stage 3; these exercise the executor/drain/board/inbound). --

    /// Software passthrough: `dispatch("value", v)` emits `value = v`.
    struct Passthrough {
        base: ComponentBase,
    }
    impl Component for Passthrough {
        fn base(&self) -> &ComponentBase { &self.base }
        fn base_mut(&mut self) -> &mut ComponentBase { &mut self.base }
        fn component_type(&self) -> &'static str { "Passthrough" }
        fn dispatch(&mut self, _m: &str, args: ComponentValue, _c: &mut RuntimeContext) -> Result<(), RuntimeError> {
            self.base.set_value(args);
            Ok(())
        }
    }

    /// Output: `dispatch("value", bool)` drives a digital pin.
    struct TestLed {
        base: ComponentBase,
        pin: u8,
    }
    impl Component for TestLed {
        fn base(&self) -> &ComponentBase { &self.base }
        fn base_mut(&mut self) -> &mut ComponentBase { &mut self.base }
        fn component_type(&self) -> &'static str { "TestLed" }
        fn dispatch(&mut self, _m: &str, args: ComponentValue, ctx: &mut RuntimeContext) -> Result<(), RuntimeError> {
            ctx.board().digital_write(self.pin, args.is_truthy())?;
            Ok(())
        }
    }

    /// Input: `on_pin_change` emits the bool on the `value` handle.
    struct TestSwitch {
        base: ComponentBase,
    }
    impl Component for TestSwitch {
        fn base(&self) -> &ComponentBase { &self.base }
        fn base_mut(&mut self) -> &mut ComponentBase { &mut self.base }
        fn component_type(&self) -> &'static str { "TestSwitch" }
        fn dispatch(&mut self, _m: &str, _a: ComponentValue, _c: &mut RuntimeContext) -> Result<(), RuntimeError> { Ok(()) }
        fn as_hardware_mut(&mut self) -> Option<&mut dyn HardwareComponent> { Some(self) }
    }
    impl HardwareComponent for TestSwitch {
        fn initialize(&mut self, _ctx: &mut RuntimeContext) -> Result<(), RuntimeError> { Ok(()) }
        fn on_pin_change(&mut self, value: ComponentValue, _c: &mut RuntimeContext) -> Result<(), RuntimeError> {
            self.base.emit_with_value("value", Cow::Owned(value));
            Ok(())
        }
    }

    /// Aggregating sink: records the args it last received into a shared cell
    /// the test can inspect (no downcasting needed).
    type Slot = std::rc::Rc<std::cell::RefCell<Option<ComponentValue>>>;
    struct Recorder {
        base: ComponentBase,
        last: Slot,
    }
    impl Component for Recorder {
        fn base(&self) -> &ComponentBase { &self.base }
        fn base_mut(&mut self) -> &mut ComponentBase { &mut self.base }
        fn component_type(&self) -> &'static str { "Recorder" }
        fn aggregates_inputs(&self) -> bool { true }
        fn dispatch(&mut self, _m: &str, args: ComponentValue, _c: &mut RuntimeContext) -> Result<(), RuntimeError> {
            *self.last.borrow_mut() = Some(args);
            Ok(())
        }
    }

    fn base(id: &str) -> ComponentBase {
        ComponentBase::new(id.to_string(), ComponentValue::default())
    }

    fn edge(source: &str, source_handle: &str, target: &str, target_handle: &str) -> FlowEdge {
        FlowEdge {
            id: None,
            source: source.to_string(),
            source_handle: source_handle.to_string(),
            target: target.to_string(),
            target_handle: target_handle.to_string(),
        }
    }

    #[test]
    fn external_dispatch_cascades_to_outbound_bytes() {
        let mut rt = FlowRuntime::new();
        rt.add_component("src", Box::new(Passthrough { base: base("src") }));
        rt.add_component("led", Box::new(TestLed { base: base("led"), pin: 13 }));
        rt.set_edges(vec![edge("src", "value", "led", "value")]);

        let effects = rt.dispatch("src", "value", ComponentValue::Bool(true));

        // led pin 13 driven high — the Firmata digital-write bytes are present.
        let expected = FirmataClient::new().encode_digital_write(13, true);
        assert_eq!(effects.outbound_bytes, expected, "led should have been driven high");
        // The src `value` event is surfaced to the UI; `_`-events are not.
        assert!(effects.component_events.iter().any(|e| e.source.as_ref() == "src"
            && e.source_handle.as_ref() == "value"
            && e.value == ComponentValue::Bool(true)));
    }

    #[test]
    #[tracing_test::traced_test]
    fn flow_turn_emits_the_flow_tick_wide_event() {
        // The `flow tick` wide event must fire for any turn that does work, so a
        // future refactor can't silently drop the runtime's telemetry (cf. the
        // emit-handle silent-routing class). Mirrors the cascade test above.
        let mut rt = FlowRuntime::new();
        rt.add_component("src", Box::new(Passthrough { base: base("src") }));
        rt.add_component("led", Box::new(TestLed { base: base("led"), pin: 13 }));
        rt.set_edges(vec![edge("src", "value", "led", "value")]);

        rt.dispatch("src", "value", ComponentValue::Bool(true));

        // The wide event fired, stamped with the stimulus that triggered the turn.
        assert!(logs_contain("flow tick"));
        assert!(logs_contain("dispatch"));
    }

    #[test]
    fn inject_event_routes_like_an_emit() {
        // An async cloud result (the `CloudEmitter` → host → `inject_event` path)
        // must route to downstream edges and surface to the UI just like a
        // synchronous emit from the node.
        let mut rt = FlowRuntime::new();
        rt.add_component("llm", Box::new(Passthrough { base: base("llm") }));
        rt.add_component("led", Box::new(TestLed { base: base("led"), pin: 13 }));
        rt.set_edges(vec![edge("llm", "value", "led", "value")]);

        let effects = rt.inject_event("llm", "value", ComponentValue::Bool(true));

        let expected = FirmataClient::new().encode_digital_write(13, true);
        assert_eq!(effects.outbound_bytes, expected, "downstream led should be driven high");
        assert!(effects.component_events.iter().any(|e| e.source.as_ref() == "llm"
            && e.source_handle.as_ref() == "value"
            && e.value == ComponentValue::Bool(true)));
    }

    #[test]
    fn snapshot_delivers_array_of_inputs() {
        // Drive two emitters into one aggregating recorder; the recorder must
        // receive an Array snapshot of both inputs (router's aggregate path).
        let slot: Slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let mut rt = FlowRuntime::new();
        rt.add_component("a", Box::new(Passthrough { base: base("a") }));
        rt.add_component("b", Box::new(Passthrough { base: base("b") }));
        rt.add_component("calc", Box::new(Recorder { base: base("calc"), last: slot.clone() }));
        rt.set_edges(vec![
            edge("a", "value", "calc", "value"),
            edge("b", "value", "calc", "value"),
        ]);

        // Seed b's stored value, then drive a — the snapshot must see both.
        rt.dispatch("b", "value", ComponentValue::Number(50.0));
        rt.dispatch("a", "value", ComponentValue::Number(100.0));

        let got = slot.borrow().clone().expect("calc received a value");
        match got {
            ComponentValue::Array(items) => {
                assert!(items.contains(&ComponentValue::Number(100.0)));
                assert!(items.contains(&ComponentValue::Number(50.0)));
            }
            other => panic!("expected snapshot Array, got {other:?}"),
        }
    }

    #[test]
    fn feed_bytes_routes_pin_change_to_listener_and_drives_output() {
        let mut rt = FlowRuntime::new();
        // 8 digital pins so the codec has somewhere to record port-0 writes.
        rt.seed_digital_pins(8);
        rt.add_component("sw", Box::new(TestSwitch { base: base("sw") }));
        rt.add_component("led", Box::new(TestLed { base: base("led"), pin: 13 }));
        rt.register_pin_listener(2, "sw");
        rt.set_edges(vec![edge("sw", "value", "led", "value")]);
        rt.set_sequence(1);

        // Firmata digital port-0 message: pin 2 high (0x90, mask=0b100, 0x00).
        let effects = rt.feed_bytes(&[0x90, 0x04, 0x00]);

        let expected = FirmataClient::new().encode_digital_write(13, true);
        assert_eq!(effects.outbound_bytes, expected, "pin-2 high should light the led");
    }

    /// A pin's change is a Bool or a Number by what the pin is doing now, not
    /// by what it could do: A0 (pin 14) as a digital input reports a Bool, the
    /// same pin in ANALOG mode a Number.
    #[test]
    fn pin_changes_are_typed_by_the_pins_current_mode() {
        let mut rt = FlowRuntime::new();
        rt.seed_digital_pins(20);
        rt.mark_pin_analog(14);
        rt.add_component("sw", Box::new(TestSwitch { base: base("sw") }));
        rt.register_pin_listener(14, "sw");
        rt.set_sequence(1);
        rt.client.encode_set_pin_mode(14, crate::firmata::MODE_INPUT);

        // Digital port 1, bit 6 = pin 14 high.
        let effects = rt.feed_bytes(&[0x91, 0x40, 0x00]);
        let values: Vec<_> = effects.component_events.iter().map(|e| e.value.clone()).collect();
        assert_eq!(values, vec![ComponentValue::Bool(true)], "a digital input reports a Bool");

        rt.client.encode_set_pin_mode(14, crate::firmata::MODE_ANALOG);
        let effects = rt.feed_bytes(&[0xE0, 0x10, 0x02]);
        let values: Vec<_> = effects.component_events.iter().map(|e| e.value.clone()).collect();
        assert_eq!(values, vec![ComponentValue::Number(f64::from(0x10 | (2 << 7)))], "an analog input reports a Number");
    }

    #[test]
    fn stale_pin_event_is_dropped() {
        let mut rt = FlowRuntime::new();
        rt.add_component("led", Box::new(TestLed { base: base("led"), pin: 13 }));
        rt.add_component("sw", Box::new(TestSwitch { base: base("sw") }));
        rt.set_edges(vec![edge("sw", "value", "led", "value")]);
        rt.set_sequence(5);

        // A leftover board event from flow version 3 (< current 5) must be gated.
        rt.sink.borrow_mut().push_back(ComponentEvent {
            source: Arc::from("sw"),
            source_handle: Arc::from(reserved_handles::PIN_CHANGE),
            value: ComponentValue::Bool(true),
            edge_id: None,
            sequence: 3,
        });
        let effects = rt.finish("test", Vec::new(), ScheduleRequests::default());
        assert!(effects.outbound_bytes.is_empty(), "stale event must not reach the led");
    }

    fn node(id: &str, instance: &str, data: serde_json::Value) -> FlowNode {
        crate::flow::FlowNode {
            id: id.to_string(),
            node_type: Some(instance.to_string()),
            data,
            position: crate::flow::Position { x: 0.0, y: 0.0 },
        }
    }

    #[test]
    fn update_flow_wires_real_nodes_and_cascades() {
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        rt.seed_digital_pins(20);
        rt.mark_pin_analog(2);

        // Sensor(pin 2, analog) -> Gate(and) -> Led(pin 13). Gate "true" lights it.
        let update = FlowUpdate {
            nodes: vec![
                node("sensor", "Sensor", json!({ "instance": "Sensor", "pin": "2", "type": "analog", "threshold": 1 })),
                node("gate", "Gate", json!({ "instance": "Gate", "gate": "and" })),
                node("led", "Led", json!({ "instance": "Led", "pin": 13 })),
            ],
            edges: vec![
                edge("sensor", "value", "gate", "value"),
                edge("gate", "true", "led", "true"),
            ],
        };

        // Setup must enable analog reporting for pin 2 and init the led (pin mode).
        let setup = rt.update_flow(update);
        let enable_analog = FirmataClient::new().encode_report_analog(0, true);
        assert!(
            contains(&setup.outbound_bytes, &enable_analog),
            "update_flow should enable analog reporting for the sensor pin"
        );

        // Drive a sensor reading; the gate passes and the led turns on.
        rt.sink.borrow_mut().push_back(ComponentEvent {
            source: Arc::from("sensor"),
            source_handle: Arc::from(reserved_handles::PIN_CHANGE),
            value: ComponentValue::Number(500.0),
            edge_id: None,
            sequence: rt.current_sequence,
        });
        let effects = rt.finish("test", Vec::new(), ScheduleRequests::default());

        let led_on = FirmataClient::new().encode_digital_write(13, true);
        assert!(contains(&effects.outbound_bytes, &led_on), "sensor>0 should light the led via the gate");
    }

    /// Adding a second I2C device leaves the first one polling: the new node's
    /// timer starts, the first one's is not touched, and nothing is written to
    /// the board (each first read is one interval away). Removing a device
    /// cancels its timer and leaves the other.
    #[test]
    fn adding_a_second_i2c_device_leaves_the_first_polling() {
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        rt.seed_digital_pins(20);

        let sht = node(
            "sht",
            "I2cDevice",
            json!({ "device": "custom", "address": 64, "register": 0, "readLength": 2, "freq": 100 }),
        );
        let tcs = node(
            "tcs",
            "I2cDevice",
            json!({ "device": "custom", "address": 41, "register": 180, "readLength": 8, "freq": 250 }),
        );
        let polls = |effects: &Effects| -> Vec<(String, u64)> {
            effects
                .wakeups
                .iter()
                .filter(|w| w.method == I2C_POLL_METHOD)
                .map(|w| (w.node_id.clone(), w.delay_ms))
                .collect()
        };

        let first = rt.update_flow(FlowUpdate { nodes: vec![sht.clone()], edges: vec![] });
        assert_eq!(polls(&first), vec![("sht".to_string(), 100)]);
        assert!(!contains(&first.outbound_bytes, &[0xF0, 0x76]), "no read before the first poll");

        let second = rt.update_flow(FlowUpdate { nodes: vec![sht.clone(), tcs], edges: vec![] });
        assert_eq!(polls(&second), vec![("tcs".to_string(), 250)], "each at its own interval");
        assert!(second.outbound_bytes.is_empty() && second.cancellations.is_empty());
        assert_eq!(rt.bus.i2c_polls.len(), 2);

        let third = rt.update_flow(FlowUpdate { nodes: vec![sht], edges: vec![] });
        assert!(third.outbound_bytes.is_empty(), "{:?}", third.outbound_bytes);
        assert_eq!(third.cancellations.len(), 1, "the TCS's timer, and only it");
        assert_eq!(rt.bus.i2c_polls.keys().collect::<Vec<_>>(), vec!["sht"]);

        // The SHT's poll asks for its register once, and for the next poll.
        let polled = rt.wake("sht", I2C_POLL_METHOD);
        assert_eq!(polled.outbound_bytes, FirmataClient::new().encode_i2c_read_register(0x40, 0, 2));
        assert_eq!(polls(&polled), vec![("sht".to_string(), 100)]);
    }

    /// A 20-pin board with `A0`–`A5` on pins 14–19.
    fn seed_uno(rt: &mut FlowRuntime) {
        let pins: Vec<_> = (0..20)
            .map(|p| serde_json::json!({ "pin": p, "analogChannel": if p >= 14 { p - 14 } else { -1 } }))
            .collect();
        rt.seed_pins(&serde_json::Value::Array(pins).to_string()).unwrap();
    }

    /// An update that changes nothing about the board — a node moved, an
    /// unrelated node edited — writes nothing and leaves the poll's cadence
    /// alone: the bus config is not sent again and no timer restarts.
    #[test]
    fn an_update_that_leaves_the_board_alone_writes_nothing() {
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        seed_uno(&mut rt);
        let flow = |interval: u32| FlowUpdate {
            nodes: vec![
                node("pot", "Sensor", json!({ "pin": "A0" })),
                node("dev", "I2cDevice", json!({ "address": 0x42, "register": 0, "readLength": 2, "freq": 100 })),
                node("iv", "Interval", json!({ "interval": interval })),
            ],
            edges: vec![],
        };
        let first = rt.update_flow(flow(500));
        assert!(contains(&first.outbound_bytes, &[0xF0, 0x78]));
        assert!(rt.update_flow(flow(500)).outbound_bytes.is_empty(), "the same flow again");
        let edited = rt.update_flow(flow(700));
        assert!(edited.outbound_bytes.is_empty(), "an unrelated node's setting changed");
        assert!(!edited.wakeups.iter().any(|w| w.node_id == "dev"), "the poll keeps its cadence");
    }

    /// An I2C device never touches the board's sampling interval, whatever
    /// its rate: the interval paces every analog report, and is the analog
    /// inputs' own — written once for the Sensor, and not again as the
    /// devices are polled or leave.
    #[test]
    fn no_i2c_device_moves_the_sampling_interval() {
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        seed_uno(&mut rt);
        let pot = node("pot", "Sensor", json!({ "pin": "A0" }));
        let slow = node("slow", "I2cDevice", json!({ "address": 0x42, "register": 0, "readLength": 2, "freq": 500 }));
        let fast = node("fast", "I2cDevice", json!({ "address": 0x68, "register": 0x3B, "readLength": 6, "freq": 10 }));
        let mut written = rt.update_flow(FlowUpdate { nodes: vec![pot.clone(), slow, fast], edges: vec![] }).outbound_bytes;
        written.extend(rt.wake("slow", I2C_POLL_METHOD).outbound_bytes);
        written.extend(rt.wake("fast", I2C_POLL_METHOD).outbound_bytes);
        written.extend(rt.update_flow(FlowUpdate { nodes: vec![pot], edges: vec![] }).outbound_bytes);
        let intervals: Vec<&[u8]> = written.windows(5).filter(|w| w[..2] == [0xF0, 0x7A]).collect();
        assert_eq!(intervals, [&[0xF0, 0x7A, 5, 0, 0xF7]], "one analog input's interval, once: {written:02X?}");
    }

    /// The recorded no-ACK traffic of a real board, replayed: after
    /// `NO_ACK_LIMIT` unanswered polls the read is asked for once a second,
    /// and the first full reply puts it back on its interval. The node's badge
    /// is raised once and cleared once, as without the throttle.
    #[test]
    fn a_polled_read_nothing_answers_is_slowed_to_a_probe_and_resumed() {
        use crate::firmata::fixtures::nano_i2c_no_ack_interval;
        use i2c_throttle::{NO_ACK_LIMIT, PROBE_INTERVAL_MS};
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        seed_uno(&mut rt);
        let dev = node(
            "dev",
            "I2cDevice",
            json!({ "address": 0x42, "register": 0, "readLength": 2, "output": "raw", "freq": 100 }),
        );
        rt.update_flow(FlowUpdate { nodes: vec![dev.clone()], edges: vec![] });
        let read = FirmataClient::new().encode_i2c_read_register(0x42, 0, 2);
        let next_poll = |effects: &Effects| {
            effects.wakeups.iter().find(|w| w.method == I2C_POLL_METHOD).map(|w| (w.node_id.clone(), w.delay_ms))
        };

        // Each poll asks once; the board answers with its error traffic.
        let no_ack = nano_i2c_no_ack_interval();
        let mut raised = 0;
        for poll in 1..=NO_ACK_LIMIT {
            rt.set_now(f64::from(poll) * 100.0);
            let polled = rt.wake("dev", I2C_POLL_METHOD);
            assert_eq!(polled.outbound_bytes, read);
            assert_eq!(next_poll(&polled), Some(("dev".to_string(), 100)), "poll {poll}: at its interval");
            let answered = rt.feed_bytes(&no_ack);
            raised += answered.node_diagnostics.len();
            assert!(answered.outbound_bytes.is_empty(), "a reply never writes");
            if poll == NO_ACK_LIMIT {
                assert_eq!(next_poll(&answered), Some(("dev".to_string(), PROBE_INTERVAL_MS)), "slowed to a probe");
            } else {
                assert_eq!(next_poll(&answered), None);
            }
        }
        assert_eq!(raised, 1, "one badge for the whole outage");

        // An unrelated update leaves the read throttled and its timer alone.
        let moved = rt.update_flow(FlowUpdate {
            nodes: vec![dev.clone(), node("iv", "Interval", json!({ "interval": 500 }))],
            edges: vec![],
        });
        assert!(moved.outbound_bytes.is_empty() && next_poll(&moved).is_none());

        // Each probe asks once and comes back in a second; an unanswered one
        // changes nothing.
        let probed = rt.wake("dev", I2C_POLL_METHOD);
        assert_eq!(probed.outbound_bytes, read);
        assert_eq!(next_poll(&probed), Some(("dev".to_string(), PROBE_INTERVAL_MS)));
        let unanswered = rt.feed_bytes(&no_ack);
        assert!(next_poll(&unanswered).is_none() && unanswered.node_diagnostics.is_empty());

        // The device is plugged in: the probe's full reply puts the read back
        // on its interval and clears the badge.
        rt.wake("dev", I2C_POLL_METHOD);
        let answered = rt.feed_bytes(&[0xF0, 0x77, 0x42, 0, 0, 0, 0x12, 0, 0x34, 0, 0xF7]);
        assert_eq!(next_poll(&answered), Some(("dev".to_string(), 100)));
        assert_eq!(answered.node_diagnostics.len(), 1, "the badge clears");
        assert!(answered.node_diagnostics[0].message.is_none());

        // The node leaves: a late timer asks nothing.
        rt.update_flow(FlowUpdate { nodes: vec![], edges: vec![] });
        let effects = rt.wake("dev", I2C_POLL_METHOD);
        assert!(effects.outbound_bytes.is_empty(), "{:?}", effects.outbound_bytes);
    }

    /// The recorded saturated stream of a real board — eight analog channels
    /// at a 1 ms sampling interval, a full 57600-baud link — through the
    /// runtime in read-sized chunks: every channel's Sensor keeps emitting, and
    /// the flood of input makes the runtime write nothing back (an outbound
    /// loop fed by inbound traffic is what once starved the port's reads).
    #[test]
    fn a_saturated_analog_stream_reaches_every_sensor_and_writes_nothing_back() {
        use crate::firmata::fixtures::{nano_capabilities, nano_saturated_analog_stream};
        use crate::firmata::sim::rig::SimRig;
        use serde_json::json;
        let mut detection = FirmataClient::new();
        detection.feed(&nano_capabilities());
        let mut rt = FlowRuntime::new();
        rt.seed_pins(&SimRig::pin_seed_json(&detection)).unwrap();
        let sensors: Vec<FlowNode> = (0..8)
            .map(|channel| node(&format!("a{channel}"), "Sensor", json!({ "pin": format!("A{channel}"), "threshold": 0 })))
            .collect();
        rt.update_flow(FlowUpdate { nodes: sensors, edges: vec![] });

        let mut emitted: HashMap<String, usize> = HashMap::new();
        let (mut turns, mut written) = (0, 0);
        for chunk in nano_saturated_analog_stream().chunks(64) {
            let effects = rt.feed_bytes(chunk);
            turns += 1;
            written += effects.outbound_bytes.len();
            assert!(effects.wakeups.is_empty(), "no timer is armed by input");
            for event in &effects.component_events {
                *emitted.entry(event.source.to_string()).or_default() += 1;
            }
        }
        assert_eq!(turns, 92);
        assert_eq!(written, 0, "input alone never makes the runtime write");
        for channel in 0..8 {
            let events = emitted.get(&format!("a{channel}")).copied().unwrap_or(0);
            assert!(events >= 20, "A{channel}'s Sensor emitted {events} times over a second of floating input");
        }
    }

    /// Throttling one read of an address leaves its sibling on the same
    /// address polled at its own rate, and writes nothing to the board.
    #[test]
    fn throttling_one_read_leaves_its_sibling_on_the_address_at_its_rate() {
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        seed_uno(&mut rt);
        let read = |id: &str, register: u8| {
            node(id, "I2cDevice", json!({ "address": 0x68, "register": register, "readLength": 2, "output": "raw" }))
        };
        rt.update_flow(FlowUpdate { nodes: vec![read("a", 0x3B), read("b", 0x43)], edges: vec![] });
        let short = [0xF0, 0x77, 0x68, 0, 0x43, 0, 0xF7];
        let full = [0xF0, 0x77, 0x68, 0, 0x3B, 0, 1, 0, 2, 0, 0xF7];
        let mut last = Effects::default();
        for _ in 0..i2c_throttle::NO_ACK_LIMIT {
            let effects = rt.feed_bytes(&full);
            assert!(effects.wakeups.is_empty(), "{:?}", effects.wakeups);
            last = rt.feed_bytes(&short);
        }
        assert!(last.outbound_bytes.is_empty(), "{:?}", last.outbound_bytes);
        let wakes: Vec<_> = last.wakeups.iter().map(|w| (w.node_id.as_str(), w.delay_ms)).collect();
        assert_eq!(wakes, vec![("b", i2c_throttle::PROBE_INTERVAL_MS)], "only the unanswered read slows");
    }

    #[test]
    fn same_address_replies_demux_by_register() {
        use crate::firmata::{END_SYSEX, I2C_REPLY, START_SYSEX};
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        rt.seed_digital_pins(20);

        // MPU6050 accel + gyro: one chip at 0x68, two nodes on different registers
        // (0x3B / 0x43). Raw output so each reply surfaces as a distinctive array.
        let accel = node(
            "accel",
            "I2cDevice",
            json!({ "device": "mpu6050_accel", "address": 0x68, "register": 0x3B, "readLength": 6, "output": "raw" }),
        );
        let gyro = node(
            "gyro",
            "I2cDevice",
            json!({ "device": "mpu6050_gyro", "address": 0x68, "register": 0x43, "readLength": 6, "output": "raw" }),
        );
        rt.update_flow(FlowUpdate { nodes: vec![accel, gyro], edges: vec![] });

        // Build a board I2C_REPLY sysex frame (7-bit lsb/msb pairs) for one register.
        let reply = |reg: u8, data: [u8; 6]| {
            let mut f = vec![START_SYSEX, I2C_REPLY, 0x68, 0, reg & 0x7F, reg >> 7];
            for b in data {
                f.push(b & 0x7F);
                f.push(b >> 7);
            }
            f.push(END_SYSEX);
            f
        };

        // A reply for register 0x3B must reach ONLY the accel node. Before the
        // register demux, the address-only routing handed every 0x68 reply to both
        // nodes, so the gyro node's value flipped to accel data every cycle.
        let accel_reply = rt.feed_bytes(&reply(0x3B, [1, 2, 3, 4, 5, 6]));
        assert!(
            accel_reply.component_events.iter().any(|e| &*e.source == "accel"),
            "accel node must receive its own 0x3B reply, got: {:?}",
            accel_reply.component_events
        );
        assert!(
            !accel_reply.component_events.iter().any(|e| &*e.source == "gyro"),
            "gyro node must NOT receive the accel (0x3B) reply",
        );

        // Mirror: a 0x43 reply reaches only the gyro node.
        let gyro_reply = rt.feed_bytes(&reply(0x43, [7, 8, 9, 10, 11, 12]));
        assert!(
            gyro_reply.component_events.iter().any(|e| &*e.source == "gyro"),
            "gyro node must receive its own 0x43 reply, got: {:?}",
            gyro_reply.component_events
        );
        assert!(
            !gyro_reply.component_events.iter().any(|e| &*e.source == "accel"),
            "accel node must NOT receive the gyro (0x43) reply",
        );
    }

    #[test]
    fn short_i2c_reply_raises_then_clears_node_diagnostic() {
        use crate::firmata::{END_SYSEX, I2C_REPLY, START_SYSEX};
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        rt.seed_digital_pins(20);

        // A TCS-shaped node: reads 8 bytes from reg 0xB4 at 0x29.
        let dev = node(
            "tcs",
            "I2cDevice",
            json!({ "device": "tcs34725", "address": 0x29, "register": 0xB4, "readLength": 8, "output": "raw" }),
        );
        rt.update_flow(FlowUpdate { nodes: vec![dev], edges: vec![] });

        let reply = |data: &[u8]| {
            // reg 0xB4 = 0x34 | (0x01 << 7)
            let mut f = vec![START_SYSEX, I2C_REPLY, 0x29, 0, 0x34, 0x01];
            for &b in data {
                f.push(b & 0x7F);
                f.push(b >> 7);
            }
            f.push(END_SYSEX);
            f
        };

        // A full 8-byte reply: value updates, no diagnostic.
        let ok = rt.feed_bytes(&reply(&[1, 2, 3, 4, 5, 6, 7, 8]));
        assert!(ok.node_diagnostics.is_empty(), "healthy read must not diagnose");
        assert!(ok.component_events.iter().any(|e| &*e.source == "tcs"));

        // An EMPTY reply (the board's NACK: `F0 77 29 00 34 01 F7`) must raise an
        // error diagnostic on the node and NOT emit a (garbage) value event.
        let nack = rt.feed_bytes(&reply(&[]));
        assert_eq!(nack.node_diagnostics.len(), 1, "NACK must diagnose once");
        let d = &nack.node_diagnostics[0];
        assert_eq!(&d.node, "tcs");
        assert!(matches!(d.level, DiagnosticLevel::Error));
        assert!(d.message.is_some(), "raise carries a message");
        assert!(
            !nack.component_events.iter().any(|e| &*e.source == "tcs"),
            "a short read must keep the last good value, not emit"
        );

        // A second NACK must NOT re-diagnose (transition-only, no spam).
        let nack2 = rt.feed_bytes(&reply(&[]));
        assert!(nack2.node_diagnostics.is_empty(), "repeat NACK must not spam");

        // Recovery: a full reply clears the diagnostic (message None).
        let recovered = rt.feed_bytes(&reply(&[8, 7, 6, 5, 4, 3, 2, 1]));
        assert_eq!(recovered.node_diagnostics.len(), 1, "recovery clears once");
        assert!(recovered.node_diagnostics[0].message.is_none(), "clear has no message");
    }

    /// The full hardware-faithful analog loop on an Uno-shaped board: seed the
    /// exact pin-table JSON the desktop detection / web session hand over
    /// (`analogChannel` 0..5 on A0..A5 = pins 14..19), apply a flow holding a
    /// Sensor on `"A0"`, and assert both wire directions — `REPORT_ANALOG` must
    /// target channel 0 (not pin/channel 14), and a raw `0xE0` frame must
    /// surface as the sensor's value event.
    #[test]
    fn uno_sensor_on_a0_end_to_end_over_the_wire() {
        use serde_json::json;
        let mut rt = FlowRuntime::new();

        let pins: Vec<serde_json::Value> = (0i64..20)
            .map(|p| {
                json!({
                    "pin": p,
                    "supportedModes": [],
                    "analogChannel": if p >= 14 { p - 14 } else { -1 },
                })
            })
            .collect();
        rt.seed_pins(&serde_json::to_string(&pins).unwrap()).unwrap();

        let update = FlowUpdate {
            nodes: vec![node(
                "pot",
                "Sensor",
                json!({ "instance": "Sensor", "pin": "A0", "type": "analog", "threshold": 1 }),
            )],
            edges: vec![],
        };
        let setup = rt.update_flow(update);

        let mode_analog = FirmataClient::new().encode_set_pin_mode(14, pin_mode::ANALOG);
        assert!(
            contains(&setup.outbound_bytes, &mode_analog),
            "setup must set pin 14 (A0) to ANALOG mode, got: {:02X?}",
            setup.outbound_bytes
        );
        let report_a0 = FirmataClient::new().encode_report_analog(0, true);
        assert!(
            contains(&setup.outbound_bytes, &report_a0),
            "setup must enable REPORT_ANALOG on channel 0, got: {:02X?}",
            setup.outbound_bytes
        );
        let wrong_channel = FirmataClient::new().encode_report_analog(14, true);
        assert!(
            !contains(&setup.outbound_bytes, &wrong_channel),
            "REPORT_ANALOG must target the channel (0), never the pin (14)"
        );

        // Inbound: a real ANALOG_MESSAGE frame, channel 0 carrying 612.
        let value = 612u16;
        let frame = [0xE0, (value & 0x7F) as u8, (value >> 7) as u8];
        let effects = rt.feed_bytes(&frame);
        assert!(
            effects
                .component_events
                .iter()
                .any(|e| &*e.source == "pot" && e.value == ComponentValue::Number(f64::from(value))),
            "analog frame must surface as the sensor's value event, got: {:?}",
            effects.component_events
        );
    }

    #[test]
    fn update_flow_diff_keeps_unchanged_nodes() {
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        rt.seed_digital_pins(20);
        let led = node("led", "Led", json!({ "instance": "Led", "pin": 13 }));
        let mk = || FlowUpdate { nodes: vec![led.clone()], edges: vec![] };

        rt.update_flow(mk());
        // Re-applying the identical flow rebuilds nothing — no setup bytes the
        // second time (the led isn't re-initialized).
        let second = rt.update_flow(mk());
        assert!(second.outbound_bytes.is_empty(), "unchanged node must not re-initialize");
    }

    /// Regression: digital reporting is per 8-pin PORT, so removing one input
    /// must not disable a port a sibling input still needs. Two buttons on port 0
    /// (pins 2 + 3); dropping pin 3 must NOT emit `REPORT_DIGITAL(port 0, off)`,
    /// or the pin-2 button goes dead — the live "button on pin 2/3 does nothing"
    /// regression after a pin was moved within the same port.
    #[test]
    fn digital_reporting_is_reconciled_per_port_not_per_pin() {
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        rt.seed_digital_pins(20);

        let btn = |id: &str, pin: i64| node(id, "Button", json!({ "instance": "Button", "pin": pin }));

        // Two buttons sharing port 0.
        rt.update_flow(FlowUpdate { nodes: vec![btn("b2", 2), btn("b3", 3)], edges: vec![] });

        // Drop the pin-3 button; pin 2 still listens on port 0.
        let after_drop = rt.update_flow(FlowUpdate { nodes: vec![btn("b2", 2)], edges: vec![] });
        let disable_port0 = FirmataClient::new().encode_report_digital(0, false);
        assert!(
            !contains(&after_drop.outbound_bytes, &disable_port0),
            "removing a sibling pin must not disable a port another pin still needs, got: {:02X?}",
            after_drop.outbound_bytes
        );

        // Sanity: once the last pin on the port goes away, the port IS disabled.
        let after_clear = rt.update_flow(FlowUpdate { nodes: vec![], edges: vec![] });
        assert!(
            contains(&after_clear.outbound_bytes, &disable_port0),
            "the port must be disabled once no pin needs it, got: {:02X?}",
            after_clear.outbound_bytes
        );
    }

    // --- Turn budget -----------------------------------------------------------

    /// Run `test` on a worker thread with a deadline, so a turn that never ends
    /// fails the test instead of hanging the suite. (The runtime is `!Send`, so
    /// the whole test body runs on the worker.)
    fn within_deadline(test: impl FnOnce() + Send + 'static) {
        use std::sync::mpsc::RecvTimeoutError;
        let (tx, rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            test();
            let _ = tx.send(());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(()) => {}
            Err(RecvTimeoutError::Timeout) => panic!("the turn never ended: the runtime is still spinning"),
            Err(RecvTimeoutError::Disconnected) => {
                if let Err(panic) = worker.join() {
                    std::panic::resume_unwind(panic);
                }
            }
        }
    }

    /// Two real Gates wired `a.true → b.value`, `b.true → a.value`. A Gate's
    /// `true` Emit always fires, so each dispatch re-triggers the other: before
    /// the turn budget this turn never ended.
    fn gate_ring() -> FlowUpdate {
        use serde_json::json;
        FlowUpdate {
            nodes: vec![
                node("a", "Gate", json!({ "gate": "or" })),
                node("b", "Gate", json!({ "gate": "or" })),
                node("led", "Led", json!({ "pin": 13 })),
            ],
            edges: vec![
                edge("a", "true", "b", "value"),
                edge("b", "true", "a", "value"),
                // Hangs off the loop; must not be blamed for it.
                edge("b", "value", "led", "true"),
            ],
        }
    }

    fn badge<'a>(effects: &'a Effects, node: &str) -> Option<&'a NodeDiagnostic> {
        effects.node_diagnostics.iter().rev().find(|d| d.node == node)
    }

    #[test]
    fn a_runaway_loop_ends_the_turn_and_pauses_the_loop() {
        within_deadline(|| {
            let mut rt = FlowRuntime::new();
            rt.seed_digital_pins(20);
            rt.update_flow(gate_ring());

            let effects = rt.dispatch("a", "value", ComponentValue::Bool(true));

            // The turn returned (within the deadline), and the work it did
            // before the budget still applies: the LED hanging off the loop was
            // driven and its event surfaced.
            let led_on = FirmataClient::new().encode_digital_write(13, true);
            assert!(contains(&effects.outbound_bytes, &led_on), "the LED off the loop must be driven");
            assert!(effects.component_events.iter().any(|e| &*e.source == "b" && &*e.source_handle == "value"));
            // And the loop is attributed.
            for id in ["a", "b"] {
                let d = badge(&effects, id).unwrap_or_else(|| panic!("{id} must carry a badge"));
                assert!(matches!(d.level, DiagnosticLevel::Error));
                assert!(d.message.as_deref().is_some_and(|m| m.contains("loop")), "{d:?}");
            }
            assert!(badge(&effects, "led").is_none(), "a node fed by the loop is not part of it");

            // The runtime is alive, and the paused loop no longer spins: the
            // next stimulus is one short turn with no new diagnostics.
            let again = rt.dispatch("a", "value", ComponentValue::Bool(true));
            assert!(again.component_events.len() < 10, "paused loop re-spun: {}", again.component_events.len());
            assert!(again.node_diagnostics.is_empty());
            let led = rt.dispatch("led", "value", ComponentValue::Bool(true));
            assert!(!led.outbound_bytes.is_empty(), "the rest of the flow keeps running");
        });
    }

    #[test]
    fn a_paused_loop_resumes_only_when_the_loop_changes() {
        within_deadline(|| {
            let mut rt = FlowRuntime::new();
            rt.seed_digital_pins(20);
            rt.update_flow(gate_ring());
            rt.dispatch("a", "value", ComponentValue::Bool(true));

            // An update that leaves the loop as it was (a node dragged, say)
            // keeps it paused: no clear, and no second runaway turn.
            let same = rt.update_flow(gate_ring());
            assert!(same.node_diagnostics.is_empty(), "{:?}", same.node_diagnostics);
            let poke = rt.dispatch("a", "value", ComponentValue::Bool(true));
            assert!(poke.component_events.len() < 10);

            // Cutting the loop releases both nodes and clears their badges.
            let mut cut = gate_ring();
            cut.edges.retain(|e| !(e.source == "b" && e.source_handle == "true"));
            let released = rt.update_flow(cut);
            for id in ["a", "b"] {
                let d = badge(&released, id).unwrap_or_else(|| panic!("{id} must be cleared"));
                assert!(d.message.is_none(), "{d:?}");
            }
            // And the now-acyclic flow routes again.
            let routed = rt.dispatch("a", "value", ComponentValue::Bool(true));
            assert!(routed.component_events.iter().any(|e| &*e.source == "b"), "b must hear a again");
        });
    }

    #[test]
    fn a_long_acyclic_chain_stays_under_the_budget() {
        // 2 000 Gates in a line: 2 events each (`value` + `true`), far deeper
        // than any real flow, still well inside the budget.
        use serde_json::json;
        within_deadline(|| {
            let n = 2_000;
            let id = |i: usize| format!("g{i}");
            let mut rt = FlowRuntime::new();
            rt.update_flow(FlowUpdate {
                nodes: (0..n).map(|i| node(&id(i), "Gate", json!({ "gate": "or" }))).collect(),
                edges: (1..n).map(|i| edge(&id(i - 1), "true", &id(i), "value")).collect(),
            });
            let effects = rt.dispatch("g0", "value", ComponentValue::Bool(true));
            assert!(effects.node_diagnostics.is_empty(), "nothing in a chain is a loop");
            let last = id(n - 1);
            assert!(effects.component_events.iter().any(|e| *e.source == *last && &*e.source_handle == "true"));
        });
    }

    /// 14 Gate diamonds in a row (43 nodes, no cycle): `t{i}` feeds `l{i}` and
    /// `r{i}`, both feed `t{i+1}`. Each Gate fires `true` once per input it
    /// receives, so events double per level and blow the budget.
    fn diamond_chain(levels: usize) -> FlowUpdate {
        use serde_json::json;
        let gate = |id: String| node(&id, "Gate", json!({ "gate": "or" }));
        let mut nodes = vec![gate("t0".into())];
        let mut edges = Vec::new();
        for i in 0..levels {
            let (t, l, r, next) = (format!("t{i}"), format!("l{i}"), format!("r{i}"), format!("t{}", i + 1));
            nodes.extend([gate(l.clone()), gate(r.clone()), gate(next.clone())]);
            edges.extend([
                edge(&t, "true", &l, "value"),
                edge(&t, "true", &r, "value"),
                edge(&l, "true", &next, "value"),
                edge(&r, "true", &next, "value"),
            ]);
        }
        FlowUpdate { nodes, edges }
    }

    #[test]
    fn a_turn_that_runs_long_without_a_loop_warns_and_pauses_nothing() {
        within_deadline(|| {
            let mut rt = FlowRuntime::new();
            rt.update_flow(diamond_chain(14));

            let effects = rt.dispatch("t0", "value", ComponentValue::Bool(true));
            assert!(rt.paused.is_empty(), "an acyclic flow must never be paused as a loop");
            let warned: Vec<_> = effects.node_diagnostics.iter().filter(|d| d.message.is_some()).collect();
            assert_eq!(warned.len(), 1, "{:?}", effects.node_diagnostics);
            assert!(matches!(warned[0].level, DiagnosticLevel::Warning));
            assert!(warned[0].message.as_deref().is_some_and(|m| m.contains("fans out")), "{warned:?}");
            assert!(!warned[0].message.as_deref().is_some_and(|m| m.contains("loop")));

            // Nothing is cut: the first level still routes on the next stimulus.
            let again = rt.dispatch("t0", "value", ComponentValue::Bool(true));
            assert!(again.component_events.iter().any(|e| &*e.source == "l0"));

            // The next flow update clears the warning.
            let updated = rt.update_flow(diamond_chain(14));
            let node = &warned[0].node;
            assert!(badge(&updated, node).is_some_and(|d| d.message.is_none()), "{:?}", updated.node_diagnostics);
        });
    }

    #[test]
    fn a_ring_longer_than_the_trace_tail_is_paused_whole_and_released_by_any_cut() {
        use serde_json::json;
        within_deadline(|| {
            let n = 300;
            let id = |i: usize| format!("g{i}");
            let ring = |cut: Option<usize>| FlowUpdate {
                nodes: (0..n).map(|i| node(&id(i), "Gate", json!({ "gate": "or" }))).collect(),
                edges: (0..n)
                    .filter(|&i| Some(i) != cut)
                    .map(|i| edge(&id(i), "true", &id((i + 1) % n), "value"))
                    .collect(),
            };
            let mut rt = FlowRuntime::new();
            rt.update_flow(ring(None));

            let tripped = rt.dispatch("g0", "value", ComponentValue::Bool(true));
            assert_eq!(rt.paused.len(), n, "the whole ring is the loop, not only the traced tail");
            assert_eq!(tripped.node_diagnostics.iter().filter(|d| d.message.is_some()).count(), n);

            // Cut far from where the budget ran out: every node is released.
            let released = rt.update_flow(ring(Some(250)));
            assert!(rt.paused.is_empty());
            assert_eq!(released.node_diagnostics.iter().filter(|d| d.message.is_none()).count(), n);

            // And the now-open chain runs to its end without tripping.
            let routed = rt.dispatch("g0", "value", ComponentValue::Bool(true));
            assert!(routed.node_diagnostics.is_empty());
            assert!(routed.component_events.iter().any(|e| &*e.source == "g250"));
        });
    }

    // --- Node health ---------------------------------------------------------

    #[test]
    fn a_node_whose_config_does_not_deserialize_carries_a_badge_until_fixed() {
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        let broken = rt.update_flow(FlowUpdate {
            nodes: vec![node("g", "Gate", json!({ "gate": "maybe" }))],
            edges: vec![],
        });
        let d = badge(&broken, "g").expect("a node that did not build must say so");
        assert!(matches!(d.level, DiagnosticLevel::Error));
        assert!(d.message.as_deref().is_some_and(|m| m.starts_with("Not running")), "{d:?}");

        // Re-sent unchanged (every update retries the build): no repeat badge.
        let retry = rt.update_flow(FlowUpdate {
            nodes: vec![node("g", "Gate", json!({ "gate": "maybe" }))],
            edges: vec![],
        });
        assert!(retry.node_diagnostics.is_empty());

        let fixed = rt.update_flow(FlowUpdate {
            nodes: vec![node("g", "Gate", json!({ "gate": "and" }))],
            edges: vec![],
        });
        assert!(badge(&fixed, "g").is_some_and(|d| d.message.is_none()), "building clears the badge");
    }

    #[test]
    fn an_unknown_node_type_carries_a_badge_cleared_when_it_leaves_the_flow() {
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        let unknown = rt.update_flow(FlowUpdate { nodes: vec![node("x", "Teleporter", json!({}))], edges: vec![] });
        let d = badge(&unknown, "x").expect("an unknown type must be attributed");
        assert!(d.message.as_deref().is_some_and(|m| m.contains("Teleporter")), "{d:?}");

        // It never built, so it is not a component — removal must still clear.
        let gone = rt.update_flow(FlowUpdate { nodes: vec![], edges: vec![] });
        assert!(badge(&gone, "x").is_some_and(|d| d.message.is_none()));
    }

    /// A node whose start fails when `data.fail` is true, and which raises its
    /// own warning on start when `data.own` is true.
    struct FailingStart {
        base: ComponentBase,
        fail: bool,
        own: bool,
    }
    impl Component for FailingStart {
        fn base(&self) -> &ComponentBase { &self.base }
        fn base_mut(&mut self) -> &mut ComponentBase { &mut self.base }
        fn component_type(&self) -> &'static str { "FailingStart" }
        fn dispatch(&mut self, _m: &str, _a: ComponentValue, _c: &mut RuntimeContext) -> Result<(), RuntimeError> { Ok(()) }
        fn on_start(&mut self, ctx: &mut RuntimeContext) -> Result<(), RuntimeError> {
            if self.own {
                ctx.report_diagnostic(DiagnosticLevel::Warning, "own");
            }
            if self.fail { Err(RuntimeError::ComponentError("no".into())) } else { Ok(()) }
        }
    }

    fn runtime_with_failing_start() -> FlowRuntime {
        let mut rt = FlowRuntime::new();
        rt.registry.register_test_factory(
            "FailingStart",
            Box::new(|id, data| {
                let flag = |key: &str| data.get(key).and_then(serde_json::Value::as_bool).unwrap_or(false);
                Ok(Box::new(FailingStart {
                    base: ComponentBase::new(id, ComponentValue::default()),
                    fail: flag("fail"),
                    own: flag("own"),
                }))
            }),
        );
        rt
    }

    #[test]
    fn a_node_whose_start_fails_carries_a_badge_until_it_rebuilds_fine() {
        use serde_json::json;
        let mut rt = runtime_with_failing_start();
        let failed = rt.update_flow(FlowUpdate {
            nodes: vec![node("s", "FailingStart", json!({ "fail": true }))],
            edges: vec![],
        });
        let d = badge(&failed, "s").expect("a failed start must be attributed");
        assert!(d.message.as_deref().is_some_and(|m| m.contains("Failed to start")), "{d:?}");

        let fine = rt.update_flow(FlowUpdate {
            nodes: vec![node("s", "FailingStart", json!({ "fail": false }))],
            edges: vec![],
        });
        assert!(badge(&fine, "s").is_some_and(|d| d.message.is_none()));
    }

    #[test]
    fn a_rejected_input_warns_once_and_clears_when_its_edge_is_removed() {
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        // An edge into a handle the Gate does not have (a dangling handle).
        let flow = |edges| FlowUpdate {
            nodes: vec![
                node("src", "Gate", json!({ "gate": "or" })),
                node("g", "Gate", json!({ "gate": "or" })),
            ],
            edges,
        };
        rt.update_flow(flow(vec![edge("src", "true", "g", "nope")]));

        let first = rt.dispatch("src", "value", ComponentValue::Bool(true));
        let d = badge(&first, "g").expect("a rejected input must be attributed");
        assert!(matches!(d.level, DiagnosticLevel::Warning));
        assert!(d.message.as_deref().is_some_and(|m| m.contains("\"nope\"")), "{d:?}");

        let second = rt.dispatch("src", "value", ComponentValue::Bool(true));
        assert!(second.node_diagnostics.is_empty(), "the same rejection must not spam");

        let fixed = rt.update_flow(flow(vec![edge("src", "true", "g", "value")]));
        assert!(badge(&fixed, "g").is_some_and(|d| d.message.is_none()), "removing the bad edge clears it");
    }

    #[test]
    fn edges_to_nodes_not_in_the_flow_are_dropped() {
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        let effects = rt.update_flow(FlowUpdate {
            nodes: vec![node("a", "Gate", json!({ "gate": "or" }))],
            edges: vec![edge("a", "true", "ghost", "value"), edge("ghost", "true", "a", "value")],
        });
        assert!(rt.router.edges().next().is_none(), "dangling edges must not reach the router");
        assert!(effects.node_diagnostics.is_empty(), "the user cannot see or delete them, so no badge");
    }

    #[test]
    fn node_and_runtime_diagnostics_carry_their_origin_and_clear_only_their_own() {
        // The review scenario: an I2C device reports its own NACK error, a bad
        // edge makes the runtime warn about a rejected input on the same node,
        // and deleting the edge clears the runtime's warning. That clear is
        // tagged `Runtime`, so it cannot wipe the node's NACK — which the device
        // will never re-raise while it stays faulted.
        use crate::firmata::{END_SYSEX, I2C_REPLY, START_SYSEX};
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        rt.seed_digital_pins(20);
        let flow = |edges| FlowUpdate {
            nodes: vec![
                node("src", "Gate", json!({ "gate": "or" })),
                node(
                    "tcs",
                    "I2cDevice",
                    json!({ "device": "tcs34725", "address": 0x29, "register": 0xB4, "readLength": 8, "output": "raw" }),
                ),
            ],
            edges,
        };
        rt.update_flow(flow(vec![edge("src", "true", "tcs", "nope")]));

        let nack = rt.feed_bytes(&[START_SYSEX, I2C_REPLY, 0x29, 0, 0x34, 0x01, END_SYSEX]);
        let own = badge(&nack, "tcs").expect("the device reports its NACK");
        assert_eq!(own.origin, DiagnosticOrigin::Node);
        assert!(matches!(own.level, DiagnosticLevel::Error));

        let rejected = rt.dispatch("src", "value", ComponentValue::Bool(true));
        let warn = badge(&rejected, "tcs").expect("the runtime reports the rejected input");
        assert_eq!(warn.origin, DiagnosticOrigin::Runtime);
        assert!(matches!(warn.level, DiagnosticLevel::Warning));

        let fixed = rt.update_flow(flow(vec![]));
        let clears: Vec<_> = fixed.node_diagnostics.iter().filter(|d| d.node == "tcs").collect();
        assert_eq!(clears.len(), 1, "{clears:?}");
        assert!(clears[0].message.is_none());
        assert_eq!(clears[0].origin, DiagnosticOrigin::Runtime, "the runtime clears only its own");
    }

    // --- One timer asked for more than once in one cascade ----------------------
    //
    // A turn's timer requests are applied by the host as one batch,
    // cancellations before wakeups. What it is left holding must be what it
    // would hold had each request reached it on its own, in the order the
    // nodes made them.

    /// `arm` schedules its `_t` wakeup, any other port cancels it; the wakeup
    /// emits `fired`.
    pub(in crate::runtime) struct TestTimer {
        pub(in crate::runtime) base: ComponentBase,
    }

    impl Component for TestTimer {
        fn base(&self) -> &ComponentBase { &self.base }
        fn base_mut(&mut self) -> &mut ComponentBase { &mut self.base }
        fn component_type(&self) -> &'static str { "TestTimer" }
        fn dispatch(&mut self, method: &str, _a: ComponentValue, ctx: &mut RuntimeContext) -> Result<(), RuntimeError> {
            match method {
                "arm" => ctx.schedule_wakeup("_t", 100),
                _ => ctx.cancel_wakeup("_t"),
            }
            Ok(())
        }
        fn dispatch_internal(&mut self, _m: &str, _v: ComponentValue, _c: &mut RuntimeContext) -> Result<(), RuntimeError> {
            self.base.emit("fired");
            Ok(())
        }
    }

    /// The timers a host has armed after applying each of `turns` in the
    /// canonical order (cancel before arm) — what is left ticking.
    pub(in crate::runtime) fn armed_after(turns: &[&Effects]) -> Vec<Wakeup> {
        let mut armed: Vec<Wakeup> = Vec::new();
        for effects in turns {
            armed.retain(|w| !effects.cancellations.contains(&w.id));
            armed.extend(effects.wakeups.iter().cloned());
        }
        armed
    }

    /// A timer `d` that hears `steps` one after the other in a single cascade:
    /// `src` drives the first, and each relay down the chain the next.
    fn timer_hearing(steps: &[&str]) -> FlowRuntime {
        let mut rt = FlowRuntime::new();
        rt.add_component("d", Box::new(TestTimer { base: base("d") }));
        let mut edges = Vec::new();
        let mut from = "src".to_string();
        for (at, step) in steps.iter().enumerate() {
            rt.add_component(&from, Box::new(Passthrough { base: base(&from) }));
            edges.push(edge(&from, "value", "d", step));
            if at + 1 < steps.len() {
                let relay = format!("relay-{at}");
                edges.push(edge(&from, "value", &relay, "value"));
                from = relay;
            }
        }
        rt.set_edges(edges);
        rt
    }

    /// Run the cascade of [`timer_hearing`]: a new value into `src`.
    fn cascade(rt: &mut FlowRuntime, value: f64) -> Effects {
        rt.dispatch("src", "value", ComponentValue::Number(value))
    }

    /// Every armed timer elapses: how often `node` emits `handle` for it.
    fn fires(rt: &mut FlowRuntime, armed: &[Wakeup], node: &str, handle: &str) -> usize {
        armed
            .iter()
            .map(|wakeup| {
                rt.wake(&wakeup.node_id, &wakeup.method)
                    .component_events
                    .iter()
                    .filter(|e| e.source.as_ref() == node && e.source_handle.as_ref() == handle)
                    .count()
            })
            .sum()
    }

    #[test]
    fn a_timer_scheduled_twice_in_one_cascade_is_left_armed_once() {
        let mut rt = timer_hearing(&["arm", "arm"]);

        let turn = cascade(&mut rt, 1.0);

        let armed = armed_after(&[&turn]);
        assert_eq!(armed.len(), 1, "{turn:?}");
        assert!(turn.cancellations.is_empty(), "nothing the host holds was cancelled: {turn:?}");
        // The runtime agrees with the host about which timer is left.
        let disarmed = rt.dispatch("d", "disarm", ComponentValue::default());
        assert_eq!(disarmed.cancellations, vec![armed[0].id]);
    }

    #[test]
    fn a_timer_scheduled_twice_in_one_cascade_wakes_its_node_once() {
        let mut rt = timer_hearing(&["arm", "arm"]);

        let turn = cascade(&mut rt, 1.0);

        assert_eq!(fires(&mut rt, &armed_after(&[&turn]), "d", "fired"), 1, "{turn:?}");
    }

    #[test]
    fn a_timer_scheduled_then_cancelled_in_one_cascade_is_not_left_armed() {
        let mut rt = timer_hearing(&["arm", "disarm"]);

        let turn = cascade(&mut rt, 1.0);

        assert!(armed_after(&[&turn]).is_empty(), "{turn:?}");
        assert!(turn.cancellations.is_empty(), "{turn:?}");
        // The runtime agrees with the host: there is nothing left to cancel.
        let disarmed = rt.dispatch("d", "disarm", ComponentValue::default());
        assert!(disarmed.cancellations.is_empty(), "{disarmed:?}");
    }

    #[test]
    fn a_running_timer_rescheduled_then_cancelled_in_one_cascade_is_stopped() {
        let mut rt = timer_hearing(&["arm", "disarm"]);
        let before = rt.dispatch("d", "arm", ComponentValue::default());

        let turn = cascade(&mut rt, 1.0);

        assert!(armed_after(&[&before, &turn]).is_empty(), "{turn:?}");
        let disarmed = rt.dispatch("d", "disarm", ComponentValue::default());
        assert!(disarmed.cancellations.is_empty(), "{disarmed:?}");
    }

    #[test]
    fn a_running_timer_cancelled_then_scheduled_in_one_cascade_is_left_armed_once() {
        let mut rt = timer_hearing(&["disarm", "arm"]);
        let before = rt.dispatch("d", "arm", ComponentValue::default());

        let turn = cascade(&mut rt, 1.0);

        let armed = armed_after(&[&before, &turn]);
        assert_eq!(armed.len(), 1, "{turn:?}");
        assert_ne!(armed[0].id, before.wakeups[0].id, "the earlier timer is the one cancelled");
        let disarmed = rt.dispatch("d", "disarm", ComponentValue::default());
        assert_eq!(disarmed.cancellations, vec![armed[0].id]);
    }

    #[test]
    fn a_timer_scheduled_cancelled_and_scheduled_again_in_one_cascade_is_left_armed_once() {
        let mut rt = timer_hearing(&["arm", "disarm", "arm"]);
        let before = rt.dispatch("d", "arm", ComponentValue::default());

        let turn = cascade(&mut rt, 1.0);

        let armed = armed_after(&[&before, &turn]);
        assert_eq!(armed.len(), 1, "{turn:?}");
        assert_eq!(turn.cancellations, vec![before.wakeups[0].id], "the running timer, once: {turn:?}");
        let disarmed = rt.dispatch("d", "disarm", ComponentValue::default());
        assert_eq!(disarmed.cancellations, vec![armed[0].id]);
        assert_eq!(fires(&mut rt, &armed, "d", "fired"), 1);
    }

    #[test]
    fn a_timer_scheduled_and_cancelled_over_and_over_in_one_cascade_reaches_the_host_as_one_cancellation() {
        // The timer that was running is the only one the host ever hears of.
        let mut rt = timer_hearing(&["arm", "disarm", "arm", "disarm"]);
        let before = rt.dispatch("d", "arm", ComponentValue::default());

        let turn = cascade(&mut rt, 1.0);

        assert!(turn.wakeups.is_empty(), "{turn:?}");
        assert_eq!(turn.cancellations, vec![before.wakeups[0].id]);
    }

    /// A key that reaches `target`'s `port` twice in one cascade: once
    /// straight from the Hotkey and once through a Gate.
    fn key_reaching_twice(target: FlowNode, port: &str) -> FlowRuntime {
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        let edges = vec![
            edge("hk", "true", &target.id, port),
            edge("hk", "true", "gate", "value"),
            edge("gate", "true", &target.id, port),
        ];
        rt.update_flow(FlowUpdate {
            nodes: vec![
                node("hk", "Hotkey", json!({ "accelerator": "x" })),
                node("gate", "Gate", json!({ "gate": "or" })),
                target,
            ],
            edges,
        });
        rt
    }

    #[test]
    fn a_delay_triggered_twice_in_one_cascade_emits_once() {
        use serde_json::json;
        let delay = node("delay", "Delay", json!({ "delay": 500, "forgetPrevious": true }));
        let mut rt = key_reaching_twice(delay, "trigger");

        let pressed = rt.dispatch_key_event("x", true);

        let armed = armed_after(&[&pressed]);
        assert_eq!(armed.len(), 1, "{pressed:?}");
        assert_eq!(fires(&mut rt, &armed, "delay", "event"), 1);
    }

    /// A Delay that keeps every trigger holds both, behind the one wakeup it
    /// arms for the oldest.
    #[test]
    fn a_queueing_delay_triggered_twice_in_one_cascade_emits_twice_from_one_timer() {
        use serde_json::json;
        let delay = node("delay", "Delay", json!({ "delay": 500, "forgetPrevious": false }));
        let mut rt = key_reaching_twice(delay, "trigger");

        let pressed = rt.dispatch_key_event("x", true);

        let armed = armed_after(&[&pressed]);
        assert_eq!(armed.len(), 1, "{pressed:?}");
        rt.set_now(500.0);
        assert_eq!(fires(&mut rt, &armed, "delay", "event"), 2);
    }

    #[test]
    fn an_interval_started_twice_in_one_cascade_ticks_once_per_period() {
        use serde_json::json;
        let interval = node("every", "Interval", json!({ "interval": 500, "autoStart": false }));
        let mut rt = key_reaching_twice(interval, "start");

        let pressed = rt.dispatch_key_event("x", true);

        // Each tick arms the next one: a second timer would tick alongside the
        // first for as long as the interval runs.
        let armed = armed_after(&[&pressed]);
        assert_eq!(armed.len(), 1, "{pressed:?}");
        let ticked = rt.wake(&armed[0].node_id, &armed[0].method);
        assert_eq!(ticked.wakeups.len(), 1, "{ticked:?}");
        assert!(ticked.cancellations.is_empty(), "{ticked:?}");
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
    }

    impl FlowRuntime {
        /// Test helper: give the codec `n` plain digital pins so inbound digital
        /// messages have a pin table to land in.
        fn seed_digital_pins(&mut self, n: usize) {
            let caps = vec![crate::firmata::PinCaps::default(); n];
            self.client.set_profile(crate::firmata::PinProfile::new(caps));
        }

        /// Test helper: mark a seeded pin as analog (channels numbered in pin
        /// order) so analog reporting encodes.
        fn mark_pin_analog(&mut self, pin: usize) {
            let mut infos = self.client.profile.pin_infos();
            let Some(info) = infos.get_mut(pin) else { return };
            info.analog_channel = 0;
            let mut channel = 0;
            for info in &mut infos {
                if info.analog_channel >= 0 {
                    info.analog_channel = channel;
                    channel += 1;
                }
            }
            self.client.profile = crate::firmata::PinProfile::from_pin_infos(&infos);
        }
    }

    // --- Periodic timers keep their cadence ----------------------------------

    /// The delay of the one wakeup a turn asked for.
    fn rearmed(effects: &Effects) -> u64 {
        assert_eq!(effects.wakeups.len(), 1, "{:?}", effects.wakeups);
        effects.wakeups[0].delay_ms
    }

    #[test]
    fn an_interval_ticks_on_multiples_of_its_period_however_late_the_host_is() {
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        rt.set_now(1000.0);
        let start = rt.update_flow(FlowUpdate {
            nodes: vec![node("iv", "Interval", json!({ "interval": 100, "autoStart": true }))],
            edges: vec![],
        });
        assert_eq!(rearmed(&start), 100);

        // 3 ms late: the next wakeup is 3 ms shorter, so tick 2 is at 200.
        rt.set_now(1103.0);
        let tick = rt.wake("iv", "_tick");
        assert_eq!(rearmed(&tick), 97);
        assert_eq!(tick.component_events[0].value, ComponentValue::Number(103.0), "the elapsed time is the real one");

        rt.set_now(1200.0);
        assert_eq!(rearmed(&rt.wake("iv", "_tick")), 100);

        // The host stalled past ticks 3 and 4: one event, and the timer is
        // back on its ticks with the next — no burst to catch up.
        rt.set_now(1460.0);
        let late = rt.wake("iv", "_tick");
        assert_eq!(late.component_events.len(), 1);
        assert_eq!(rearmed(&late), 140);
    }

    #[test]
    fn an_oscillator_samples_on_multiples_of_its_sample_period() {
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        let start = rt.update_flow(FlowUpdate {
            nodes: vec![node("osc", "Oscillator", json!({ "waveform": "sinus", "period": 1000 }))],
            edges: vec![],
        });
        assert_eq!(rearmed(&start), 16);
        rt.set_now(16.0);
        assert_eq!(rearmed(&rt.wake("osc", "_tick")), 16);
        rt.set_now(35.5);
        assert_eq!(rearmed(&rt.wake("osc", "_tick")), 13, "sample 3 is due at 48");
    }

    // --- A changed node that takes its settings in place ---------------------

    fn sinus(amplitude: f64, period: f64, elapsed: f64) -> f64 {
        amplitude * (elapsed * 2.0 * std::f64::consts::PI / period).sin()
    }

    fn sample(effects: &Effects) -> f64 {
        effects.component_events[0].value.as_number().expect("a number")
    }

    #[test]
    fn an_oscillator_whose_wave_changes_keeps_running_from_its_start() {
        use serde_json::json;
        let osc = |amplitude: f64| {
            node("osc", "Oscillator", json!({ "waveform": "sinus", "period": 1000, "amplitude": amplitude }))
        };
        let mut rt = FlowRuntime::new();
        rt.update_flow(FlowUpdate { nodes: vec![osc(1.0)], edges: vec![] });
        rt.set_now(16.0);
        assert!((sample(&rt.wake("osc", "_tick")) - sinus(1.0, 1000.0, 16.0)).abs() < 1e-12);

        // The amplitude is edited 100 ms in. The node is not started again:
        // no new wakeup, and its pending one is not cancelled.
        rt.set_now(100.0);
        let edited = rt.update_flow(FlowUpdate { nodes: vec![osc(2.0)], edges: vec![] });
        assert!(edited.wakeups.is_empty() && edited.cancellations.is_empty(), "{edited:?}");

        // The next sample is the new wave at the time since the first start.
        rt.set_now(250.0);
        let next = rt.wake("osc", "_tick");
        assert!((sample(&next) - sinus(2.0, 1000.0, 250.0)).abs() < 1e-12, "{next:?}");
        assert_eq!(next.wakeups.len(), 1, "and it goes on ticking");
    }

    #[test]
    fn an_oscillator_whose_auto_start_changes_is_built_again() {
        use serde_json::json;
        let osc = |auto_start: bool| node("osc", "Oscillator", json!({ "autoStart": auto_start }));
        let mut rt = FlowRuntime::new();
        let stopped = rt.update_flow(FlowUpdate { nodes: vec![osc(false)], edges: vec![] });
        assert_eq!(stopped.wakeups.len(), 0);
        let started = rt.update_flow(FlowUpdate { nodes: vec![osc(true)], edges: vec![] });
        assert_eq!(started.wakeups.len(), 1, "the new node starts itself");
    }

    #[test]
    fn a_counter_whose_data_changes_keeps_its_count() {
        use serde_json::json;
        let counter = |label: &str| node("c", "Counter", json!({ "label": label }));
        let mut rt = FlowRuntime::new();
        rt.update_flow(FlowUpdate { nodes: vec![counter("a")], edges: vec![] });
        rt.dispatch("c", "increment", ComponentValue::Number(0.0));
        rt.dispatch("c", "increment", ComponentValue::Number(0.0));

        rt.update_flow(FlowUpdate { nodes: vec![counter("b")], edges: vec![] });
        let third = rt.dispatch("c", "increment", ComponentValue::Number(0.0));
        assert_eq!(third.component_events[0].value, ComponentValue::Number(3.0));
    }

    #[test]
    fn a_smooth_whose_attenuation_changes_keeps_its_running_value() {
        use serde_json::json;
        let smooth = |data: serde_json::Value| node("s", "Smooth", data);
        let value = |effects: &Effects| effects.component_events[0].value.as_number().unwrap();
        let mut rt = FlowRuntime::new();
        rt.update_flow(FlowUpdate { nodes: vec![smooth(json!({ "attenuation": 0.5 }))], edges: vec![] });
        assert!((value(&rt.dispatch("s", "value", ComponentValue::Number(100.0))) - 100.0).abs() < 1e-12);

        // In place: the next sample is blended with the 100 held, by the new factor.
        rt.update_flow(FlowUpdate { nodes: vec![smooth(json!({ "attenuation": 0.75 }))], edges: vec![] });
        assert!((value(&rt.dispatch("s", "value", ComponentValue::Number(0.0))) - 75.0).abs() < 1e-12);

        // Another type holds other state: the node is built again and the
        // first sample is its whole window.
        rt.update_flow(FlowUpdate { nodes: vec![smooth(json!({ "type": "movingAverage" }))], edges: vec![] });
        assert!((value(&rt.dispatch("s", "value", ComponentValue::Number(8.0))) - 8.0).abs() < 1e-12);
    }

    #[test]
    fn a_smooth_window_cut_in_place_keeps_its_newest_samples() {
        use serde_json::json;
        let smooth = |window: u64| node("s", "Smooth", json!({ "type": "movingAverage", "windowSize": window }));
        let value = |effects: &Effects| effects.component_events[0].value.as_number().unwrap();
        let mut rt = FlowRuntime::new();
        rt.update_flow(FlowUpdate { nodes: vec![smooth(4)], edges: vec![] });
        for sample in [1.0, 2.0, 3.0, 4.0] {
            rt.dispatch("s", "value", ComponentValue::Number(sample));
        }
        rt.update_flow(FlowUpdate { nodes: vec![smooth(2)], edges: vec![] });
        // The window held [3, 4]; 5 pushes 3 out.
        assert!((value(&rt.dispatch("s", "value", ComponentValue::Number(5.0))) - 4.5).abs() < 1e-12);
    }

    #[test]
    fn a_node_whose_type_changes_under_its_id_is_built_again() {
        use serde_json::json;
        let mut rt = FlowRuntime::new();
        rt.update_flow(FlowUpdate { nodes: vec![node("n", "Counter", json!({}))], edges: vec![] });
        rt.dispatch("n", "increment", ComponentValue::Number(0.0));

        // An Oscillator's data is one a Counter could read; it is still not a Counter.
        let swapped = rt.update_flow(FlowUpdate {
            nodes: vec![node("n", "Oscillator", json!({ "autoStart": true }))],
            edges: vec![],
        });
        assert_eq!(swapped.wakeups.len(), 1, "the Oscillator was built and started");
        assert_eq!(rt.components.get("n").map(|c| c.component_type()), Some("Oscillator"));
    }

    #[test]
    fn a_node_that_cannot_take_a_change_in_place_starts_from_nothing() {
        // The default: a Delay whose settings change is built again and starts
        // empty (ADR-0043 D3).
        use serde_json::json;
        let delay = |ms: u64| node("d", "Delay", json!({ "delay": ms }));
        let mut rt = FlowRuntime::new();
        rt.update_flow(FlowUpdate { nodes: vec![delay(100)], edges: vec![] });
        rt.dispatch("d", "trigger", ComponentValue::Number(1.0));
        rt.update_flow(FlowUpdate { nodes: vec![delay(200)], edges: vec![] });
        rt.set_now(100.0);
        assert!(rt.wake("d", "_tick").component_events.is_empty(), "the pending trigger went with the old Delay");
    }

    #[test]
    fn an_update_with_the_same_edges_keeps_routing_and_a_changed_edge_reroutes() {
        use serde_json::json;
        let nodes = || {
            vec![
                node("c", "Counter", json!({})),
                node("a", "Counter", json!({})),
                node("b", "Counter", json!({})),
            ]
        };
        let counted = |effects: &Effects, id: &str| effects.component_events.iter().any(|e| e.source.as_ref() == id);
        let mut rt = FlowRuntime::new();
        rt.update_flow(FlowUpdate { nodes: nodes(), edges: vec![edge("c", "value", "a", "increment")] });
        rt.update_flow(FlowUpdate { nodes: nodes(), edges: vec![edge("c", "value", "a", "increment")] });
        let same = rt.dispatch("c", "increment", ComponentValue::Number(0.0));
        assert!(counted(&same, "a") && !counted(&same, "b"));

        rt.update_flow(FlowUpdate { nodes: nodes(), edges: vec![edge("c", "value", "b", "increment")] });
        let moved = rt.dispatch("c", "increment", ComponentValue::Number(0.0));
        assert!(counted(&moved, "b") && !counted(&moved, "a"));
    }
}
