//! The `Component` trait, the `ComponentBase` helper, and the hardware
//! extension trait — the sans-IO core versions.
//!
//! Differences from the desktop runtime, by design:
//! - **Emit goes to a `VecDeque`, not a channel.** `ComponentBase` holds an
//!   [`EventSink`] (`Rc<RefCell<VecDeque<…>>>`); `send` pushes onto it and the
//!   executor drains it to completion synchronously. No tokio, no thread.
//! - **Board + clock + scheduler arrive per-dispatch via [`RuntimeContext`].**
//!   `dispatch`, the internal callback, and the hardware callbacks all take
//!   `&mut RuntimeContext` instead of nodes holding an `Arc<BoardHandle>`.
//! - **No `Send + Sync` bound.** The core is single-threaded (`Rc`); the desktop
//!   host confines it to one owner thread.

use crate::firmata::PinProfile;
use crate::runtime::context::RuntimeContext;
use crate::runtime::error::RuntimeError;
use crate::runtime::value::{ComponentEvent, ComponentValue};
use crate::runtime::wiring::{BoardWiring, ListenerWiring, SubscriberWiring};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::Arc;

/// Shared queue every component emits into; the executor drains it to
/// completion each turn. Single-threaded, so `Rc<RefCell<…>>` not `Arc<Mutex>`.
pub type EventSink = Rc<RefCell<VecDeque<ComponentEvent>>>;

/// Trait that all flow components implement.
///
/// Lifecycle: `build` (concrete fn) → `set_sink` (wire the emit queue) →
/// `HardwareComponent::initialize` (hardware only, when the board connects) →
/// `dispatch` (edge inputs) → `destroy`.
pub trait Component {
    /// Declared **Port** names — the closed set of edge-input handles this
    /// impl's [`dispatch`](Component::dispatch) accepts. Default empty.
    #[must_use]
    fn ports() -> &'static [&'static str]
    where
        Self: Sized,
    {
        &[]
    }

    /// Declared **Emit** names — the closed set of edge-output handles
    /// (`source_handle`) this impl may emit on. The symmetric counterpart of
    /// [`ports`](Component::ports). Mirrored to `node-components.json
    /// impls[].emits[]` and asserted equal by the Catalog Parity Guard
    /// (ADR-0007). Includes [`ComponentBase::VALUE_HANDLE`] for any impl that
    /// emits via [`ComponentBase::set_value`]. Excludes `_`-prefixed Internal
    /// Event / wakeup names. Default empty.
    #[must_use]
    fn emits() -> &'static [&'static str]
    where
        Self: Sized,
    {
        &[]
    }

    /// Reference to the shared [`ComponentBase`].
    fn base(&self) -> &ComponentBase;

    /// Mutable reference to the shared [`ComponentBase`].
    fn base_mut(&mut self) -> &mut ComponentBase;

    /// Type name for logging/debugging (e.g. "Led", "Button").
    fn component_type(&self) -> &'static str;

    /// Handle a method call from a flow edge or external command.
    fn dispatch(
        &mut self,
        method: &str,
        args: ComponentValue,
        ctx: &mut RuntimeContext,
    ) -> Result<(), RuntimeError>;

    /// Handle an **Internal Event** — a self-routed method delivered by the
    /// executor when this component emitted an event whose `source_handle`
    /// started with `_` (e.g. a timer wakeup). Never reachable from a flow edge.
    fn dispatch_internal(
        &mut self,
        _method: &str,
        _value: ComponentValue,
        _ctx: &mut RuntimeContext,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    /// Called once by `update_flow` right after this component is built (after
    /// `HardwareComponent::initialize`, before edges are live but within the
    /// same turn, so emitted events drain against the new graph). The sans-IO
    /// replacement for the desktop's "auto-start on `set_event_sender`": a
    /// `Constant` emits its value here; an auto-start `Interval` schedules its
    /// first wakeup here. Default no-op.
    fn on_start(&mut self, _ctx: &mut RuntimeContext) -> Result<(), RuntimeError> {
        Ok(())
    }

    /// Take the node's changed `data` without being built again, keeping what
    /// the component holds (an Oscillator its phase, a Counter its count).
    /// Called by `update_flow` for a node whose `data` changed; `true` means
    /// the component now runs on `data` and stays, with no `on_start`. The
    /// default `false` — and a `false` from a component that cannot take this
    /// change in place, or cannot read `data` — has it destroyed and built
    /// fresh from `data`, which starts from nothing.
    fn reconfigure(&mut self, _data: &serde_json::Value) -> bool {
        false
    }

    /// Unique identifier for this component instance.
    fn id(&self) -> &str {
        &self.base().id
    }

    /// Current value of the component.
    fn value(&self) -> ComponentValue {
        self.base().value.clone()
    }

    /// Set the component's value directly (no event emission — use
    /// `base_mut().set_value()` to emit).
    fn set_value(&mut self, value: ComponentValue) {
        self.base_mut().value = value;
    }

    /// Wire up the emit queue; called by the registry after construction.
    fn set_sink(&mut self, sink: EventSink) {
        self.base_mut().sink = Some(sink);
    }

    /// Hardware classifier. `Some(self)` for [`HardwareComponent`] impls so the
    /// runtime calls `initialize` / callbacks only on components that need a board.
    fn as_hardware_mut(&mut self) -> Option<&mut dyn HardwareComponent> {
        None
    }

    /// Cleanup resources when the component is removed. Default no-op.
    fn destroy(&mut self) {}

    /// Whether this component aggregates multiple inputs on a handle. When true,
    /// the executor collects all input values and passes them as an array.
    fn aggregates_inputs(&self) -> bool {
        false
    }

    /// Called when a raw message arrives for this component: a broker payload
    /// on `topic` (MQTT, topic-aware), or a MIDI message from the host port
    /// named `topic`.
    fn receive_raw_message(&mut self, _topic: &str, _payload: &[u8]) {}

    /// Static wiring this component needs once constructed: pin/I2C/key/MIDI
    /// listeners.
    fn listener_wiring(&self) -> Vec<ListenerWiring> {
        Vec::new()
    }

    /// Async subscriptions this component requests against an MQTT broker.
    fn subscriber_wiring(&self) -> Vec<SubscriberWiring> {
        Vec::new()
    }

    /// Board-wide reconcile votes this component contributes — the desired
    /// sampling interval, I2C read-delay, and continuous read, each targeting a
    /// single global Firmata setting the runtime reconciles across all components
    /// ([`BoardWiring`]). Default is no preference. Overridden only by hardware
    /// components that stream over I2C.
    fn board_wiring(&self) -> BoardWiring {
        BoardWiring::default()
    }
}

