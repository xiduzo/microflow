//! Board reconcile planner — the outbound-setup twin of [`FlowRouter`].
//!
//! [`FlowRouter`](crate::runtime::FlowRouter) is the seam for one *inbound* event's
//! fanout; this module is the seam for one `update_flow`'s *outbound* board setup.
//! Given the previous board state and the wiring the live components want this
//! turn, [`plan_board`] returns a [`BoardPlan`] — the ordered board operations to
//! emit, and the I2C polls to start and stop — as a **pure value**.
//! `FlowRuntime::update_flow` does nothing but gather the inputs, call
//! `plan_board`, encode the plan onto the wire and arm the polls' timers; every
//! protocol quirk of board setup (the digital per-PORT diff, the MAX-vote fold
//! of the I2C read-delay) lives here, in one deep module, testable without a
//! board or a runtime.
//!
//! The plan is split into two phases because per-node `HardwareComponent::initialize`
//! (device power-on writes) must run *between* them: a device is configured before
//! it is first read.
//! - **setup** (before init): reporting *off*, I2C bus config.
//! - **arm** (after init): reporting *on*.
//!
//! I2C devices are not streamed by the board. Firmata's continuous reads all
//! run on the board's one sampling interval, the interval that also paces every
//! analog report, so one slow sensor would slow every analog input. Instead the
//! runtime polls each device with a read-once request on its own interval (an
//! engine-clock timer per polling node, `FlowRuntime::poll_i2c`), and the
//! sampling interval belongs to the analog inputs alone. The plan names the
//! polls that start (new, or a changed read or interval) and stop; a poll that
//! did not change keeps its timer and its cadence.
//!
//! The sampling interval is how old an analog value can be when it reaches the
//! flow, so the plan sets it as short as the link carries
//! ([`analog_sampling_interval_ms`]): 5 ms for one analog input, longer as
//! more of them share the link, and the firmware's 19 ms from four up and
//! with none. It is written in the arm phase, ahead of the reporting it paces.
//!
//! The plan is a **diff**: the bus config is written, and a poll restarted,
//! only when it differs from what the board already holds ([`AppliedBus`]). An
//! update that changes nothing about the board — a node moved, an unrelated
//! setting edited — writes nothing and leaves every poll on its cadence.
//!
//! Reporting is switched on only after `initialize` has put each pin in the mode
//! it reports in, because `StandardFirmata` answers an enable at once:
//! `REPORT_DIGITAL` with the port masked to its *input* pins, so a port enabled
//! first reports every new input as LOW (a pull-up button reads that as a press
//! at every flow start); `REPORT_ANALOG` with an `analogRead` of a pin that may
//! still be a driven output from the previous flow. Every "configure, then
//! read" pair follows the same rule: the I2C bus config (setup) precedes the
//! first poll, which is one interval after the arm phase.

use crate::runtime::board::BoardWriter;
use crate::runtime::host_input::fold_device_name;
use crate::runtime::wiring::{BoardWiring, I2cPoll, ListenerWiring};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

/// The desired board configuration gathered from the live components this turn.
/// Built by `update_flow` while it walks `listener_wiring()` / `board_wiring()`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DesiredBoard {
    /// pin → `is_analog` wanted this turn (the reporting set).
    pub report: HashMap<u8, bool>,
    /// Whether any component registered an I2C listener (⇒ enable the bus even if
    /// nothing is polled, e.g. a command/response PN532).
    pub has_i2c_listeners: bool,
    /// MAX I2C read-delay vote (µs) across components, if any no-hold sensor needs one.
    pub max_i2c_delay_us: Option<u32>,
    /// The reads to poll this turn, by the node they are polled for.
    pub i2c_polls: BTreeMap<String, I2cPoll>,
    /// Whether every node with an I2C listener takes a 400 kHz bus.
    pub i2c_fast_ok: bool,
    /// The bus clock (kHz) to configure, when the firmware can set one
    /// (filled in by the runtime, which knows the firmware). `None`: the
    /// stock `I2C_CONFIG`, which leaves the clock at 100 kHz.
    pub i2c_clock_khz: Option<u16>,
}

/// The I2C bus clock (kHz) when every device on it takes fast mode.
pub const I2C_FAST_KHZ: u16 = 400;
/// The I2C bus clock (kHz) otherwise (`Wire`'s default).
pub const I2C_STANDARD_KHZ: u16 = 100;

/// The sampling interval (ms) of a board fresh from reset: `StandardFirmata`'s.
pub const FIRMWARE_SAMPLING_INTERVAL_MS: u16 = 19;

/// The shortest sampling interval (ms) the plan asks for: one analog input's.
pub const FASTEST_SAMPLING_INTERVAL_MS: u16 = 5;

