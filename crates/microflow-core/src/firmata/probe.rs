//! The Firmata probe handshake as a sans-IO state machine.
//!
//! A probe answers one question about an open serial port: is there a board
//! running Firmata behind it, and at which baud? The host opens the port at
//! [`FIRST_BAUD`], then performs whatever [`Probe::advance`] returns — pulse
//! the reset lines, write a query, switch the baud, wait — and calls it again
//! with what its detection codec has decoded so far. The policy (deadlines,
//! requery cadence, baud order) lives here, so the desktop and the browser
//! cannot disagree about which boards connect.
//!
//! The shape follows what a board does around a reset:
//!
//! - **One open, one reset.** Opening a port resets an auto-reset board (Uno,
//!   Nano, Mega) on its own, and so does every reopen, so the probe keeps the
//!   port it probed. The explicit pulse makes the reset happen on hosts whose
//!   open does not assert DTR, and leaves DTR asserted, which a native-USB board
//!   needs before it sends anything.
//! - **Listen, do not sleep.** A board announces its firmware when its sketch
//!   starts (`Firmata.begin`), after the bootloader and `StandardFirmata`'s
//!   version blink. The probe waits for that announcement up to a deadline
//!   instead of sleeping a fixed boot time.
//! - **Ask once, then leave the bootloader alone.** One query goes out right
//!   after the reset, for a board that did not reset and so will never
//!   announce itself. Then nothing is written for [`BOOT_QUIET_MS`]: a byte
//!   that reaches a bootloader restarts its wait for a programmer, so every
//!   query written into it makes the boot longer.
//! - **Nothing read is thrown away.** A query the booting sketch buffered is
//!   answered once it runs; the answer counts whenever it arrives.
//! - **The second baud needs no second reset** where the host can change the
//!   baud of an open port ([`BaudSwitch::InPlace`]): by the time the first
//!   baud's deadline has passed the sketch is running, so a board at another
//!   baud answers a query at once. A host that has to reopen the port
//!   ([`BaudSwitch::Reopen`], Web Serial) resets the board by doing so, and
//!   gets a whole boot deadline again.
//! - **The capability read ends on its answer.** The analog-mapping response is
//!   the last thing the probe asks for; when it is in, the board has also
//!   answered every query written before it, so nothing of the handshake is
//!   still in flight when the port is handed to the runtime.
//! - **Then the fast baud, where it is free.** A board on Microflow's firmware
//!   that can switch its baud ([`MicroflowFeatures::BAUD`]) is asked to go to
//!   [`FAST_BAUD`], on a host that switches in place and under the host's
//!   [`FastBaud`] policy: by default only a board that keeps the baud across
//!   a reset ([`MicroflowFeatures::BAUD_RESUME`]), since any other comes back
//!   from a reset at the first baud, where a host left at the fast one cannot
//!   hear it. The board answers at the
//!   old baud and switches; the host follows and confirms at the new baud. A
//!   switch nobody confirms is undone by the board after
//!   [`BOARD_BAUD_REVERT_MS`], and by the host after
//!   [`BAUD_CONFIRM_TIMEOUT_MS`]: the board connects at the old baud. A host
//!   that reopens to switch (Web Serial) would reset the board: it stays at
//!   the first baud.
//!
//! [`MicroflowFeatures::BAUD`]: super::MicroflowFeatures::BAUD
//!
//! The numbers are sized from a Nano clone (CH340, `StandardFirmata` 2.5),
//! measured by `apps/web/src-tauri/src/hardware/hardware_smoke.rs`; see
//! `docs/BOARD_CONNECT_TIMINGS.md`.

use serde::Serialize;
use ts_rs::TS;

/// Baud rates to try, in order. `StandardFirmata`'s own default is 57600, so it
/// comes first; 115200 is what most third-party sketches ship with.
pub const BAUD_RATES: [u32; 2] = [57_600, 115_200];

/// The baud a board on Microflow's firmware is switched to after the
/// handshake, on a host that switches in place. Exact on a 16 MHz AVR (UBRR
/// 7, U2X), where 57600 and 115200 are 2.1 % off, and spoken by the CH340,
/// FTDI and 16U2 bridges (it is the baud Marlin printers run at). 4.3 times
/// the bytes of 57600. See `docs/proposals/firmata-i2c-speed.md`.
pub const FAST_BAUD: u32 = 250_000;

/// How long the board is given to answer the baud request (at the old baud).
pub const BAUD_ACK_TIMEOUT_MS: u32 = 300;

/// How long the board is given to answer the confirmation at the new baud
/// before the host goes back.
pub const BAUD_CONFIRM_TIMEOUT_MS: u32 = 400;

