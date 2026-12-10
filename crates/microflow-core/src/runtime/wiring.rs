//! Per-impl wiring spec returned from `Component::listener_wiring()` /
//! `Component::board_wiring()` / `Component::subscriber_wiring()`. These are pure
//! data (no network deps), so all kinds live here ungated; the cloud *nodes* that
//! emit `SubscriberWiring` are what the `cloud` feature gates, not the type.
//!
//! Three kinds, one discipline — a component *describes* what it needs as a value;
//! the runtime *acts* (CONTEXT.md § Wiring):
//! - [`ListenerWiring`] — sync in-process listeners (pin / I2C address / hotkey /
//!   MIDI input).
//! - [`BoardWiring`] — board-wide reconcile votes (I2C read-delay) and the
//!   I2C read a component polls. Gathered and reconciled centrally by
//!   `FlowRuntime::update_flow` via [`crate::runtime::reconcile`].
//! - [`SubscriberWiring`] — async broker subscriptions.

/// An input a component listens for once constructed: board input the runtime
/// decodes itself (pin, I2C), or host input a **Runtime Host** hands over
/// (hotkey, MIDI — see [`crate::runtime::host_input`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListenerWiring {
    /// Digital pin reporting. Component receives `on_pin_change` on bool transitions.
    DigitalPin { pin: u8 },
    /// Analog pin reporting. Component receives `on_pin_change` when value drift >= threshold.
    AnalogPin { pin: u8, threshold: u16 },
    /// I2C device by 7-bit address + the register it streams. Component receives
    /// `on_i2c_reply` for replies whose register matches, so two nodes on one
    /// address reading different registers (e.g. an MPU6050 accel 0x3B + gyro
    /// 0x43) each get only their own bytes instead of both.
    I2cAddress { address: u8, register: u8 },
    /// Keyboard hotkey. Stored lowercased to match dispatch lookup.
    HotKey { accelerator: String },
    /// Host MIDI input. `device_name` filters the host's port names (a
    /// case-insensitive substring, "" = every device); the component receives
    /// each raw message from a port that passes it via `receive_raw_message`.
    /// No one-owner-per-port reconcile: several components listening to one
    /// device all receive its messages (unlike a broker topic).
    MidiInput { device_name: String },
}

/// One register read of an I2C device: `(address, register, length)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct I2cRead {
    pub address: u8,
    pub register: u8,
    pub length: u8,
}

/// A read the runtime asks the board for once every `interval_ms`, with a
/// read-once `I2C_REQUEST` on the engine clock (see
/// [`crate::runtime::i2c_throttle`] for a device that does not answer). Each
/// device keeps its own rate: the board's sampling interval, which paces the
/// analog reports, is not involved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct I2cPoll {
    pub read: I2cRead,
    pub interval_ms: u32,
}

/// Board-wide votes and board work a component contributes, gathered from
/// every component and reconciled together
/// ([`crate::runtime::reconcile::plan_board`]):
/// - `i2c_read_delay_us` → a **single global Firmata setting** (`I2C_CONFIG`),
///   reconciled to the **MAX** vote, so the longest conversion sets the
///   shared read-delay.
/// - `i2c_poll` → a read the runtime polls on this component's behalf, at its
///   own interval.
///
/// Default is "no preference on anything" — the vote a non-streaming component
/// casts (which is most of them).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BoardWiring {
    /// Desired I2C read-delay (µs) — the gap the board waits between writing a
    /// device's register and reading it back (no-hold SHT2x/HTU21 need it).
    pub i2c_read_delay_us: Option<u32>,
    /// The read this component polls, if any.
    pub i2c_poll: Option<I2cPoll>,
    /// The fastest I2C bus clock (kHz) this component's device takes, if it
    /// is on the bus and known. The bus runs at 400 kHz only when every node
    /// with an I2C listener says it takes 400 (and the firmware can set it).
    pub i2c_clock_khz: Option<u16>,
}

/// Async, broker-dependent subscription a component requests against an MQTT
/// broker. Applied by the host's cloud layer; the trait method itself is sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubscriberWiring {
    /// Subscribe to `topic`; broker payload routes back to the component (payload only).
    Plain { broker_id: String, topic: String },
    /// Subscribe to `topic`; broker (topic, payload) routes back via `receive_raw_message`.
    TopicAware { broker_id: String, topic: String },
    /// Subscribe to `topic`; payload echoed to the frontend only — no per-component routing.
    DisplayEcho { broker_id: String, topic: String },
}

impl SubscriberWiring {
    #[must_use]
    pub fn broker_id(&self) -> &str {
        match self {
            SubscriberWiring::Plain { broker_id, .. }
            | SubscriberWiring::TopicAware { broker_id, .. }
            | SubscriberWiring::DisplayEcho { broker_id, .. } => broker_id,
        }
    }

    #[must_use]
    pub fn topic(&self) -> &str {
        match self {
            SubscriberWiring::Plain { topic, .. }
            | SubscriberWiring::TopicAware { topic, .. }
            | SubscriberWiring::DisplayEcho { topic, .. } => topic,
        }
    }
}