/// The sampling interval (ms) for a board reporting `analog_inputs` analog
/// pins: [`FASTEST_SAMPLING_INTERVAL_MS`] for each of them, up to the
/// firmware's own.
///
/// Every reporting pin sends 3 bytes per interval, and a 57600-baud link
/// carries 5760 a second for everything the board says. Measured on a Nano
/// (CH340) as the median round trip of a query sent alongside, 4.7 ms with
/// one pin at 19 ms: one pin at 10 ms adds 0.1 ms to it and at 5 ms 0.8 ms;
/// two pins at 10 ms add 0.2 ms and at 5 ms 1.4 ms (p99 12 ms, from 8); four
/// pins at 5 ms add 3.7 ms. At 2 ms one pin's reports reach the host in clumps
/// up to 22 ms apart: later than at 19 ms. So the analog inputs together get
/// about a tenth of the link, 600 bytes/s, shared.
#[must_use]
pub fn analog_sampling_interval_ms(analog_inputs: usize) -> u16 {
    let shared = u16::try_from(analog_inputs).unwrap_or(u16::MAX).saturating_mul(FASTEST_SAMPLING_INTERVAL_MS);
    if analog_inputs == 0 {
        FIRMWARE_SAMPLING_INTERVAL_MS
    } else {
        shared.min(FIRMWARE_SAMPLING_INTERVAL_MS)
    }
}

/// The sampling interval the board should hold for `desired`.
fn wanted_sampling_interval(desired: &DesiredBoard) -> u16 {
    analog_sampling_interval_ms(desired.report.values().filter(|&&is_analog| is_analog).count())
}

/// What the runtime last put on the board beyond its reporting set — the
/// previous state [`plan_board`] diffs the desired one against. The default is
/// a board fresh from reset: no bus config, nothing polled, the firmware's
/// sampling interval.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedBus {
    /// The sampling interval (ms) the board holds.
    pub sampling_interval_ms: u16,
    /// The `I2C_CONFIG` read-delay (µs) on the board; `None` = never configured.
    pub i2c_config_delay: Option<i32>,
    /// The bus clock (kHz) that config set, if the firmware takes one.
    pub i2c_clock_khz: Option<u16>,
    /// The reads being polled, by node.
    pub i2c_polls: BTreeMap<String, I2cPoll>,
}

impl AppliedBus {
    /// What the board holds once the plan for `desired` has been written.
    #[must_use]
    pub fn after(&self, desired: &DesiredBoard) -> Self {
        Self {
            sampling_interval_ms: wanted_sampling_interval(desired),
            // A bus nothing listens on is forgotten, so the next I2C node
            // configures it again (and gets its pins back in I2C mode).
            i2c_config_delay: wanted_i2c_delay(desired),
            i2c_clock_khz: wanted_i2c_delay(desired).and(desired.i2c_clock_khz),
            i2c_polls: desired.i2c_polls.clone(),
        }
    }
}

impl Default for AppliedBus {
    fn default() -> Self {
        Self {
            sampling_interval_ms: FIRMWARE_SAMPLING_INTERVAL_MS,
            i2c_config_delay: None,
            i2c_clock_khz: None,
            i2c_polls: BTreeMap::new(),
        }
    }
}

/// I2C bus config (read-delay) if any I2C listener — done centrally, not
/// per-node, so the last node can't zero another's required delay. MAX vote; 0
/// when no no-hold sensor needs a gap.
fn wanted_i2c_delay(desired: &DesiredBoard) -> Option<i32> {
    desired
        .has_i2c_listeners
        .then(|| i32::try_from(desired.max_i2c_delay_us.unwrap_or(0)).unwrap_or(i32::MAX))
}

/// The ordered board operations one `update_flow` must emit, and the polls it
/// must start and stop. Byte fields are grouped by the two apply phases (see
/// the module docs); within a phase they encode in field order. Vecs are sorted
/// so the plan — and therefore the emitted bytes and timers — are
/// deterministic regardless of `HashMap` iteration order.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BoardPlan {
    // --- setup phase (before per-node initialize) ---
    /// Analog channels to stop reporting.
    pub analog_disable: Vec<u8>,
    /// Digital ports to stop reporting, as pin selectors (`port * 8`).
    pub digital_disable: Vec<u8>,
    /// I2C bus config with the reconciled read-delay (µs), if any I2C listener
    /// and the board does not hold it already.
    pub i2c_config_delay: Option<i32>,
    /// The bus clock (kHz) to send with that config, on firmware that takes
    /// one ([`DesiredBoard::i2c_clock_khz`]).
    pub i2c_config_clock: Option<u16>,
    // --- arm phase (after per-node initialize) ---
    /// The sampling interval (ms) to set, when the analog inputs want another
    /// than the board holds ([`analog_sampling_interval_ms`]). Ahead of the
    /// analog enables, so a new input reports on it from its first report.
    pub sampling_interval_ms: Option<u16>,
    /// Analog channels to start reporting (pin numbers; independent per channel).
    /// After initialize, so the first report reads the pin as an analog input.
    pub analog_enable: Vec<u8>,
    /// Digital ports to start reporting, as pin selectors (`port * 8`). After
    /// initialize, so the board's immediate answer reads the inputs' real level.
    pub digital_enable: Vec<u8>,
    // --- polls (timers the runtime arms after the arm phase) ---
    /// Polls to start, by node id: new ones, and ones whose read or interval
    /// changed. Each starts its cadence now; its first read is one interval away.
    pub i2c_polls_started: Vec<(String, I2cPoll)>,
    /// Nodes whose poll ended: their timers are cancelled.
    pub i2c_polls_stopped: Vec<String>,
}