/// How often the confirmation is re-sent at the new baud.
pub const BAUD_CONFIRM_REQUERY_MS: u32 = 100;

/// How long a board on Microflow's firmware keeps a baud switch nobody
/// confirmed (`BAUD_CONFIRM_MS` in the sketch).
pub const BOARD_BAUD_REVERT_MS: u32 = 1000;

/// The baud the host opens the port at.
pub const FIRST_BAUD: u32 = BAUD_RATES[0];

/// How long DTR/RTS are held released before they are asserted again. The
/// auto-reset circuit is a 100 nF capacitor against a 10 kΩ pull-up (1 ms time
/// constant); the capacitor has to recharge before the asserting edge can pull
/// RESET low again. A 5 ms pulse reset the measured board every time; this is
/// ten times that.
pub const RESET_PULSE_MS: u32 = 50;

/// How long after the reset pulse a booting board is given to report its
/// firmware: bootloader, then the sketch's start-up. The measured board
/// announces 3.6 s after the edge (≈1.5 s bootloader + `StandardFirmata`'s
/// 2.1 s version blink), so this leaves 2.4 s for a slower bootloader.
pub const BOOT_TIMEOUT_MS: u32 = 6000;

/// How long after the reset pulse nothing is written, the one query at the
/// pulse aside. Longer than the measured boot, so a board that boots like the
/// measured one is never written to while it does; and longer than a
/// bootloader listens for a programmer (optiboot 1 s, `ATmegaBOOT` and the
/// Mega's `stk500v2` under 2 s), so a query written after it reaches the
/// sketch, which buffers it through its start-up.
pub const BOOT_QUIET_MS: u32 = 4000;

/// How often the firmware query is re-sent once [`BOOT_QUIET_MS`] has passed,
/// for a board whose announcement was lost.
pub const BOOT_REQUERY_MS: u32 = 1000;

/// How long a later baud is given when the baud was switched in place. The
/// sketch is already running by then; the measured board answered within 90 ms
/// of the switch.
pub const ANSWER_TIMEOUT_MS: u32 = 1000;

/// How often the firmware query is re-sent at a baud switched in place: the
/// first answer after the switch can be glued to line noise the codec is still
/// holding.
pub const ANSWER_REQUERY_MS: u32 = 300;

/// How long to wait for the capability and analog-mapping responses. Not
/// fatal: the firmware already answered, so the board is real, and it connects
/// with whatever pin table arrived. The measured board answers both in 47 ms; a
/// Mega's capability response is about four times as long.
pub const CAPABILITY_TIMEOUT_MS: u32 = 2000;

/// How long the host waits before it calls [`Probe::advance`] again when there
/// is nothing to do. It bounds how late the probe notices an answer.
pub const POLL_MS: u32 = 10;

/// How long after a flash a board that re-enumerates (AVR109: the bootloader
/// and the sketch are two USB devices) is given to come back before the probe
/// opens its port.
pub const REENUMERATION_WAIT_MS: u32 = 2500;

/// How the host gets an open port to another baud.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BaudSwitch {
    /// It changes the baud of the open port; the board keeps running.
    InPlace,
    /// It closes the port and opens it again, which resets the board.
    Reopen,
}

/// What a board's firmware can do about its serial baud
/// ([`MicroflowFeatures`](super::MicroflowFeatures)).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BaudSupport {
    /// Nothing: the baud is the sketch's.
    #[default]
    Fixed,
    /// It switches in a running session, and boots at the sketch's baud.
    Switches,
    /// It switches, and boots at the baud a host last confirmed.
    SwitchesAndKeepsIt,
}

/// What the host's detection codec has decoded since the probe began (or
/// since the last [`Action::SetBaud`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Observed {
    /// A firmware report (`REPORT_FIRMWARE`) has been decoded.
    pub firmware: bool,
    /// The analog-mapping response — the last answer the probe asks for — has
    /// been decoded.
    pub analog_mapping: bool,
    /// What the board advertises about its baud ([`observe_codec`]).
    pub baud_support: BaudSupport,
    /// The board's last answer to a baud request ([`observe_codec`]).
    pub baud_ack: Option<u32>,
}

