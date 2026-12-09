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
//!
//! The numbers are sized from a Nano clone (CH340, `StandardFirmata` 2.5),
//! measured by `apps/web/src-tauri/src/hardware/hardware_smoke.rs`; see
//! `docs/BOARD_CONNECT_TIMINGS.md`.

use serde::Serialize;
use ts_rs::TS;

/// Baud rates to try, in order. `StandardFirmata`'s own default is 57600, so it
/// comes first; 115200 is what most third-party sketches ship with.
pub const BAUD_RATES: [u32; 2] = [57_600, 115_200];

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

/// What the host's detection codec has decoded since the probe began (or
/// since the last [`Action::SetBaud`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Observed {
    /// A firmware report (`REPORT_FIRMWARE`) has been decoded.
    pub firmware: bool,
    /// The analog-mapping response — the last answer the probe asks for — has
    /// been decoded.
    pub analog_mapping: bool,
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
}

/// One probe of one open port. See the module docs.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    switch: BaudSwitch,
    phase: Phase,
}

impl Probe {
    #[must_use]
    pub fn new(switch: BaudSwitch) -> Self {
        Self { switch, phase: Phase::Start { baud: 0 } }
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
                if observed.analog_mapping || now_ms >= deadline_ms {
                    Action::Connected { baud: BAUD_RATES[baud] }
                } else {
                    Action::Poll { delay_ms: POLL_MS }
                }
            }
        }
    }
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
        let mut probe = Probe::new(switch);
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
                Action::Poll { delay_ms } => {
                    now += f64::from(delay_ms);
                    observe(&mut observed, &client.feed(&board.read(now)));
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

    #[test]
    fn the_actions_cross_to_the_browser_as_tagged_camel_case() {
        let json = |action: Action| serde_json::to_string(&action).unwrap();
        assert_eq!(json(Action::Reset { pulse_ms: 50 }), r#"{"type":"reset","pulseMs":50}"#);
        assert_eq!(json(Action::Poll { delay_ms: 10 }), r#"{"type":"poll","delayMs":10}"#);
        assert_eq!(json(Action::QueryCapabilities), r#"{"type":"queryCapabilities"}"#);
        assert_eq!(json(Action::Connected { baud: 57_600 }), r#"{"type":"connected","baud":57600}"#);
        assert_eq!(json(Action::NoFirmata), r#"{"type":"noFirmata"}"#);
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