/// Extension trait for components that need board access at runtime.
///
/// The runtime invokes `initialize` once when the board connects (and again on
/// reconnect). Hardware Callbacks (`on_pin_change`, `on_i2c_reply`) are
/// delivered by the runtime's inbound path, never via [`Component::dispatch`].
pub trait HardwareComponent: Component {
    /// Learn the connected board's pins. Called once, right after the node is
    /// built and before its wiring is read or [`initialize`](Self::initialize)
    /// runs, so a node that names a pin by label (`"A0"`) resolves it against
    /// the real board here, and one that needs a capability (PWM) asks here.
    /// An empty profile means no board has been described.
    fn bind_pins(&mut self, _pins: &PinProfile) {}

    /// Acquire pin modes, reporting toggles, or I/O state against the board.
    fn initialize(&mut self, ctx: &mut RuntimeContext) -> Result<(), RuntimeError>;

    /// Re-drive `last` — the value this node held before the board rebooted
    /// under a live session — on the freshly built, freshly initialized node.
    /// Called once, right after `initialize`, when the runtime re-applies the
    /// flow to a board that re-announced itself. Implement it only where driving
    /// the old output again is safe without knowing why the board reset (a
    /// plain digital or PWM output); the default leaves the initialized state.
    /// Must not emit: the node's value did not change as far as the flow knows.
    ///
    /// Only called when [`restores_output`](Self::restores_output) says it
    /// would re-drive `last`.
    fn restore_output(
        &mut self,
        _last: &ComponentValue,
        _ctx: &mut RuntimeContext,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    /// Whether [`restore_output`](Self::restore_output) would drive something
    /// for `last` (an LED that was lit, a relay that was open). A board that
    /// keeps resetting holds exactly these outputs at the safe state.
    fn restores_output(&self, _last: &ComponentValue) -> bool {
        false
    }

    /// Pin-change Hardware Callback for a registered `DigitalPin` / `AnalogPin`.
    /// `value` is `Bool` for digital pins, `Number` (raw u16 as f64) for analog.
    fn on_pin_change(
        &mut self,
        _value: ComponentValue,
        _ctx: &mut RuntimeContext,
    ) -> Result<(), RuntimeError> {
        Ok(())
    }

    /// I²C-reply Hardware Callback for a registered `I2cAddress`. `bytes` are the
    /// raw reply bytes: the runtime unmarshals the `Array` transport once at the
    /// dispatch site ([`ComponentValue::as_byte_vec`]) so every driver decodes
    /// straight from the slice instead of re-unwrapping `ComponentValue` itself.
    fn on_i2c_reply(&mut self, _bytes: &[u8], _ctx: &mut RuntimeContext) -> Result<(), RuntimeError> {
        Ok(())
    }
}

/// Base implementation helper carried by every component.
pub struct ComponentBase {
    pub id: Arc<str>,
    pub value: ComponentValue,
    /// The shared emit queue. `None` until the registry calls `set_sink`.
    pub sink: Option<EventSink>,
    /// One `Arc<str>` per Emit handle this component has used. An impl's Emit
    /// set is closed and compile-checked (ADR-0007, [`Component::emits`]), so
    /// this stays at that set's size — a handful of entries — and every emit
    /// after the first on a handle clones the `Arc` instead of allocating a
    /// fresh one at sample rate.
    handles: RefCell<Vec<Arc<str>>>,
}

impl ComponentBase {
    /// The implicit **Emit** handle fired by [`set_value`](Self::set_value) when
    /// the value changes. Centralized here so every value-emitting node lists the
    /// same constant in its `Component::emits()` rather than a bare `"value"`
    /// literal. See CONTEXT.md § Emit and ADR-0007.
    pub const VALUE_HANDLE: &'static str = "value";

