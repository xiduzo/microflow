//! Byte traces recorded from a real board, and a scripted board that replays
//! them on a simulated clock.
//!
//! The board: an Arduino Nano clone (`ATmega328P`, CH340 bridge `1a86:7523`)
//! running the bundled `StandardFirmata` 2.5, nothing wired. The traces are what
//! `apps/web/src-tauri/src/**/hardware_smoke.rs` read from its port (run with
//! `MICROFLOW_HW_TRACE_DIR` set to this directory to record them again); the
//! timings are that run's medians. They let the probe, the reconcile and the
//! I2C no-ACK throttle be tested against what a board really sends, without one.

use std::collections::VecDeque;

/// Reset edge → firmware announcement complete (bootloader + version blink).
pub const NANO_BOOT_MS: f64 = 3586.0;
/// Of [`NANO_BOOT_MS`], `StandardFirmata`'s version blink: the sketch is running
/// (and its UART buffers what is written) but has not announced itself yet.
pub const NANO_BLINK_MS: f64 = 2125.0;
/// How much later the announcement came with a firmware query written 1 s
/// into the boot: the bootloader's wait for a programmer, started over.
pub const NANO_BOOTLOADER_RESTART_MS: f64 = 530.0;
/// A write this soon after the reset edge did not delay the boot.
pub const BOOTLOADER_GRACE_MS: f64 = 100.0;
/// Firmware query → answer complete, once the sketch runs.
pub const NANO_QUERY_MS: f64 = 10.0;
/// Capability + analog-mapping queries → both answers complete.
pub const NANO_CAPABILITY_MS: f64 = 47.0;

fn parse(hex: &str) -> Vec<u8> {
    hex.split_whitespace().map(|byte| u8::from_str_radix(byte, 16).expect("a hex byte")).collect()
}

/// What the board sends when its sketch starts: `REPORT_VERSION` 2.5, then
/// `REPORT_FIRMWARE` "StandardFirmata.ino" 2.5.
#[must_use]
pub fn nano_boot_announcement() -> Vec<u8> {
    parse(include_str!("nano_ch340_boot.hex"))
}

/// The answer to a firmware query: the announcement without its
/// `REPORT_VERSION`.
#[must_use]
pub fn nano_firmware_report() -> Vec<u8> {
    nano_boot_announcement()[3..].to_vec()
}

/// The answers to a capability query followed by an analog-mapping query: 22
/// pins, `A0`–`A7` on channels 0–7.
#[must_use]
pub fn nano_capabilities() -> Vec<u8> {
    parse(include_str!("nano_ch340_capabilities.hex"))
}

/// One sampling interval of a continuous I2C read of an address nothing
/// answers on (0x42, register 0, 2 bytes): the `STRING_DATA` "I2C: Too few
/// bytes received", then an `I2C_REPLY` carrying no data.
#[must_use]
pub fn nano_i2c_no_ack_interval() -> Vec<u8> {
    parse(include_str!("nano_ch340_i2c_no_ack.hex"))
}

/// `A0`–`A7` reporting with the sampling interval at 1 ms — more than the
/// 57600-baud link carries, so the board sends as fast as the UART drains — with
/// pin-state answers for pin 13 in between. Starts and ends mid-message, as a
/// read does.
#[must_use]
pub fn nano_saturated_analog_stream() -> Vec<u8> {
    parse(include_str!("nano_ch340_analog_saturated.hex"))
}

/// The recorded firmware report, as Microflow's `StandardFirmata` 2.6 sends it.
#[must_use]
pub fn microflow_firmware_report() -> Vec<u8> {
    let mut report = nano_firmware_report();
    // [F0, 79, major, minor, name.., F7]
    report[3] = 6;
    report
}

/// The recorded capability and analog-mapping answers as Microflow's
/// `StandardFirmata` sends them: its I2C pins also advertise
/// [`PIN_MODE_MICROFLOW_I2C`](super::PIN_MODE_MICROFLOW_I2C) with the
/// `features` bit set.
#[must_use]
pub fn microflow_capabilities(features: u8) -> Vec<u8> {
    let recorded = nano_capabilities();
    let mut out = Vec::with_capacity(recorded.len() + 8);
    let end = recorded.iter().position(|&b| b == super::END_SYSEX).expect("a capability frame");
    let mut pin_has_i2c = false;
    let mut i = 0;
    while i <= end {
        let b = recorded[i];
        if i >= 2 && i < end && b == 0x7F {
            if pin_has_i2c {
                out.extend([super::PIN_MODE_MICROFLOW_I2C, features]);
            }
            pin_has_i2c = false;
            out.push(b);
            i += 1;
            continue;
        }
        if i >= 2 && i + 1 < end {
            // a (mode, resolution) pair
            pin_has_i2c |= b == super::MODE_I2C;
            out.extend([b, recorded[i + 1]]);
            i += 2;
            continue;
        }
        out.push(b);
        i += 1;
    }
    out.extend_from_slice(&recorded[end + 1..]);
    out
}