/// The inbound routing tables one `update_flow` rebuilds from the live
/// components' [`ListenerWiring`]. Runtime state, not board state — the board
/// half of the same walk is the [`DesiredBoard`] gathered alongside it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ListenerTables {
    /// Pin → listening component ids (the inbound `_pin_change` routing table).
    pub pin_listeners: HashMap<u8, Vec<Arc<str>>>,
    /// I2C address → `(register, component id)` listeners.
    pub i2c_listeners: HashMap<u8, Vec<(u8, Arc<str>)>>,
    /// Hotkey accelerator (lowercased) → listening component ids, sorted.
    pub key_listeners: HashMap<String, Vec<Arc<str>>>,
    /// MIDI in-nodes as `(component id, folded device filter)`, sorted by id.
    pub midi_listeners: Vec<(Arc<str>, String)>,
}

/// Walk every live component's wiring once, splitting it into the inbound
/// routing tables and the [`DesiredBoard`] the planner reconciles.
///
/// Takes the wiring as plain data rather than the component map, so the gather
/// is testable as a value — no `Component` to construct, no runtime.
///
/// Hotkeys and MIDI are host input (`runtime::host_input`), not board input, so
/// they land in the tables and contribute nothing to the board. Their listeners
/// are kept in node-id order: host input is delivered listener by listener, so
/// the order is behaviour and must not follow the component map's iteration.
pub fn gather_wiring<'a, I>(wirings: I) -> (ListenerTables, DesiredBoard)
where
    I: IntoIterator<Item = (&'a str, Vec<ListenerWiring>, BoardWiring)>,
{
    let mut tables = ListenerTables::default();
    let mut desired = DesiredBoard::default();
    let mut report: HashMap<u8, bool> = HashMap::new();
    let mut slow_device = false;

    for (id, listeners, board) in wirings {
        let on_bus = listeners.iter().any(|w| matches!(w, ListenerWiring::I2cAddress { .. }));
        for wiring in listeners {
            match wiring {
                ListenerWiring::DigitalPin { pin } => {
                    tables.pin_listeners.entry(pin).or_default().push(Arc::from(id));
                    report.insert(pin, false);
                }
                ListenerWiring::AnalogPin { pin, .. } => {
                    tables.pin_listeners.entry(pin).or_default().push(Arc::from(id));
                    report.insert(pin, true);
                }
                ListenerWiring::I2cAddress { address, register } => {
                    tables.i2c_listeners.entry(address).or_default().push((register, Arc::from(id)));
                }
                ListenerWiring::HotKey { accelerator } => {
                    tables.key_listeners.entry(accelerator).or_default().push(Arc::from(id));
                }
                ListenerWiring::MidiInput { device_name } => {
                    tables.midi_listeners.push((Arc::from(id), fold_device_name(&device_name)));
                }
            }
        }

        // The read-delay is one board-wide setting: the longest conversion
        // sets it (reconciled to the MAX in the planner). A poll belongs to
        // its node.
        if let Some(us) = board.i2c_read_delay_us {
            desired.max_i2c_delay_us = desired.max_i2c_delay_us.max(Some(us));
        }
        if let Some(poll) = board.i2c_poll {
            desired.i2c_polls.insert(id.to_string(), poll);
        }
        if on_bus && board.i2c_clock_khz.unwrap_or(0) < I2C_FAST_KHZ {
            slow_device = true;
        }
    }

    for ids in tables.key_listeners.values_mut() {
        ids.sort();
    }
    tables.midi_listeners.sort();
    desired.has_i2c_listeners = !tables.i2c_listeners.is_empty();
    desired.i2c_fast_ok = desired.has_i2c_listeners && !slow_device;
    desired.report = report;
    (tables, desired)
}

impl BoardPlan {
    /// Emit the **setup** phase: reporting reconcile, I2C bus config. Runs
    /// *before* per-node `HardwareComponent::initialize`, so the board is
    /// configured before any device's power-on writes land.
    ///
    /// A failed op is logged and skipped rather than aborting the phase: one
    /// unusable pin must not stop the rest of the board coming up.
    pub fn encode_setup(&self, writer: &mut impl BoardWriter) {
        for &pin in &self.analog_disable {
            let _ = writer.disable_analog_reporting(pin);
        }
        for &sel in &self.digital_disable {
            let _ = writer.disable_digital_reporting(sel);
        }
        if let Some(delay) = self.i2c_config_delay {
            let sent = match self.i2c_config_clock {
                Some(khz) => writer.i2c_config_clock(delay, khz),
                None => writer.i2c_config(delay),
            };
            if let Err(e) = sent {
                log::warn!("i2c_config (read-delay {delay}us) failed: {e}");
            }
        }
    }

    /// Emit the **arm** phase: switch reporting on. Runs *after* per-node
    /// initialize, so each input pin is in its mode before it reports.
    pub fn encode_arm(&self, writer: &mut impl BoardWriter) {
        if let Some(interval) = self.sampling_interval_ms {
            if let Err(e) = writer.sampling_interval(i32::from(interval)) {
                log::warn!("sampling interval ({interval} ms) failed: {e}");
            }
        }
        for &pin in &self.analog_enable {
            // A failure here (pin not flagged analog in the seeded table) means
            // the board will never stream this pin — surface it; a silent drop
            // here cost a full debugging session.
            if let Err(e) = writer.enable_analog_reporting(pin) {
                log::warn!("enable analog reporting failed for pin {pin}: {e}");
            }
        }
        for &sel in &self.digital_enable {
            if let Err(e) = writer.enable_digital_reporting(sel) {
                log::warn!("enable digital reporting failed for selector {sel}: {e}");
            }
        }
    }
}

/// Group a reporting set's *digital* pins into the 8-pin PORTs they belong to.
/// `REPORT_DIGITAL(port)` covers pins `port*8 ..= port*8+7`, so digital reporting
/// must reconcile at PORT granularity — a port stays enabled while *any* listened
/// pin maps to it. (Reconciling per pin disabled the whole port when one sibling
/// pin vanished, silently killing the other inputs on it.)
fn digital_ports(report: &HashMap<u8, bool>) -> HashSet<u8> {
    report.iter().filter(|(_, &is_analog)| !is_analog).map(|(&pin, _)| pin / 8).collect()
}

fn sorted<T: Ord>(mut v: Vec<T>) -> Vec<T> {
    v.sort_unstable();
    v
}

/// Compute the board operations for one `update_flow` from the previous state and
/// the desired wiring. Pure: same inputs → same plan.
///
/// - `prev_report` — the reporting set currently enabled on the wire (`pin →
///   is_analog`), diffed against `desired.report`.
/// - `prev_bus` — the bus config and the polls the board already has, diffed
///   against the desired ones.
// Always called with the runtime's std `HashMap`s; generalizing an internal
// planner over hashers would be noise for zero caller benefit.
#[allow(clippy::implicit_hasher)]
#[must_use]
pub fn plan_board(prev_report: &HashMap<u8, bool>, prev_bus: &AppliedBus, desired: &DesiredBoard) -> BoardPlan {
    // Analog: independent per channel — enable newly-needed, disable gone.
    let analog_enable = sorted(
        desired
            .report
            .iter()
            .filter(|(pin, &is_analog)| is_analog && !prev_report.contains_key(pin))
            .map(|(&pin, _)| pin)
            .collect(),
    );
    let analog_disable = sorted(
        prev_report
            .iter()
            .filter(|(pin, &is_analog)| is_analog && !desired.report.contains_key(pin))
            .map(|(&pin, _)| pin)
            .collect(),
    );

    // Digital: per PORT — a port is needed while any digital pin maps to it. The
    // selector is the port's first pin (`port * 8`), which `enable_digital_reporting`
    // keys back to the port via `pin / 8`.
    let needed = digital_ports(&desired.report);
    let prev = digital_ports(prev_report);
    let digital_enable = sorted(needed.difference(&prev).map(|&p| p * 8).collect());
    let digital_disable = sorted(prev.difference(&needed).map(|&p| p * 8).collect());

    // The sampling interval, only when the board holds another.
    let wanted_interval = wanted_sampling_interval(desired);
    let sampling_interval_ms = (prev_bus.sampling_interval_ms != wanted_interval).then_some(wanted_interval);

    // The bus config, only when the board does not hold it already.
    let held = |delay: i32| prev_bus.i2c_config_delay == Some(delay) && prev_bus.i2c_clock_khz == desired.i2c_clock_khz;
    let i2c_config_delay = wanted_i2c_delay(desired).filter(|&delay| !held(delay));
    let i2c_config_clock = i2c_config_delay.and(desired.i2c_clock_khz);

    // Polls, per node: one that is as it was keeps its cadence.
    let i2c_polls_started = desired
        .i2c_polls
        .iter()
        .filter(|(id, poll)| prev_bus.i2c_polls.get(*id) != Some(poll))
        .map(|(id, &poll)| (id.clone(), poll))
        .collect();
    let i2c_polls_stopped =
        prev_bus.i2c_polls.keys().filter(|id| !desired.i2c_polls.contains_key(*id)).cloned().collect();

    BoardPlan {
        analog_disable,
        digital_disable,
        i2c_config_delay,
        i2c_config_clock,
        sampling_interval_ms,
        analog_enable,
        digital_enable,
        i2c_polls_started,
        i2c_polls_stopped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firmata::{FirmataClient, PinCaps, PinProfile};
    use crate::runtime::board::BufferBoardWriter;
    use crate::runtime::wiring::I2cRead;

    fn report(pins: &[(u8, bool)]) -> HashMap<u8, bool> {
        pins.iter().copied().collect()
    }

    /// A 20-pin board whose `analog` pins are analog inputs (channels in pin
    /// order), so `encode_setup` can resolve an analog channel the way the
    /// live codec does.
    fn client_with_analog(analog: &[u8]) -> FirmataClient {
        let mut caps = vec![PinCaps::default(); 20];
        for (channel, &pin) in analog.iter().enumerate() {
            caps[pin as usize].analog_channel = Some(channel as u8);
        }
        let mut client = FirmataClient::new();
        client.set_profile(PinProfile::new(caps));
        client
    }

    fn setup_bytes(plan: &BoardPlan, analog: &[u8]) -> Vec<u8> {
        let mut client = client_with_analog(analog);
        let mut out = Vec::new();
        plan.encode_setup(&mut BufferBoardWriter::new(&mut client, &mut out));
        out
    }

    fn arm_bytes(plan: &BoardPlan) -> Vec<u8> {
        let mut client = client_with_analog(&[14, 15]);
        let mut out = Vec::new();
        plan.encode_arm(&mut BufferBoardWriter::new(&mut client, &mut out));
        out
    }

    #[test]
    fn unchanged_flow_plans_nothing() {
        // Re-applying the same reporting set + no I2C ⇒ an all-empty plan (no bytes).
        let set = report(&[(2, false), (14, true)]);
        let desired = DesiredBoard { report: set.clone(), ..Default::default() };
        let applied = AppliedBus::default().after(&desired);
        assert_eq!(plan_board(&set, &applied, &desired), BoardPlan::default());
    }

    #[test]
    fn the_sampling_interval_is_shared_by_the_analog_inputs() {
        let intervals: Vec<u16> = (0..=5).map(analog_sampling_interval_ms).collect();
        assert_eq!(intervals, [19, 5, 10, 15, 19, 19], "none, then one to five analog inputs");
        assert_eq!(analog_sampling_interval_ms(usize::MAX), FIRMWARE_SAMPLING_INTERVAL_MS);
    }

    #[test]
    fn the_sampling_interval_is_written_when_the_analog_inputs_change_and_only_then() {
        let one = DesiredBoard { report: report(&[(14, true), (2, false)]), ..Default::default() };
        let fresh = AppliedBus::default();
        let plan = plan_board(&HashMap::new(), &fresh, &one);
        assert_eq!(plan.sampling_interval_ms, Some(5), "one analog input");
        let bytes = arm_bytes(&plan);
        let at = |needle: &[u8]| bytes.windows(needle.len()).position(|w| w == needle).expect("written");
        assert!(at(&[0xF0, 0x7A, 5, 0, 0xF7]) < at(&[0xC0, 0x01]), "ahead of the report it paces: {bytes:02X?}");

        let applied = fresh.after(&one);
        assert_eq!(plan_board(&one.report, &applied, &one).sampling_interval_ms, None, "the board holds it");

        let two = DesiredBoard { report: report(&[(14, true), (15, true)]), ..Default::default() };
        assert_eq!(plan_board(&one.report, &applied, &two).sampling_interval_ms, Some(10));

        // No analog input left: back to what a board fresh from reset holds.
        let none = DesiredBoard { report: report(&[(2, false)]), ..Default::default() };
        let plan = plan_board(&two.report, &applied.after(&two), &none);
        assert_eq!(plan.sampling_interval_ms, Some(FIRMWARE_SAMPLING_INTERVAL_MS));
        assert_eq!(applied.after(&two).after(&none), AppliedBus::default());
    }

    #[test]
    fn analog_channels_enable_and_disable_by_diff() {
        let prev = report(&[(14, true)]);
        let desired = DesiredBoard { report: report(&[(15, true)]), ..Default::default() };
        let plan = plan_board(&prev, &AppliedBus::default(), &desired);
        assert_eq!(plan.analog_enable, vec![15]);
        assert_eq!(plan.analog_disable, vec![14]);
    }

    #[test]
    fn digital_reporting_reconciles_per_port_not_per_pin() {
        // Two pins share port 0; dropping one must NOT disable the port.
        let prev = report(&[(2, false), (3, false)]);
        let desired = DesiredBoard { report: report(&[(2, false)]), ..Default::default() };
        let plan = plan_board(&prev, &AppliedBus::default(), &desired);
        assert!(plan.digital_disable.is_empty(), "sibling pin still needs the port");

        // Once the last pin on the port goes, the port IS disabled (selector 0).
        let cleared = DesiredBoard::default();
        let plan = plan_board(&prev, &AppliedBus::default(), &cleared);
        assert_eq!(plan.digital_disable, vec![0]);
    }

    #[test]
    fn i2c_config_fires_for_a_listener_even_with_no_poll() {
        // A command/response device (PN532) registers a listener but polls
        // nothing — the bus must still be enabled, at delay 0.
        let desired = DesiredBoard { has_i2c_listeners: true, ..Default::default() };
        let plan = plan_board(&HashMap::new(), &AppliedBus::default(), &desired);
        assert_eq!(plan.i2c_config_delay, Some(0));
        assert!(plan.i2c_polls_started.is_empty() && plan.i2c_polls_stopped.is_empty());
    }

    #[test]
    fn the_read_delay_reconciles_to_the_max() {
        let desired = DesiredBoard { has_i2c_listeners: true, max_i2c_delay_us: Some(16_000), ..Default::default() };
        let plan = plan_board(&HashMap::new(), &AppliedBus::default(), &desired);
        assert_eq!(plan.i2c_config_delay, Some(16_000));
    }

    fn poll(address: u8, register: u8, interval_ms: u32) -> I2cPoll {
        I2cPoll { read: I2cRead { address, register, length: 6 }, interval_ms }
    }

    fn polls(entries: &[(&str, I2cPoll)]) -> BTreeMap<String, I2cPoll> {
        entries.iter().map(|(id, p)| ((*id).to_string(), *p)).collect()
    }

    fn bus(entries: &[(&str, I2cPoll)]) -> AppliedBus {
        AppliedBus { i2c_config_delay: Some(0), i2c_clock_khz: None, i2c_polls: polls(entries), ..Default::default() }
    }

    fn wanting(entries: &[(&str, I2cPoll)]) -> DesiredBoard {
        DesiredBoard { has_i2c_listeners: !entries.is_empty(), i2c_polls: polls(entries), ..Default::default() }
    }

    #[test]
    fn a_fresh_board_starts_every_poll_and_configures_the_bus() {
        let desired = wanting(&[("accel", poll(0x68, 0x3B, 100)), ("gyro", poll(0x68, 0x43, 20))]);
        let plan = plan_board(&HashMap::new(), &AppliedBus::default(), &desired);
        assert_eq!(plan.i2c_config_delay, Some(0));
        assert_eq!(
            plan.i2c_polls_started,
            vec![("accel".to_string(), poll(0x68, 0x3B, 100)), ("gyro".to_string(), poll(0x68, 0x43, 20))],
            "each device at its own interval, sorted by node"
        );
        assert!(plan.i2c_polls_stopped.is_empty(), "{:?}", plan.i2c_polls_stopped);
    }

    #[test]
    fn an_unchanged_poll_keeps_its_cadence() {
        // The same polls, the same bus config: nothing restarts, nothing is
        // written, so an unrelated edit does not shift a device's reads.
        let entries = [("a", poll(0x40, 0, 100)), ("b", poll(0x68, 0x3B, 50))];
        let plan = plan_board(&HashMap::new(), &bus(&entries), &wanting(&entries));
        assert_eq!(plan, BoardPlan::default());
        assert!(arm_bytes(&plan).is_empty() && setup_bytes(&plan, &[]).is_empty());
    }

    #[test]
    fn only_the_poll_that_changed_restarts() {
        let prev = bus(&[("a", poll(0x40, 0, 100)), ("b", poll(0x68, 0x3B, 100))]);
        // b's interval changes; a is as it was; c joins.
        let desired = wanting(&[("a", poll(0x40, 0, 100)), ("b", poll(0x68, 0x3B, 20)), ("c", poll(0x29, 0x14, 200))]);
        let plan = plan_board(&HashMap::new(), &prev, &desired);
        assert_eq!(
            plan.i2c_polls_started,
            vec![("b".to_string(), poll(0x68, 0x3B, 20)), ("c".to_string(), poll(0x29, 0x14, 200))]
        );
        assert!(plan.i2c_polls_stopped.is_empty(), "{:?}", plan.i2c_polls_stopped);
        assert_eq!(plan.i2c_config_delay, None, "the bus config did not change");
    }

    #[test]
    fn a_poll_whose_node_left_stops() {
        let prev = bus(&[("a", poll(0x40, 0, 100)), ("b", poll(0x68, 0x3B, 100))]);
        let plan = plan_board(&HashMap::new(), &prev, &wanting(&[("b", poll(0x68, 0x3B, 100))]));
        assert_eq!(plan.i2c_polls_stopped, vec!["a".to_string()]);
        assert!(plan.i2c_polls_started.is_empty(), "{:?}", plan.i2c_polls_started);
        let next = prev.after(&wanting(&[("b", poll(0x68, 0x3B, 100))]));
        assert_eq!(next.i2c_polls.len(), 1);
    }

    /// The board's one sampling interval paces the analog reports; no I2C
    /// device touches it, whatever its rate. It follows the analog inputs.
    #[test]
    fn no_poll_rate_ever_reaches_the_sampling_interval() {
        let desired = DesiredBoard {
            report: report(&[(14, true)]),
            ..wanting(&[("slow", poll(0x40, 0, 500)), ("fast", poll(0x68, 0x3B, 10))])
        };
        let plan = plan_board(&HashMap::new(), &AppliedBus::default(), &desired);
        assert_eq!(plan.sampling_interval_ms, Some(analog_sampling_interval_ms(1)), "the one analog input's");

        let no_analog = wanting(&[("slow", poll(0x40, 0, 500)), ("fast", poll(0x68, 0x3B, 10))]);
        let plan = plan_board(&HashMap::new(), &AppliedBus::default(), &no_analog);
        let bytes = [setup_bytes(&plan, &[]), arm_bytes(&plan)].concat();
        assert!(!bytes.windows(2).any(|w| w == [0xF0, 0x7A]), "no SAMPLING_INTERVAL: {bytes:02X?}");
    }

    #[test]
    fn the_bus_config_is_written_when_it_changes_and_only_then() {
        let prev = bus(&[("a", poll(0x40, 0, 100))]);
        let mut desired = wanting(&[("a", poll(0x40, 0, 100))]);
        desired.max_i2c_delay_us = Some(16_000);
        let plan = plan_board(&HashMap::new(), &prev, &desired);
        assert_eq!(plan.i2c_config_delay, Some(16_000));
        assert!(plan.i2c_polls_started.is_empty(), "the poll itself is as it was");

        let next = prev.after(&desired);
        assert_eq!(next.i2c_config_delay, Some(16_000));
        assert_eq!(plan_board(&HashMap::new(), &next, &desired), BoardPlan::default(), "written once");
    }

    #[test]
    fn gather_splits_listeners_from_board_votes() {
        // One walk, two outputs: a hotkey is pure routing state and must not
        // reach the board, while a poll is board work owned by its node.
        let tcs = poll(0x29, 0x14, 40);
        let (tables, desired) = gather_wiring([
            (
                "btn",
                vec![ListenerWiring::DigitalPin { pin: 2 }],
                BoardWiring::default(),
            ),
            (
                "pot",
                vec![ListenerWiring::AnalogPin { pin: 14, threshold: 2 }],
                BoardWiring::default(),
            ),
            (
                "tcs",
                vec![ListenerWiring::I2cAddress { address: 0x29, register: 0x14 }],
                BoardWiring { i2c_poll: Some(tcs), ..Default::default() },
            ),
            (
                "key",
                vec![ListenerWiring::HotKey { accelerator: "ctrl+a".into() }],
                BoardWiring::default(),
            ),
        ]);

        assert_eq!(desired.report, report(&[(2, false), (14, true)]));
        assert_eq!(desired.i2c_polls, polls(&[("tcs", tcs)]));
        assert!(desired.has_i2c_listeners);
        assert_eq!(tables.pin_listeners.len(), 2);
        assert_eq!(tables.key_listeners["ctrl+a"].len(), 1);
    }

    #[test]
    fn gather_reconciles_the_read_delay_to_the_max_and_keeps_every_listener() {
        // Two devices on one address reading different registers each keep their
        // own listener and their own poll, and the slowest read-delay wins for
        // the shared bus.
        let (tables, desired) = gather_wiring([
            (
                "accel",
                vec![ListenerWiring::I2cAddress { address: 0x68, register: 0x3B }],
                BoardWiring { i2c_read_delay_us: Some(100), i2c_poll: Some(poll(0x68, 0x3B, 100)), i2c_clock_khz: None },
            ),
            (
                "gyro",
                vec![ListenerWiring::I2cAddress { address: 0x68, register: 0x43 }],
                BoardWiring { i2c_read_delay_us: Some(300), i2c_poll: Some(poll(0x68, 0x43, 20)), i2c_clock_khz: None },
            ),
        ]);

        assert!(desired.has_i2c_listeners);
        assert_eq!(desired.max_i2c_delay_us, Some(300), "the longest conversion sets the delay");
        assert_eq!(tables.i2c_listeners[&0x68].len(), 2, "both registers stay routed");
        assert_eq!(desired.i2c_polls["gyro"].interval_ms, 20, "each poll keeps its own rate");
    }

    #[test]
    fn gather_of_nothing_wants_nothing() {
        let (tables, desired) = gather_wiring([]);
        assert_eq!(tables, ListenerTables::default());
        assert_eq!(desired, DesiredBoard::default());
    }

    #[test]
    fn an_empty_plan_writes_nothing() {
        // The common case: a node moved, nothing about the board changed. An
        // empty plan must be silent on the wire, not merely harmless.
        assert!(setup_bytes(&BoardPlan::default(), &[]).is_empty(), "{:?}", setup_bytes(&BoardPlan::default(), &[]));
        assert!(arm_bytes(&BoardPlan::default()).is_empty(), "{:?}", arm_bytes(&BoardPlan::default()));
    }

    #[test]
    fn setup_emits_reporting_off_then_bus() {
        // Field order is the apply order. Reporting toggles first, then the I2C
        // bus config.
        let plan = BoardPlan {
            analog_disable: vec![14],
            digital_disable: vec![8],
            i2c_config_delay: Some(100),
            ..Default::default()
        };
        let bytes = setup_bytes(&plan, &[14]);

        // REPORT_ANALOG(channel 0) off | REPORT_DIGITAL(port 1) off | I2C_CONFIG.
        assert_eq!(&bytes[0..2], &[0xC0, 0x00], "analog reporting off first");
        assert_eq!(&bytes[2..4], &[0xD1, 0x00], "digital reporting off second");
        assert_eq!(&bytes[4..6], &[0xF0, 0x78], "then the bus config");
    }

    #[test]
    fn arm_skips_an_analog_pin_the_board_cannot_stream() {
        // Pin 16 is not flagged analog in the seeded table, so the op fails.
        // One unusable pin must not stop the rest of the phase.
        let plan = BoardPlan {
            analog_enable: vec![16],
            digital_enable: vec![0],
            ..Default::default()
        };
        assert_eq!(arm_bytes(&plan), vec![0xD0, 0x01], "digital reporting still emitted");
    }

    #[test]
    fn reporting_is_switched_on_in_the_arm_phase() {
        // `StandardFirmata` answers an enable at once, so it must follow
        // `initialize`'s pin modes.
        let plan = BoardPlan { analog_enable: vec![15], digital_enable: vec![0], ..Default::default() };
        assert!(setup_bytes(&plan, &[15]).is_empty(), "no enable before initialize");
        assert_eq!(arm_bytes(&plan), vec![0xC1, 0x01, 0xD0, 0x01]);
    }

    #[test]
    fn the_two_phases_stay_disjoint() {
        // `update_flow` runs per-node initialize between them, so an op that
        // leaked from one phase into the other would land on the wrong side of
        // every device's power-on writes.
        let plan = BoardPlan {
            analog_enable: vec![14],
            analog_disable: vec![15],
            i2c_config_delay: Some(0),
            i2c_polls_started: vec![("a".to_string(), poll(0x68, 0x3B, 100))],
            ..Default::default()
        };
        let setup = setup_bytes(&plan, &[14, 15]);
        let arm = arm_bytes(&plan);
        assert!(!setup.is_empty() && !arm.is_empty());
        assert!(!setup.windows(2).any(|w| w == [0xC0, 0x01]), "no enable in the setup phase");
        assert!(!arm.windows(2).any(|w| w == [0xC1, 0x00]), "no disable in the arm phase");
        assert!(!arm.contains(&0x78), "no bus config in the arm phase");
        assert!(!arm.contains(&0x76), "a poll is a timer, not an arm-phase request");
    }

    /// Through `update_flow`, every pin is in its mode before its reporting is
    /// switched on, and the bus is configured; no I2C read goes out before the
    /// first poll is due, and the sampling interval is left alone.
    #[test]
    fn update_flow_sets_modes_before_it_switches_reporting_on() {
        use crate::flow::{FlowNode, FlowUpdate, Position};
        use crate::runtime::FlowRuntime;
        let node = |id: &str, instance: &str, data: serde_json::Value| FlowNode {
            id: id.into(),
            node_type: Some(instance.into()),
            data,
            position: Position { x: 0.0, y: 0.0 },
        };
        let mut rt = FlowRuntime::new();
        let pins: Vec<_> = (0..20)
            .map(|p| serde_json::json!({ "pin": p, "analogChannel": if p >= 14 { p - 14 } else { -1 } }))
            .collect();
        rt.seed_pins(&serde_json::Value::Array(pins).to_string()).unwrap();
        let effects = rt.update_flow(FlowUpdate {
            nodes: vec![
                node("btn", "Button", serde_json::json!({ "pin": 6, "isPullup": true })),
                node("pot", "Sensor", serde_json::json!({ "pin": "A1" })),
                node("dev", "I2cDevice", serde_json::json!({ "address": 0x29, "register": 0x14, "readLength": 2 })),
            ],
            edges: vec![],
        });
        let bytes = &effects.outbound_bytes;
        let at = |needle: &[u8]| {
            bytes
                .windows(needle.len())
                .position(|w| w == needle)
                .unwrap_or_else(|| panic!("{needle:02X?} not in {bytes:02X?}"))
        };
        assert!(at(&[0xF4, 6, 11]) < at(&[0xD0, 0x01]), "pull-up mode before its port reports");
        assert!(at(&[0xF4, 15, 2]) < at(&[0xC1, 0x01]), "analog mode before its channel reports");
        assert!(bytes.windows(2).any(|w| w == [0xF0, 0x78]), "the bus is configured");
        assert!(!bytes.windows(2).any(|w| w == [0xF0, 0x76]), "no read before the first poll: {bytes:02X?}");
        assert!(at(&[0xF0, 0x7A, 5, 0, 0xF7]) < at(&[0xC1, 0x01]), "the one analog input's interval, before it reports");
        let first = effects.wakeups.iter().find(|w| w.node_id == "dev").expect("the poll's timer");
        assert_eq!(first.delay_ms, 100, "the first read is one interval away");
    }
}