/// What the host does next. After every action but the two outcomes it calls
/// [`Probe::advance`] again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, TS)]
#[serde(tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
#[ts(export, rename = "ProbeAction", tag = "type", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Action {
    /// Release DTR and RTS, wait `pulse_ms`, assert both. A host that cannot
    /// set the lines carries on: the board may already be running.
    Reset { pulse_ms: u32 },
    /// Get the port to `baud` (see [`BaudSwitch`]) and start decoding afresh:
    /// what was read at the old baud is noise.
    SetBaud { baud: u32 },
    /// Write a firmware query.
    QueryFirmware,
    /// Write the capability query, then the analog-mapping query.
    QueryCapabilities,
    /// Write a baud request for `baud` (`FirmataClient::encode_baud_request`).
    RequestBaud { baud: u32 },
    /// Switch the open port to `baud` in place and keep what was decoded:
    /// drop only the bytes still pending (`FirmataClient::discard_pending`)
    /// and the last baud answer (`baud_ack`). Only a host that switches in
    /// place gets it.
    SwitchBaud { baud: u32 },
    /// Nothing to do yet: read for `delay_ms`, feeding the codec.
    Poll { delay_ms: u32 },
    /// Firmata answered at `baud`: keep the port.
    Connected { baud: u32 },
    /// No Firmata at any baud: close the port.
    NoFirmata,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    /// The reset of `BAUD_RATES[baud]`'s attempt is next.
    Start { baud: usize },
    /// The reset was asked for; the boot deadline starts when the host is back.
    Reset { baud: usize },
    /// Waiting for a firmware report at `BAUD_RATES[baud]`. `booting`: the
    /// board was reset for this baud and may be in its bootloader.
    Firmware { baud: usize, booting: bool, deadline_ms: f64, next_query_ms: f64 },
    /// The firmware answered; waiting for the pin table.
    Capabilities { baud: usize, deadline_ms: f64 },
    /// The baud request is out at `BAUD_RATES[baud]`; waiting for its answer.
    BaudAck { baud: usize, deadline_ms: f64 },
    /// Switched to [`FAST_BAUD`] at `switched_ms`; confirming.
    BaudConfirm { baud: usize, switched_ms: f64, next_query_ms: f64 },
    /// The confirmation went unanswered; back at `BAUD_RATES[baud]`, waiting
    /// until the board has gone back too.
    BaudRevert { baud: usize, until_ms: f64 },
}

/// Which boards the probe switches to [`FAST_BAUD`] after the handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FastBaud {
    /// None: every board stays at the baud it answered at.
    #[default]
    Never,
    /// A board that boots at the fast baud again after a reset
    /// ([`MicroflowFeatures::BAUD_RESUME`](super::MicroflowFeatures::BAUD_RESUME)),
    /// so a reset in the middle of the session does not lose it.
    WhenItSurvivesAReset,
    /// Every board that can switch. One that cannot keep the baud comes back
    /// from a reset at the first baud, which a host at the fast one cannot
    /// hear: the session is lost until the port is opened again.
    Whenever,
}

/// One probe of one open port. See the module docs.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    switch: BaudSwitch,
    fast_baud: FastBaud,
    phase: Phase,
}

impl Probe {
    #[must_use]
    pub fn new(switch: BaudSwitch) -> Self {
        Self { switch, fast_baud: FastBaud::Never, phase: Phase::Start { baud: 0 } }
    }

    /// Switch the boards `policy` names to [`FAST_BAUD`] after the handshake
    /// (see the module docs).
    #[must_use]
    pub fn with_fast_baud(mut self, policy: FastBaud) -> Self {
        self.fast_baud = policy;
        self
    }

    /// Switch every board that can to [`FAST_BAUD`] ([`FastBaud::Whenever`]).
    #[must_use]
    pub fn switching_to_fast_baud(self) -> Self {
        self.with_fast_baud(FastBaud::Whenever)
    }

    /// [`switching_to_fast_baud`](Self::switching_to_fast_baud) when `enabled`.
    #[must_use]
    pub fn switching_to_fast_baud_if(self, enabled: bool) -> Self {
        self.with_fast_baud(if enabled { FastBaud::Whenever } else { FastBaud::Never })
    }

    /// Whether the policy takes a board that advertises what `observed` holds.
    fn takes(&self, observed: Observed) -> bool {
        match self.fast_baud {
            FastBaud::Never => false,
            FastBaud::WhenItSurvivesAReset => observed.baud_support == BaudSupport::SwitchesAndKeepsIt,
            FastBaud::Whenever => observed.baud_support != BaudSupport::Fixed,
        }
    }