/// A board on a simulated clock: it boots when reset, announces itself, and
/// answers the handshake's queries with the recorded bytes after the recorded
/// delays. Bytes written at another baud than its sketch's are noise to it,
/// and it is silent to a host listening at another baud — as measured.
#[derive(Debug)]
pub struct ScriptedBoard {
    /// The baud its Firmata sketch runs at; `None` for a board without Firmata.
    sketch_baud: Option<u32>,
    host_baud: u32,
    boot_ms: f64,
    resets_on_dtr: bool,
    answers_capabilities: bool,
    noise_after_baud_switch: Vec<u8>,
    /// Microflow's firmware: its feature bits ([`microflow_capabilities`]).
    microflow: Option<u8>,
    /// The bridge cannot carry [`FAST_BAUD`](super::probe::FAST_BAUD).
    bridge_without_fast_baud: bool,
    /// A baud switch not yet confirmed: the baud to go back to, and when.
    baud_revert: Option<(u32, f64)>,
    resets: usize,
    /// When the bootloader hands over to the sketch, and when the sketch has
    /// announced itself and serves its input.
    sketch_starts_at: f64,
    ready_at: f64,
    /// When the board has finished sending everything it owes so far.
    busy_until: f64,
    /// What the board has sent or will send: when each chunk is complete, and
    /// the baud it went out at (`None`: line noise, heard at any baud).
    outbox: VecDeque<(f64, Vec<u8>, Option<u32>)>,
    /// Input not yet forming a whole query.
    pending: Vec<u8>,
}

impl ScriptedBoard {
    /// The recorded Nano with its sketch at `sketch_baud`, long since booted;
    /// the host has the port open at the probe's first baud.
    #[must_use]
    pub fn nano(sketch_baud: u32) -> Self {
        Self {
            sketch_baud: Some(sketch_baud),
            host_baud: super::probe::FIRST_BAUD,
            boot_ms: NANO_BOOT_MS,
            resets_on_dtr: true,
            answers_capabilities: true,
            noise_after_baud_switch: Vec::new(),
            microflow: None,
            bridge_without_fast_baud: false,
            baud_revert: None,
            resets: 0,
            sketch_starts_at: f64::NEG_INFINITY,
            ready_at: f64::NEG_INFINITY,
            busy_until: f64::NEG_INFINITY,
            outbox: VecDeque::new(),
            pending: Vec::new(),
        }
    }

    /// A board that resets but runs no Firmata: it never sends a byte.
    #[must_use]
    pub fn silent() -> Self {
        Self { sketch_baud: None, ..Self::nano(0) }
    }

    /// A board whose reset line the host cannot pulse (native USB).
    #[must_use]
    pub fn ignoring_reset(mut self) -> Self {
        self.resets_on_dtr = false;
        self
    }

    /// A firmware that reports itself but answers no capability query.
    #[must_use]
    pub fn without_capabilities(mut self) -> Self {
        self.answers_capabilities = false;
        self
    }

    /// A board that takes `boot_ms` from the reset edge to its announcement.
    #[must_use]
    pub fn booting_in(mut self, boot_ms: f64) -> Self {
        self.boot_ms = boot_ms;
        self
    }

    /// Bytes the host reads right after it switches baud, ahead of any answer.
    #[must_use]
    pub fn with_noise_after_baud_switch(mut self, noise: &[u8]) -> Self {
        self.noise_after_baud_switch = noise.to_vec();
        self
    }

    /// Microflow's `StandardFirmata` 2.6 with the `features` bit set
    /// ([`MicroflowFeatures`](super::MicroflowFeatures)): it reports 2.6,
    /// advertises the features on its I2C pins, and switches its baud when
    /// asked (with [`MicroflowFeatures::BAUD`](super::MicroflowFeatures::BAUD)).
    #[must_use]
    pub fn microflow(mut self, features: u8) -> Self {
        self.microflow = Some(features);
        self
    }

    /// A bridge chip whose driver cannot set [`FAST_BAUD`](super::probe::FAST_BAUD):
    /// nothing gets through at it.
    #[must_use]
    pub fn bridge_without_fast_baud(mut self) -> Self {
        self.bridge_without_fast_baud = true;
        self
    }