    #[must_use]
    pub fn new(id: String, initial_value: ComponentValue) -> Self {
        Self {
            id: Arc::from(id),
            value: initial_value,
            sink: None,
            handles: RefCell::new(Vec::new()),
        }
    }

    /// Set the value and automatically emit a [`VALUE_HANDLE`](Self::VALUE_HANDLE)
    /// event if it changed.
    pub fn set_value(&mut self, value: ComponentValue) {
        if self.value != value {
            self.value = value;
            self.emit(Self::VALUE_HANDLE);
        }
    }

    /// Emit an event carrying the component's current value on `handle`.
    ///
    /// Always fires. Edge handles like `true`/`false`/`hold`/`event` are
    /// momentary triggers whose value is constant per handle, so value-deduping
    /// here would let them fire once and then silently swallow every later edge
    /// (the "button true/false stops working after the first press" bug).
    /// State-level dedup belongs to [`Self::set_value`], which only emits
    /// `"value"` when the value actually changes.
    pub fn emit(&mut self, handle: &str) {
        self.send(handle, Cow::Borrowed(&self.value));
    }

    /// Emit an event carrying a custom `value` on `handle`. Always fires; see
    /// [`Self::emit`] for why edge handles must not be value-deduped.
    pub fn emit_with_value(&mut self, handle: &str, value: Cow<'_, ComponentValue>) {
        self.send(handle, value);
    }

    /// Push the event onto the shared emit queue. The executor drains it.
    fn send(&self, handle: &str, value: Cow<'_, ComponentValue>) {
        if let Some(sink) = &self.sink {
            sink.borrow_mut().push_back(ComponentEvent {
                source: Arc::clone(&self.id),
                source_handle: self.interned(handle),
                value: value.into_owned(),
                edge_id: None,
                sequence: 0,
            });
        }
    }

    /// The `Arc<str>` for `handle`, allocated once per component per handle and
    /// cloned on every later emit. Linear scan: the list is one entry per Emit
    /// handle the impl declares.
    fn interned(&self, handle: &str) -> Arc<str> {
        let mut handles = self.handles.borrow_mut();
        if let Some(cached) = handles.iter().find(|h| &***h == handle) {
            return Arc::clone(cached);
        }
        let interned: Arc<str> = Arc::from(handle);
        handles.push(Arc::clone(&interned));
        interned
    }
}

/// Catalog factory contract used by the registry. Phase-1 core drops the
/// desktop's `Deps`/`FromServices` projection (no cloud services in the browser
/// build): a component is built from its deserialized config alone. Cloud nodes,
/// when they land behind the `cloud` feature, will carry their own service
/// handles.
pub trait ComponentBuilder: Component + Sized + 'static {
    /// The deserialized configuration shape declared by this component.
    /// `Serialize` so the Catalog Parity Guard can read back what a `data`
    /// resolved to (`ComponentRegistry::resolved_config`).
    type Config: serde::de::DeserializeOwned + serde::Serialize;

    /// Construct the component from its config.
    fn build(id: String, config: Self::Config) -> Result<Self, RuntimeError>;
}