    /// One step. `now_ms` is any monotonic clock; `observed` is what the
    /// detection codec holds at this moment. Pure: the same state, clock and
    /// observation give the same action.
    pub fn advance(&mut self, now_ms: f64, observed: Observed) -> Action {
        match self.phase {
            Phase::Start { baud } => {
                self.phase = Phase::Reset { baud };
                Action::Reset { pulse_ms: RESET_PULSE_MS }
            }
            Phase::Reset { baud } => {
                self.phase = Phase::Firmware {
                    baud,
                    booting: true,
                    deadline_ms: now_ms + f64::from(BOOT_TIMEOUT_MS),
                    // So this step sends the query: the first send is the same
                    // decision as every requery.
                    next_query_ms: f64::NEG_INFINITY,
                };
                self.advance(now_ms, observed)
            }
            Phase::Firmware { baud, booting, deadline_ms, next_query_ms } => {
                if observed.firmware {
                    self.phase =
                        Phase::Capabilities { baud, deadline_ms: now_ms + f64::from(CAPABILITY_TIMEOUT_MS) };
                    return Action::QueryCapabilities;
                }
                if now_ms >= deadline_ms {
                    let next = baud + 1;
                    let Some(&next_baud) = BAUD_RATES.get(next) else {
                        return Action::NoFirmata;
                    };
                    self.phase = match self.switch {
                        BaudSwitch::InPlace => Phase::Firmware {
                            baud: next,
                            booting: false,
                            deadline_ms: now_ms + f64::from(ANSWER_TIMEOUT_MS),
                            next_query_ms: f64::NEG_INFINITY,
                        },
                        BaudSwitch::Reopen => Phase::Start { baud: next },
                    };
                    return Action::SetBaud { baud: next_baud };
                }
                if now_ms >= next_query_ms {
                    let wait = if !booting {
                        ANSWER_REQUERY_MS
                    } else if next_query_ms == f64::NEG_INFINITY {
                        BOOT_QUIET_MS
                    } else {
                        BOOT_REQUERY_MS
                    };
                    self.phase =
                        Phase::Firmware { baud, booting, deadline_ms, next_query_ms: now_ms + f64::from(wait) };
                    return Action::QueryFirmware;
                }
                Action::Poll { delay_ms: POLL_MS }
            }
            Phase::Capabilities { baud, deadline_ms } => {
                if !(observed.analog_mapping || now_ms >= deadline_ms) {
                    return Action::Poll { delay_ms: POLL_MS };
                }
                if self.switch == BaudSwitch::InPlace && self.takes(observed) && BAUD_RATES[baud] != FAST_BAUD
                {
                    self.phase = Phase::BaudAck { baud, deadline_ms: now_ms + f64::from(BAUD_ACK_TIMEOUT_MS) };
                    return Action::RequestBaud { baud: FAST_BAUD };
                }
                Action::Connected { baud: BAUD_RATES[baud] }
            }
            Phase::BaudAck { baud, deadline_ms } => match observed.baud_ack {
                Some(FAST_BAUD) => {
                    self.phase = Phase::BaudConfirm { baud, switched_ms: now_ms, next_query_ms: f64::NEG_INFINITY };
                    Action::SwitchBaud { baud: FAST_BAUD }
                }
                // The board stays (native USB answers 0), or never answered:
                // it did not switch.
                Some(_) => Action::Connected { baud: BAUD_RATES[baud] },
                None if now_ms >= deadline_ms => Action::Connected { baud: BAUD_RATES[baud] },
                None => Action::Poll { delay_ms: POLL_MS },
            },
            Phase::BaudConfirm { baud, switched_ms, next_query_ms } => {
                if observed.baud_ack == Some(FAST_BAUD) {
                    return Action::Connected { baud: FAST_BAUD };
                }
                if now_ms >= switched_ms + f64::from(BAUD_CONFIRM_TIMEOUT_MS) {
                    // The board goes back on its own a second after it switched.
                    let until_ms = switched_ms + f64::from(BOARD_BAUD_REVERT_MS) + f64::from(ANSWER_REQUERY_MS);
                    self.phase = Phase::BaudRevert { baud, until_ms };
                    return Action::SwitchBaud { baud: BAUD_RATES[baud] };
                }
                if now_ms >= next_query_ms {
                    self.phase = Phase::BaudConfirm {
                        baud,
                        switched_ms,
                        next_query_ms: now_ms + f64::from(BAUD_CONFIRM_REQUERY_MS),
                    };
                    return Action::RequestBaud { baud: FAST_BAUD };
                }
                Action::Poll { delay_ms: POLL_MS }
            }
            Phase::BaudRevert { baud, until_ms } => {
                if now_ms >= until_ms {
                    Action::Connected { baud: BAUD_RATES[baud] }
                } else {
                    Action::Poll { delay_ms: POLL_MS }
                }
            }
        }
    }
}