    /// The baud the sketch runs at now.
    #[must_use]
    pub fn sketch_baud(&self) -> Option<u32> {
        self.sketch_baud
    }

    /// How many times the board has been reset.
    #[must_use]
    pub fn resets(&self) -> usize {
        self.resets
    }

    /// The asserting DTR edge at `now`.
    pub fn reset(&mut self, now: f64) {
        if !self.resets_on_dtr {
            return;
        }
        self.resets += 1;
        self.outbox.clear();
        self.pending.clear();
        // A reset starts the sketch at its default baud.
        if let Some((baud, _)) = self.baud_revert.take() {
            self.sketch_baud = Some(baud);
        }
        if self.microflow.is_some() && self.sketch_baud.is_some() {
            self.sketch_baud = Some(super::probe::FIRST_BAUD);
        }
        self.ready_at = now + self.boot_ms;
        self.sketch_starts_at = self.ready_at - NANO_BLINK_MS.min(self.boot_ms);
        self.busy_until = self.ready_at;
        if self.sketch_baud.is_some() {
            let mut announcement = nano_boot_announcement();
            if self.microflow.is_some() {
                announcement.truncate(3);
                announcement.extend(microflow_firmware_report());
            }
            self.outbox.push_back((self.ready_at, announcement, self.sketch_baud));
        }
    }

    /// The host switches the open port to `baud`.
    pub fn set_baud(&mut self, baud: u32) {
        self.host_baud = baud;
        if !self.noise_after_baud_switch.is_empty() {
            let noise = std::mem::take(&mut self.noise_after_baud_switch);
            self.outbox.push_front((f64::NEG_INFINITY, noise, None));
        }
    }

    /// The bootloader starts its wait over: everything the boot leads to is
    /// `by` later.
    fn delay_boot(&mut self, by: f64) {
        self.sketch_starts_at += by;
        self.ready_at += by;
        self.busy_until += by;
        for (at, _, _) in &mut self.outbox {
            *at += by;
        }
    }

    fn hears_the_host(&self) -> bool {
        self.sketch_baud == Some(self.host_baud) && self.line_carries(self.host_baud)
    }

    fn line_carries(&self, baud: u32) -> bool {
        !(self.bridge_without_fast_baud && baud == super::probe::FAST_BAUD)
    }

    /// An unconfirmed baud switch goes back once its time is up.
    fn settle(&mut self, now: f64) {
        if let Some((baud, at)) = self.baud_revert {
            if now >= at {
                self.sketch_baud = Some(baud);
                self.baud_revert = None;
            }
        }
    }

    /// The host writes `bytes` at `now`. The bootloader swallows them — and,
    /// past its first moments, waits for a programmer all over again; the
    /// sketch buffers them through its start-up and answers in order.
    pub fn write(&mut self, now: f64, bytes: &[u8]) {
        self.settle(now);
        if now < self.sketch_starts_at {
            let bootloader_since = self.ready_at - self.boot_ms;
            if now - bootloader_since > BOOTLOADER_GRACE_MS {
                self.delay_boot(NANO_BOOTLOADER_RESTART_MS);
            }
            return;
        }
        if !self.hears_the_host() {
            return;
        }
        self.pending.extend_from_slice(bytes);
        while let Some(end) = self.pending.iter().position(|&b| b == super::END_SYSEX) {
            let frame: Vec<u8> = self.pending.drain(..=end).collect();
            let (answer, takes) = match frame.as_slice() {
                [super::START_SYSEX, super::REPORT_FIRMWARE, super::END_SYSEX] => {
                    let report = if self.microflow.is_some() { microflow_firmware_report() } else { nano_firmware_report() };
                    (report, NANO_QUERY_MS)
                }
                [super::START_SYSEX, super::MICROFLOW_BAUD, a, b, c, super::END_SYSEX] => {
                    let Some(features) = self.microflow else { continue };
                    let wanted = u32::from(*a) | (u32::from(*b) << 7) | (u32::from(*c) << 14);
                    let current = self.sketch_baud.unwrap_or(0);
                    let client = super::FirmataClient::new();
                    if features & super::MicroflowFeatures::BAUD == 0 {
                        (client.encode_baud_request(0), NANO_QUERY_MS)
                    } else if wanted == current {
                        self.baud_revert = None;
                        (client.encode_baud_request(current), NANO_QUERY_MS)
                    } else {
                        // Acknowledged at the old baud, then switched.
                        self.busy_until = self.busy_until.max(now) + NANO_QUERY_MS;
                        self.outbox.push_back((self.busy_until, client.encode_baud_request(wanted), self.sketch_baud));
                        self.sketch_baud = Some(wanted);
                        self.baud_revert = Some((current, self.busy_until + f64::from(super::probe::BOARD_BAUD_REVERT_MS)));
                        self.pending.clear();
                        return;
                    }
                }
                [super::START_SYSEX, super::CAPABILITY_QUERY, super::END_SYSEX] if self.answers_capabilities => {
                    let both = self.capabilities();
                    let split = both.iter().position(|&b| b == super::END_SYSEX).map_or(both.len(), |i| i + 1);
                    (both[..split].to_vec(), NANO_CAPABILITY_MS - 4.0)
                }
                [super::START_SYSEX, super::ANALOG_MAPPING_QUERY, super::END_SYSEX] if self.answers_capabilities => {
                    let both = self.capabilities();
                    let split = both.iter().position(|&b| b == super::END_SYSEX).map_or(both.len(), |i| i + 1);
                    (both[split..].to_vec(), 4.0)
                }
                _ => continue,
            };
            self.busy_until = self.busy_until.max(now) + takes;
            self.outbox.push_back((self.busy_until, answer, self.sketch_baud));
        }
    }