/// What the detection codec itself says, beyond the messages
/// [`observe`] folds: whether the board can switch its baud, and its last
/// answer to a baud request. A host that switches in place calls this after
/// every feed.
pub fn observe_codec(observed: &mut Observed, codec: &super::FirmataClient) {
    let features = codec.microflow_features();
    observed.baud_support = match (features.baud(), features.baud_resume()) {
        (true, true) => BaudSupport::SwitchesAndKeepsIt,
        (true, false) => BaudSupport::Switches,
        (false, _) => BaudSupport::Fixed,
    };
    observed.baud_ack = codec.baud_ack;
}

/// What a detection codec's decode of one chunk adds to an [`Observed`].
pub fn observe(observed: &mut Observed, parsed: &[super::Message]) {
    for message in parsed {
        match message {
            super::Message::ReportFirmware => observed.firmware = true,
            super::Message::AnalogMappingResponse => observed.analog_mapping = true,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firmata::fixtures::{self, ScriptedBoard};
    use crate::firmata::FirmataClient;

    /// Run a probe against a scripted board on a simulated clock; returns the
    /// outcome, when it came, the codec and every action taken.
    fn run(board: &mut ScriptedBoard) -> (Action, f64, FirmataClient, Vec<(f64, Action)>) {
        run_switching(board, BaudSwitch::InPlace)
    }

    fn run_switching(
        board: &mut ScriptedBoard,
        switch: BaudSwitch,
    ) -> (Action, f64, FirmataClient, Vec<(f64, Action)>) {
        run_probe(board, switch, Probe::new(switch).switching_to_fast_baud())
    }

    fn run_probe(
        board: &mut ScriptedBoard,
        switch: BaudSwitch,
        mut probe: Probe,
    ) -> (Action, f64, FirmataClient, Vec<(f64, Action)>) {
        let mut client = FirmataClient::new();
        let mut observed = Observed::default();
        let mut now = 0.0;
        let mut log = Vec::new();
        loop {
            let action = probe.advance(now, observed);
            if !matches!(action, Action::Poll { .. }) {
                log.push((now, action));
            }
            match action {
                Action::Reset { pulse_ms } => {
                    now += f64::from(pulse_ms);
                    board.reset(now);
                }
                Action::SetBaud { baud } => {
                    board.set_baud(baud);
                    if switch == BaudSwitch::Reopen {
                        // Opening the port resets the board on its own.
                        board.reset(now);
                    }
                    client = FirmataClient::new();
                    observed = Observed::default();
                }
                Action::QueryFirmware => board.write(now, &client.encode_query_firmware()),
                Action::QueryCapabilities => {
                    board.write(now, &client.encode_query_capabilities());
                    board.write(now, &client.encode_query_analog_mapping());
                }
                Action::RequestBaud { baud } => board.write(now, &client.encode_baud_request(baud)),
                Action::SwitchBaud { baud } => {
                    board.set_baud(baud);
                    client.discard_pending();
                    client.baud_ack = None;
                    observe_codec(&mut observed, &client);
                }
                Action::Poll { delay_ms } => {
                    now += f64::from(delay_ms);
                    observe(&mut observed, &client.feed(&board.read(now)));
                    observe_codec(&mut observed, &client);
                }
                Action::Connected { .. } | Action::NoFirmata => return (action, now, client, log),
            }
            assert!(now < 60_000.0, "the probe never ended: {log:?}");
        }
    }

    #[test]
    fn a_nano_connects_on_its_boot_announcement_with_its_whole_pin_table() {
        let mut board = ScriptedBoard::nano(57_600);
        let (outcome, at, client, log) = run(&mut board);
        assert_eq!(outcome, Action::Connected { baud: 57_600 });
        assert_eq!(client.firmware_name, "StandardFirmata.ino");
        assert_eq!(client.firmware_version, "2.5");
        assert_eq!(client.profile.len(), 22, "the recorded capability reply sizes the table");
        assert_eq!(client.profile.pin_infos().iter().filter(|p| p.analog_channel >= 0).count(), 8);
        // Reset pulse + the recorded boot + the recorded capability exchange,
        // each rounded up to a poll: no fixed sleeps on top.
        let floor = f64::from(RESET_PULSE_MS) + fixtures::NANO_BOOT_MS + fixtures::NANO_CAPABILITY_MS;
        assert!(at <= floor + 100.0, "connected at {at} ms, floor {floor} ms: {log:?}");
        assert_eq!(board.resets(), 1, "one reset per connect");
    }

    #[test]
    fn the_bootloader_is_left_alone() {
        // A byte that reaches a bootloader restarts its wait for a programmer.
        // The measured board announces at 3.6 s untouched and at 4.1 s with a
        // query written 1 s into its boot.
        let mut board = ScriptedBoard::nano(57_600);
        let (_, _, _, log) = run(&mut board);
        let edge = f64::from(RESET_PULSE_MS);
        let queries: Vec<f64> =
            log.iter().filter(|(_, a)| *a == Action::QueryFirmware).map(|(at, _)| at - edge).collect();
        assert_eq!(queries, vec![0.0], "one query at the pulse, for a board that did not reset; then quiet");
        assert_eq!(board.resets(), 1);
        // A board whose announcement is lost is asked again, after the quiet.
        let mut slow = ScriptedBoard::nano(57_600).booting_in(5500.0);
        let (_, _, _, log) = run(&mut slow);
        let queries: Vec<f64> =
            log.iter().filter(|(_, a)| *a == Action::QueryFirmware).map(|(at, _)| at - edge).collect();
        assert!(queries[1..].iter().all(|&at| at >= f64::from(BOOT_QUIET_MS)), "{queries:?}");
    }

    #[test]
    fn answers_to_queries_written_during_the_boot_are_all_in_before_the_port_is_handed_over() {
        // The probe re-sends the query once the bootloader is over; the sketch
        // buffers it and answers after its announcement. A firmware report
        // that reached the runtime after the handover would read as a board
        // reset.
        let mut board = ScriptedBoard::nano(57_600).booting_in(5500.0);
        let (outcome, at, _, log) = run(&mut board);
        assert!(matches!(outcome, Action::Connected { .. }));
        let queries = log.iter().filter(|(_, a)| *a == Action::QueryFirmware).count();
        assert!(queries >= 2, "the probe re-queried during the slow boot: {log:?}");
        assert!(board.read(at + 5000.0).is_empty(), "nothing of the handshake is left on the wire");
    }

    #[test]
    fn a_board_that_does_not_reset_answers_the_first_query() {
        // A native-USB board (Leonardo) or a host whose DTR pulse does nothing.
        let mut board = ScriptedBoard::nano(57_600).ignoring_reset();
        let (outcome, at, _, _) = run(&mut board);
        assert_eq!(outcome, Action::Connected { baud: 57_600 });
        assert!(at < 200.0, "no boot to wait for: {at} ms");
    }

    #[test]
    fn firmata_at_the_second_baud_is_found_without_a_second_reset() {
        let mut board = ScriptedBoard::nano(115_200);
        let (outcome, at, client, log) = run(&mut board);
        assert_eq!(outcome, Action::Connected { baud: 115_200 });
        assert_eq!(client.profile.len(), 22);
        assert_eq!(board.resets(), 1);
        assert_eq!(log.iter().filter(|(_, a)| matches!(a, Action::Reset { .. })).count(), 1);
        let budget = f64::from(RESET_PULSE_MS + BOOT_TIMEOUT_MS + ANSWER_TIMEOUT_MS);
        assert!(at < budget, "{at} ms");
    }

    #[test]
    fn a_board_without_firmata_fails_within_the_two_deadlines() {
        let mut board = ScriptedBoard::silent();
        let (outcome, at, _, log) = run(&mut board);
        assert_eq!(outcome, Action::NoFirmata);
        let budget = f64::from(RESET_PULSE_MS + BOOT_TIMEOUT_MS + ANSWER_TIMEOUT_MS);
        assert!((budget..budget + 3.0 * f64::from(POLL_MS)).contains(&at), "failed at {at} ms: {log:?}");
        assert_eq!(board.resets(), 1, "a failed probe resets the board once");
    }

    #[test]
    fn a_host_that_reopens_to_switch_baud_gives_the_second_baud_a_whole_boot() {
        // Web Serial cannot change the baud of an open port, and its reopen
        // resets the board: the sketch at 115200 needs its boot time again.
        let mut board = ScriptedBoard::nano(115_200);
        let (outcome, at, _, log) = run_switching(&mut board, BaudSwitch::Reopen);
        assert_eq!(outcome, Action::Connected { baud: 115_200 });
        assert_eq!(log.iter().filter(|(_, a)| matches!(a, Action::Reset { .. })).count(), 2);
        assert!(at > f64::from(BOOT_TIMEOUT_MS) + fixtures::NANO_BOOT_MS, "{at} ms");

        let mut silent = ScriptedBoard::silent();
        let (outcome, at, _, _) = run_switching(&mut silent, BaudSwitch::Reopen);
        assert_eq!(outcome, Action::NoFirmata);
        let budget = f64::from(2 * (RESET_PULSE_MS + BOOT_TIMEOUT_MS));
        assert!((budget..budget + 50.0).contains(&at), "failed at {at} ms");
    }

    /// Microflow's firmware with every feature.
    fn microflow_nano() -> ScriptedBoard {
        ScriptedBoard::nano(57_600).microflow(0x07)
    }

    #[test]
    fn microflow_firmware_is_switched_to_the_fast_baud_after_the_handshake() {
        let mut board = microflow_nano();
        let (outcome, at, client, log) = run(&mut board);
        assert_eq!(outcome, Action::Connected { baud: FAST_BAUD });
        assert_eq!(board.sketch_baud(), Some(FAST_BAUD));
        assert_eq!((client.firmware_name.as_str(), client.firmware_version.as_str()), ("StandardFirmata.ino", "2.6"));
        assert_eq!(client.profile.len(), 22, "the pin table survives the switch");
        assert_eq!(board.resets(), 1);
        let requests = log.iter().filter(|(_, a)| matches!(a, Action::RequestBaud { .. })).count();
        assert_eq!(requests, 2, "the request, and its confirmation at the new baud: {log:?}");
        // The switch costs two short round trips, not a boot.
        let floor = f64::from(RESET_PULSE_MS) + fixtures::NANO_BOOT_MS + fixtures::NANO_CAPABILITY_MS;
        assert!(at <= floor + 100.0, "connected at {at} ms, floor {floor} ms: {log:?}");
        // Long after: the board kept the baud, as confirmed.
        board.write(at + 5000.0, &client.encode_query_firmware());
        let mut late = FirmataClient::new();
        assert!(!late.feed(&board.read(at + 6000.0)).is_empty(), "still answering at {FAST_BAUD}");
    }

    #[test]
    fn a_probe_switches_the_baud_only_when_asked_to() {
        let mut probe = Probe::new(BaudSwitch::InPlace);
        let done =
            Observed { firmware: true, analog_mapping: true, baud_support: BaudSupport::SwitchesAndKeepsIt, baud_ack: None };
        let mut now = 0.0;
        let outcome = loop {
            let action = probe.advance(now, done);
            if !matches!(action, Action::Poll { .. } | Action::Reset { .. } | Action::QueryFirmware | Action::QueryCapabilities) {
                break action;
            }
            now += 10.0;
        };
        assert_eq!(outcome, Action::Connected { baud: FIRST_BAUD });
    }

    /// The policy a host runs by default: the fast baud for a board that
    /// comes back at it after a reset, and for no other.
    #[test]
    fn only_a_board_that_keeps_the_baud_across_a_reset_is_switched_by_default() {
        use crate::firmata::MicroflowFeatures as F;
        let by_default = || Probe::new(BaudSwitch::InPlace).with_fast_baud(FastBaud::WhenItSurvivesAReset);
        let switch_only = F::STREAMS | F::I2C_CLOCK | F::BAUD;

        let mut keeps_it = ScriptedBoard::nano(57_600).microflow(switch_only | F::BAUD_RESUME);
        let (outcome, ..) = run_probe(&mut keeps_it, BaudSwitch::InPlace, by_default());
        assert_eq!(outcome, Action::Connected { baud: FAST_BAUD });

        let mut loses_it = ScriptedBoard::nano(57_600).microflow(switch_only);
        let (outcome, _, _, log) = run_probe(&mut loses_it, BaudSwitch::InPlace, by_default());
        assert_eq!(outcome, Action::Connected { baud: FIRST_BAUD });
        assert!(!log.iter().any(|(_, a)| matches!(a, Action::RequestBaud { .. })), "never asked: {log:?}");
        assert_eq!(loses_it.sketch_baud(), Some(FIRST_BAUD));

        // Told to switch whatever the board keeps, the probe does.
        let mut forced = ScriptedBoard::nano(57_600).microflow(switch_only);
        let (outcome, ..) = run(&mut forced);
        assert_eq!(outcome, Action::Connected { baud: FAST_BAUD });
    }

    #[test]
    fn a_switch_the_line_cannot_carry_goes_back_on_both_ends() {
        let mut board = microflow_nano().bridge_without_fast_baud();
        let (outcome, at, client, log) = run(&mut board);
        assert_eq!(outcome, Action::Connected { baud: FIRST_BAUD }, "{log:?}");
        assert_eq!(board.sketch_baud(), Some(FIRST_BAUD), "the board went back on its own");
        assert_eq!(board.resets(), 1, "no second boot");
        let switches: Vec<u32> = log
            .iter()
            .filter_map(|(_, a)| if let Action::SwitchBaud { baud } = a { Some(*baud) } else { None })
            .collect();
        assert_eq!(switches, vec![FAST_BAUD, FIRST_BAUD]);
        // The host waits until the board has gone back, and the board answers.
        board.write(at, &client.encode_query_firmware());
        let mut check = FirmataClient::new();
        check.feed(&board.read(at + 100.0));
        assert_eq!(check.firmware_version, "2.6");
        let floor = f64::from(RESET_PULSE_MS) + fixtures::NANO_BOOT_MS;
        assert!(at < floor + 1600.0, "a failed switch costs about a second: {at} ms");
    }

    #[test]
    fn firmware_without_the_baud_switch_connects_where_it_answered() {
        // Native USB (Leonardo, Micro): the feature is not advertised.
        let mut board = ScriptedBoard::nano(57_600).microflow(0x03);
        let (outcome, _, _, log) = run(&mut board);
        assert_eq!(outcome, Action::Connected { baud: FIRST_BAUD });
        assert!(!log.iter().any(|(_, a)| matches!(a, Action::RequestBaud { .. })), "{log:?}");
        // Stock firmware is never asked.
        let mut stock = ScriptedBoard::nano(57_600);
        let (_, _, _, log) = run(&mut stock);
        assert!(!log.iter().any(|(_, a)| matches!(a, Action::RequestBaud { .. })), "{log:?}");
    }

    #[test]
    fn a_host_that_reopens_never_switches_the_baud() {
        // Web Serial: reopening at the fast baud would reset the board.
        let mut board = microflow_nano();
        let (outcome, _, _, log) = run_switching(&mut board, BaudSwitch::Reopen);
        assert_eq!(outcome, Action::Connected { baud: FIRST_BAUD });
        assert!(!log.iter().any(|(_, a)| matches!(a, Action::RequestBaud { .. } | Action::SwitchBaud { .. })));
    }

    #[test]
    fn microflow_firmware_announces_without_the_version_blink() {
        // The scripted board boots in the recorded 3.6 s; the real 2.6 image
        // answers ~2.1 s sooner (`docs/BOARD_CONNECT_TIMINGS.md`). What the
        // probe owes it is not to wait for a blink: it listens.
        let blinkless = fixtures::NANO_BOOT_MS - fixtures::NANO_BLINK_MS;
        let mut board = microflow_nano().booting_in(blinkless);
        let (outcome, at, _, _) = run(&mut board);
        assert_eq!(outcome, Action::Connected { baud: FAST_BAUD });
        assert!(at < blinkless + 200.0, "connected at {at} ms after a {blinkless} ms boot");
    }

    #[test]
    fn the_actions_cross_to_the_browser_as_tagged_camel_case() {
        let json = |action: Action| serde_json::to_string(&action).unwrap();
        assert_eq!(json(Action::Reset { pulse_ms: 50 }), r#"{"type":"reset","pulseMs":50}"#);
        assert_eq!(json(Action::Poll { delay_ms: 10 }), r#"{"type":"poll","delayMs":10}"#);
        assert_eq!(json(Action::QueryCapabilities), r#"{"type":"queryCapabilities"}"#);
        assert_eq!(json(Action::Connected { baud: 57_600 }), r#"{"type":"connected","baud":57600}"#);
        assert_eq!(json(Action::NoFirmata), r#"{"type":"noFirmata"}"#);
        assert_eq!(json(Action::RequestBaud { baud: 250_000 }), r#"{"type":"requestBaud","baud":250000}"#);
        assert_eq!(json(Action::SwitchBaud { baud: 250_000 }), r#"{"type":"switchBaud","baud":250000}"#);
    }

    #[test]
    fn a_firmware_without_a_pin_table_still_connects_at_the_capability_deadline() {
        let mut board = ScriptedBoard::nano(57_600).without_capabilities();
        let (outcome, at, client, _) = run(&mut board);
        assert_eq!(outcome, Action::Connected { baud: 57_600 });
        assert!(client.profile.is_empty());
        assert!(at >= fixtures::NANO_BOOT_MS + f64::from(CAPABILITY_TIMEOUT_MS));
    }

    #[test]
    fn a_slow_bootloader_inside_the_deadline_connects() {
        // 5.5 s from the edge to the announcement: 1.9 s more than measured.
        let mut board = ScriptedBoard::nano(57_600).booting_in(5500.0);
        let (outcome, _, _, _) = run(&mut board);
        assert_eq!(outcome, Action::Connected { baud: 57_600 });
    }

    #[test]
    fn line_noise_before_the_answer_costs_one_requery() {
        // An unterminated sysex start swallows the first answer; the next
        // query's answer still gets through.
        let mut board = ScriptedBoard::nano(115_200).with_noise_after_baud_switch(&[0xF0, 0x55]);
        let (outcome, _, client, _) = run(&mut board);
        // The host starts a fresh codec at the switch, so noise read *after*
        // it is what this covers.
        assert_eq!(outcome, Action::Connected { baud: 115_200 });
        assert_eq!(client.firmware_name, "StandardFirmata.ino");
    }
}