    fn capabilities(&self) -> Vec<u8> {
        self.microflow.map_or_else(nano_capabilities, microflow_capabilities)
    }

    /// Everything the host's port has received by `now` and not yet read.
    pub fn read(&mut self, now: f64) -> Vec<u8> {
        self.settle(now);
        let mut bytes = Vec::new();
        while self.outbox.front().is_some_and(|(at, _, _)| *at <= now) {
            let (_, chunk, baud) = self.outbox.pop_front().expect("checked");
            // A chunk sent at another baud reads as silence (measured: no
            // bytes at all, not garbage); injected noise has no baud.
            if baud.map_or(true, |baud| baud == self.host_baud && self.line_carries(baud)) {
                bytes.extend(chunk);
            }
        }
        bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firmata::{FirmataClient, Message};

    /// A codec that has been through the recorded handshake.
    fn connected() -> FirmataClient {
        let mut client = FirmataClient::new();
        client.feed(&nano_boot_announcement());
        client.feed(&nano_capabilities());
        client
    }

    #[test]
    fn the_recorded_handshake_decodes_to_the_boards_firmware_and_pins() {
        let client = connected();
        assert_eq!(client.protocol_version, "2.5");
        assert_eq!((client.firmware_name.as_str(), client.firmware_version.as_str()), ("StandardFirmata.ino", "2.5"));
        let pins = client.profile.pin_infos();
        assert_eq!(pins.len(), 22, "D0–D13, A0–A7");
        let analog: Vec<i32> = pins.iter().map(|p| p.analog_channel).filter(|&c| c >= 0).collect();
        assert_eq!(analog, (0..8).collect::<Vec<_>>());
        assert_eq!(pins[20].analog_channel, 6, "A6 is analog-only pin 20");
    }

    #[test]
    fn the_recorded_no_ack_interval_is_one_error_string_and_one_empty_reply() {
        let mut client = connected();
        let parsed = client.feed(&nano_i2c_no_ack_interval());
        assert_eq!(parsed, vec![Message::StringData, Message::I2cReply]);
        assert_eq!(client.strings, vec!["I2C: Too few bytes received".to_string()]);
        assert_eq!(client.i2c_data.len(), 1);
        assert_eq!((client.i2c_data[0].address, client.i2c_data[0].register), (0x42, 0));
        assert_eq!(client.i2c_data[0].data.len(), 0);
    }

    #[test]
    fn the_saturated_analog_stream_decodes_the_same_however_the_reads_chunk_it() {
        let trace = nano_saturated_analog_stream();
        assert_eq!(trace.len(), 5888, "a second of a 57600-baud link, full");
        let decode = |chunk: usize| {
            let mut client = connected();
            let mut analog = 0;
            for bytes in trace.chunks(chunk) {
                analog += client.feed(bytes).iter().filter(|m| **m == Message::Analog).count();
            }
            let values: Vec<i32> = client.pins[14..22].iter().map(|pin| pin.value).collect();
            (analog, client.take_dropped_bytes(), client.pending_bytes(), values)
        };
        let whole = decode(trace.len());
        // Eight channels as fast as the UART drains: about 245 reports a
        // second each, less the bytes the pin-state answers in between took.
        assert!((1700..=1963).contains(&whole.0), "{} analog reports", whole.0);
        assert_eq!(whole.1, 0, "no frame was given up on");
        assert!(whole.2 < 3, "at most the cut-off last message is pending");
        for chunk in [1, 3, 7, 32, 64, 255] {
            assert_eq!(decode(chunk), whole, "in reads of {chunk} bytes");
        }
    }
}
