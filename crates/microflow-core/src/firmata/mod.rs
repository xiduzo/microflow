//! Sans-IO Firmata client — the platform-independent half of board comms.
//!
//! This is a faithful reimplementation of the `firmata-rs` `Board` state
//! machine with the **transport removed**. Where `firmata-rs` couples protocol
//! to a `Read + Write` connection (so it only works where blocking serial I/O
//! exists — i.e. the native desktop, never `wasm32`), this client is pure:
//!
//! - **Encoders** ([`FirmataClient::encode_*`]) return the wire bytes to send
//!   instead of writing them. The caller owns the transport and does the write.
//! - **Decoding** ([`FirmataClient::feed`]) takes whatever bytes the transport
//!   read — any chunking — and parses as many complete Firmata messages as are
//!   present, updating the cached pin table / I2C buffer exactly as
//!   `firmata-rs` does. Partial trailing bytes are buffered until the rest
//!   arrives.
//!
//! Because there is no I/O, async, or clock, the module compiles identically
//! for native and `wasm32`: the desktop feeds it bytes from `serialport`, the
//! browser feeds it bytes from the Web Serial API, and both get byte-identical
//! protocol behaviour from this single source of truth.
//!
//! ## Parity with `firmata-rs`
//!
//! The value-level decode (digital pins only updated while in an input mode,
//! I2C parsing, the octal protocol-version formatting) follows `firmata-rs`. Where
//! `firmata-rs` was wrong for real boards this client is not:
//!
//! - **Pins come from the board.** The capability and analog-mapping responses
//!   build a [`PinProfile`]; an analog report for channel `n` lands on the pin
//!   the board maps to `n` (`firmata-rs` hard-codes `n + 14`, the Uno layout).
//! - **Framing.** `firmata-rs` blindly `read_exact(3)`s every message; this
//!   client is length-aware, re-syncs on a stray byte, and ends a sysex frame
//!   at any status byte, so a frame cut short costs that frame only.
//! - **Text.** The firmware name is recombined from its 7-bit pairs.

use serde::{Deserialize, Serialize};

mod profile;
pub use profile::{
    analog_write_lights_from, mode_name, PinCaps, PinInfo, PinLabel, PinProfile, ANALOG_WRITE_ON_THRESHOLD, MAX_PINS,
    UNO_FIRST_ANALOG_PIN,
};

// --- Protocol constants (mirrors firmata-rs) --------------------------------

pub const ANALOG_MAPPING_QUERY: u8 = 0x69;
pub const ANALOG_MAPPING_RESPONSE: u8 = 0x6A;
pub const CAPABILITY_QUERY: u8 = 0x6B;
pub const CAPABILITY_RESPONSE: u8 = 0x6C;
pub const EXTENDED_ANALOG: u8 = 0x6F;
pub const STRING_DATA: u8 = 0x71;
pub const I2C_REQUEST: u8 = 0x76;
pub const I2C_REPLY: u8 = 0x77;
pub const I2C_CONFIG: u8 = 0x78;
pub const I2C_MODE_WRITE: u8 = 0x00;
pub const I2C_MODE_READ: u8 = 0x01;
/// I2C read-continuously mode (bits `0b10`): the board auto-reads and streams
/// `I2C_REPLY` frames every `samplingInterval` ms until `STOP_READING`.
pub const I2C_MODE_READ_CONTINUOUS: u8 = 0x02;
pub const REPORT_FIRMWARE: u8 = 0x79;
/// `SAMPLING_INTERVAL` sysex: sets the period (ms) of the board's main report
/// loop — both analog reporting and continuous I2C reads stream at this rate.
/// The runtime never sets it: it polls I2C devices itself, so the analog rate
/// stays at the firmware's 19 ms.
pub const SAMPLING_INTERVAL: u8 = 0x7A;
pub const PROTOCOL_VERSION: u8 = 0xF9;
/// Microflow's `MICROFLOW_BAUD` sysex (a user-defined id): ask the board to
/// switch its serial baud. It answers with the same frame carrying the baud it
/// switches to (0: not applicable, a native-USB board). See
/// [`FirmataClient::encode_baud_request`].
pub const MICROFLOW_BAUD: u8 = 0x0C;
pub const SYSEX_REALTIME: u8 = 0x7F;
pub const START_SYSEX: u8 = 0xF0;
pub const END_SYSEX: u8 = 0xF7;
pub const PIN_MODE: u8 = 0xF4;
pub const REPORT_DIGITAL: u8 = 0xD0;
pub const REPORT_ANALOG: u8 = 0xC0;
pub const DIGITAL_MESSAGE: u8 = 0x90;
pub const DIGITAL_MESSAGE_BOUND: u8 = 0x9F;
pub const ANALOG_MESSAGE: u8 = 0xE0;
pub const ANALOG_MESSAGE_BOUND: u8 = 0xEF;

// --- Pin modes (mirrors runtime::pin_mode) ----------------------------------

pub const MODE_INPUT: u8 = 0;
pub const MODE_OUTPUT: u8 = 1;
pub const MODE_ANALOG: u8 = 2;
pub const MODE_PWM: u8 = 3;
pub const MODE_SERVO: u8 = 4;
pub const MODE_I2C: u8 = 6;
pub const MODE_PULLUP: u8 = 11;

// --- Decoded state ----------------------------------------------------------

/// An available pin mode and its resolution (bits), as reported by the board's
/// capability response.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Mode {
    pub mode: u8,
    pub resolution: u8,
}

/// The cached live state of a single pin: `value` is the last value seen
/// (incoming reports) or set (outgoing writes); `mode` is the last mode set.
/// What the pin *can* do lives in the client's [`PinProfile`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    pub value: i32,
    pub mode: u8,
}

/// An I2C reply decoded from the board.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct I2cReply {
    pub address: i32,
    pub register: i32,
    pub data: Vec<u8>,
}

/// The kind of message parsed from the stream. Carries no payload — the
/// payload has already been folded into the client's cached state (`pins`,
/// `i2c_data`, firmware fields); callers diff that state to surface changes,
/// exactly as the desktop reader loop already does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Message {
    ProtocolVersion,
    Analog,
    Digital,
    EmptyResponse,
    AnalogMappingResponse,
    CapabilityResponse,
    ReportFirmware,
    I2cReply,
    /// A `STRING_DATA` sysex — `StandardFirmata`'s `Firmata.sendString`, used for
    /// human-readable diagnostics (notably I2C failures like
    /// "I2C: Too few bytes received"). Decoded text lands in `strings`.
    StringData,
    /// A `MICROFLOW_BAUD` answer; the baud lands in `baud_ack`.
    BaudAck,
}

// --- The client -------------------------------------------------------------

/// A transport-free Firmata client: encode commands to bytes, feed it incoming
/// bytes, read the resulting cached state. Holds no I/O handle, so it is
/// `Send + Sync`-trivial and `wasm32`-clean.
#[derive(Debug, Default)]
pub struct FirmataClient {
    pub pins: Vec<Pin>,
    /// What each pin can do, from the capability and analog-mapping responses
    /// (or a host's seed, [`set_profile`](Self::set_profile)).
    pub profile: PinProfile,
    pub i2c_data: Vec<I2cReply>,
    /// Decoded `STRING_DATA` diagnostics from the board (e.g. I2C errors).
    /// Callers drain + surface these; the codec only accumulates.
    pub strings: Vec<String>,
    pub protocol_version: String,
    pub firmware_name: String,
    pub firmware_version: String,
    /// The baud of the last `MICROFLOW_BAUD` answer (0: the board has none to
    /// switch).
    pub baud_ack: Option<u32>,
    /// Bytes received but not yet forming a complete message. Everything before
    /// `rx_pos` is already consumed and is dropped by `compact` once per `feed`.
    rx: Vec<u8>,
    /// Read cursor into `rx`; `rx[rx_pos..]` is the pending stream.
    rx_pos: usize,
    /// How many pending bytes have already been scanned for `END_SYSEX` without
    /// a hit. Reset by `consume`, so it is only ever non-zero while a partial
    /// sysex frame is buffered.
    sysex_scanned: usize,
    /// Bytes given up on since the last [`take_dropped_bytes`](Self::take_dropped_bytes)
    /// because the frame they started never completed within
    /// [`MAX_PENDING_BYTES`].
    dropped_bytes: usize,
}

/// The most bytes the codec holds while it waits for a frame to complete.
/// The largest frame a board sends is the capability response: a Mega 2560
/// on `ConfigurableFirmata` advertises ~10 modes on each of 70 pins, ~1.5 KB.
/// A sysex still open past this bound lost its `END_SYSEX` on the wire; left
/// alone it would grow the buffer forever and hold every report behind it.
pub const MAX_PENDING_BYTES: usize = 4096;

impl FirmataClient {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Describe the board's pins (the runtime's seed from the host's detection
    /// codec), sizing the live pin table to match.
    pub fn set_profile(&mut self, profile: PinProfile) {
        self.pins = vec![Pin::default(); profile.len()];
        self.profile = profile;
    }

    /// Grow the pin table so `idx` is addressable. `firmata-rs` would panic on
    /// an out-of-range index (it relies on the capability response having sized
    /// `pins` first); growing instead is harmless for the normal post-capability
    /// path and removes a latent panic when a command races detection.
    fn ensure_pin(&mut self, idx: usize) {
        if self.pins.len() <= idx {
            self.pins.resize_with(idx + 1, Pin::default);
        }
    }

    // --- Encoders: return wire bytes; caller writes them ------------------

    /// `[PIN_MODE, pin, mode]`. Caches the mode so `encode_digital_write` knows
    /// which port pins to OR together.
    pub fn encode_set_pin_mode(&mut self, pin: u8, mode: u8) -> Vec<u8> {
        self.ensure_pin(pin as usize);
        self.pins[pin as usize].mode = mode;
        vec![PIN_MODE, pin, mode]
    }

    /// Digital write. Mirrors `firmata-rs`: caches the pin value, then emits the
    /// whole 8-pin port byte built from the cached values of that port.
    pub fn encode_digital_write(&mut self, pin: u8, value: bool) -> Vec<u8> {
        self.ensure_pin(pin as usize);
        let level = i32::from(value);
        self.pins[pin as usize].value = level;

        let port = (pin / 8) as usize;
        self.ensure_pin(port * 8 + 7);
        let mut port_value = 0i32;
        for i in 0..8 {
            if self.pins[port * 8 + i].value != 0 {
                port_value |= 1 << i;
            }
        }
        vec![
            DIGITAL_MESSAGE | port as u8,
            port_value as u8 & SYSEX_REALTIME,
            (port_value >> 7) as u8 & SYSEX_REALTIME,
        ]
    }

    /// Analog (PWM / servo) write. `ANALOG_MESSAGE` carries the pin in its
    /// status byte's low nibble and 14 bits of value, so a pin past 15 (a Mega's
    /// PWM pins 44..46, its servos up to 49) or a larger value goes out as
    /// `EXTENDED_ANALOG` — the short form would land on `pin & 0x0F`.
    pub fn encode_analog_write(&mut self, pin: u8, value: u16) -> Vec<u8> {
        self.ensure_pin(pin as usize);
        self.pins[pin as usize].value = i32::from(value);
        if pin <= 0x0F && value <= 0x3FFF {
            return vec![
                ANALOG_MESSAGE | pin,
                value as u8 & SYSEX_REALTIME,
                (value >> 7) as u8 & SYSEX_REALTIME,
            ];
        }
        let mut frame = vec![
            START_SYSEX,
            EXTENDED_ANALOG,
            pin & SYSEX_REALTIME,
            value as u8 & SYSEX_REALTIME,
            (value >> 7) as u8 & SYSEX_REALTIME,
        ];
        if value > 0x3FFF {
            frame.push((value >> 14) as u8 & SYSEX_REALTIME);
        }
        frame.push(END_SYSEX);
        frame
    }

    /// `[REPORT_DIGITAL | port, state]`.
    #[must_use]
    pub fn encode_report_digital(&self, port: u8, enabled: bool) -> Vec<u8> {
        vec![REPORT_DIGITAL | port, u8::from(enabled)]
    }

    /// `[REPORT_ANALOG | channel, state]`.
    #[must_use]
    pub fn encode_report_analog(&self, analog_channel: u8, enabled: bool) -> Vec<u8> {
        vec![REPORT_ANALOG | analog_channel, u8::from(enabled)]
    }

    /// `[F0, I2C_CONFIG, delay_lsb, delay_msb, F7]` — the read-delay (µs) the
    /// board waits between a register write and the read-back.
    ///
    /// Sysex data is **7-bit**: the firmware reassembles `argv[0] + (argv[1] << 7)`
    /// (`StandardFirmata` `case I2C_CONFIG`), so the value is split low-7 / next-7,
    /// NOT low-8 / high-8 like a plain `u16`. That also caps the delay at
    /// `127 + (127 << 7) = 16383` µs (≈16.4ms) — anything larger silently wraps,
    /// and a high byte ≥ 0x80 would set a status bit mid-sysex and corrupt the
    /// frame. Callers must keep `delay <= 16383`.
    #[must_use]
    pub fn encode_i2c_config(&self, delay: i32) -> Vec<u8> {
        vec![
            START_SYSEX,
            I2C_CONFIG,
            delay as u8 & SYSEX_REALTIME,
            (delay >> 7) as u8 & SYSEX_REALTIME,
            END_SYSEX,
        ]
    }

    /// One-shot I2C read of `size` bytes from `address`.
    #[must_use]
    pub fn encode_i2c_read(&self, address: i32, size: i32) -> Vec<u8> {
        vec![
            START_SYSEX,
            I2C_REQUEST,
            address as u8,
            I2C_MODE_READ << 3,
            size as u8 & SYSEX_REALTIME,
            (size >> 7) as u8 & SYSEX_REALTIME,
            END_SYSEX,
        ]
    }

    /// I2C write of `data` to `address` (each byte split into two 7-bit bytes).
    #[must_use]
    pub fn encode_i2c_write(&self, address: i32, data: &[u8]) -> Vec<u8> {
        let mut buf = vec![START_SYSEX, I2C_REQUEST, address as u8, I2C_MODE_WRITE << 3];
        for &b in data {
            buf.push(b & SYSEX_REALTIME);
            buf.push((i32::from(b) >> 7) as u8 & SYSEX_REALTIME);
        }
        buf.push(END_SYSEX);
        buf
    }

    /// Start a continuous I2C read: the board re-writes `register` then reads
    /// `size` bytes every `samplingInterval` ms and streams each as `I2C_REPLY`,
    /// with no further requests from us. The register is sent inline (the
    /// firmware's `argc == 6` path) so the device's address pointer is reset
    /// before every read — required for auto-increment sensors like the TCS34725.
    ///
    /// Sends a STOP between the register write and the read (no repeated-start).
    /// A repeated-start would let a hold-master sensor (SHT21/HTU21) clock-stretch
    /// through its conversion inside the read, which on a classic AVR with no Wire
    /// timeout HANGS the shared bus — taking every other I2C device down with it.
    /// Those sensors must be read in *no-hold* mode (NACK-until-ready) instead.
    #[must_use]
    pub fn encode_i2c_read_continuous(&self, address: i32, register: i32, size: i32) -> Vec<u8> {
        vec![
            START_SYSEX,
            I2C_REQUEST,
            address as u8,
            I2C_MODE_READ_CONTINUOUS << 3,
            register as u8 & SYSEX_REALTIME,
            (register >> 7) as u8 & SYSEX_REALTIME,
            size as u8 & SYSEX_REALTIME,
            (size >> 7) as u8 & SYSEX_REALTIME,
            END_SYSEX,
        ]
    }

    /// One-shot I2C read of `size` bytes from `register` of `address`: the
    /// continuous read's request, asked once. The reply names the register, so
    /// it routes to the node that streams it.
    #[must_use]
    pub fn encode_i2c_read_register(&self, address: i32, register: i32, size: i32) -> Vec<u8> {
        let mut frame = self.encode_i2c_read_continuous(address, register, size);
        frame[3] = I2C_MODE_READ << 3;
        frame
    }

    /// Arm an I2C stream (Microflow firmware, [`MicroflowFeatures::STREAMS`]):
    /// the board reads `size` bytes from `register` of `address` every
    /// `interval_ms`, on its own clock, and sends each as `I2C_REPLY`. The
    /// first read is one interval away. Arming the same address and register
    /// again changes the stream in place. `interval_ms` is clamped to
    /// 1..=16383 (two 7-bit bytes).
    ///
    /// Stock firmware must not get this frame: it reads `argc != 6` as "no
    /// register" and would read the register number as the length.
    #[must_use]
    pub fn encode_i2c_stream(&self, address: i32, register: i32, size: i32, interval_ms: u32) -> Vec<u8> {
        let interval = interval_ms.clamp(1, 0x3FFF);
        let mut frame = self.encode_i2c_read_continuous(address, register, size);
        frame.pop();
        frame.extend([(interval & 0x7F) as u8, (interval >> 7) as u8 & SYSEX_REALTIME, END_SYSEX]);
        frame
    }

    /// Stop the I2C stream of `register` of `address` (Microflow firmware):
    /// `STOP_READING` with the register, which stops exactly that stream.
    #[must_use]
    pub fn encode_i2c_stop_stream(&self, address: i32, register: i32) -> Vec<u8> {
        vec![
            START_SYSEX,
            I2C_REQUEST,
            address as u8,
            0b11 << 3,
            register as u8 & SYSEX_REALTIME,
            (register >> 7) as u8 & SYSEX_REALTIME,
            END_SYSEX,
        ]
    }

    /// `I2C_CONFIG` with the bus clock (Microflow firmware,
    /// [`MicroflowFeatures::I2C_CLOCK`]): `[delay µs, clock kHz]`, each two
    /// 7-bit bytes. The delay is applied as given, 0 included. Stock firmware
    /// reads the delay and ignores the rest, except that it keeps its old
    /// delay for a 0.
    #[must_use]
    pub fn encode_i2c_config_clock(&self, delay: i32, clock_khz: u16) -> Vec<u8> {
        let mut frame = self.encode_i2c_config(delay);
        frame.pop();
        frame.extend([(clock_khz & 0x7F) as u8, (clock_khz >> 7) as u8 & SYSEX_REALTIME, END_SYSEX]);
        frame
    }

    /// `MICROFLOW_BAUD` (Microflow firmware, [`MicroflowFeatures::BAUD`]):
    /// switch to `baud`. The board answers at the old baud, switches, and
    /// switches back after a second unless the same request arrives at the new
    /// baud — which the host sends to confirm. 21 bits in three 7-bit bytes.
    #[must_use]
    pub fn encode_baud_request(&self, baud: u32) -> Vec<u8> {
        vec![
            START_SYSEX,
            MICROFLOW_BAUD,
            (baud & 0x7F) as u8,
            ((baud >> 7) & 0x7F) as u8,
            ((baud >> 14) & 0x7F) as u8,
            END_SYSEX,
        ]
    }

    /// Drop whatever is buffered waiting for a frame to complete: the bytes
    /// read around a baud switch are noise. The decoded state stays.
    pub fn discard_pending(&mut self) {
        self.rx.clear();
        self.rx_pos = 0;
        self.sysex_scanned = 0;
    }

    /// Stop continuous I2C reading for `address` (mode bits `0b11`).
    #[must_use]
    pub fn encode_i2c_stop_reading(&self, address: i32) -> Vec<u8> {
        vec![START_SYSEX, I2C_REQUEST, address as u8, 0b11 << 3, END_SYSEX]
    }

    /// `[F0, SAMPLING_INTERVAL, ms_lsb, ms_msb, F7]` — sets the board report-loop
    /// period. Governs the streaming rate of continuous I2C reads (and analog).
    #[must_use]
    pub fn encode_sampling_interval(&self, interval_ms: i32) -> Vec<u8> {
        vec![
            START_SYSEX,
            SAMPLING_INTERVAL,
            interval_ms as u8 & SYSEX_REALTIME,
            (interval_ms >> 7) as u8 & SYSEX_REALTIME,
            END_SYSEX,
        ]
    }

    /// Raw sysex: `[F0, command, data.., F7]`. Data must already be 7-bit.
    #[must_use]
    pub fn encode_sysex(&self, command: u8, data: &[u8]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(data.len() + 3);
        buf.push(START_SYSEX);
        buf.push(command);
        buf.extend_from_slice(data);
        buf.push(END_SYSEX);
        buf
    }

    #[must_use]
    pub fn encode_query_firmware(&self) -> Vec<u8> {
        vec![START_SYSEX, REPORT_FIRMWARE, END_SYSEX]
    }

    #[must_use]
    pub fn encode_query_capabilities(&self) -> Vec<u8> {
        vec![START_SYSEX, CAPABILITY_QUERY, END_SYSEX]
    }

    #[must_use]
    pub fn encode_query_analog_mapping(&self) -> Vec<u8> {
        vec![START_SYSEX, ANALOG_MAPPING_QUERY, END_SYSEX]
    }

    // --- Decoder ----------------------------------------------------------

    /// Feed bytes read from the transport. Parses every complete message now in
    /// the buffer, folding each into the cached state, and returns the kinds
    /// parsed (in order). Incomplete trailing bytes are retained for the next
    /// call.
    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Message> {
        self.rx.extend_from_slice(bytes);
        let mut out = Vec::new();
        loop {
            match self.parse_one() {
                Step::Parsed(msg) => out.push(msg),
                Step::Skipped => {}
                // A frame still open past the bound will not complete: drop its
                // first byte and parse on, so the reports buffered behind it
                // come through and the buffer stays bounded.
                Step::Incomplete if self.pending_bytes() > MAX_PENDING_BYTES => {
                    self.consume(1);
                    self.dropped_bytes += 1;
                }
                Step::Incomplete => break,
            }
        }
        self.compact();
        out
    }

    /// Bytes dropped by the [`MAX_PENDING_BYTES`] bound since the last call.
    pub fn take_dropped_bytes(&mut self) -> usize {
        std::mem::take(&mut self.dropped_bytes)
    }

    /// Number of bytes currently buffered awaiting completion (test/debug aid).
    #[must_use]
    pub fn pending_bytes(&self) -> usize {
        self.rx.len() - self.rx_pos
    }

    /// Drop the consumed prefix. Called once per [`feed`](Self::feed), so the
    /// remainder is moved at most once per transport read no matter how many
    /// messages that read carried.
    fn compact(&mut self) {
        if self.rx_pos == 0 {
            return;
        }
        if self.rx_pos == self.rx.len() {
            self.rx.clear();
        } else {
            self.rx.drain(..self.rx_pos);
        }
        self.rx_pos = 0;
    }

    /// Advance the read cursor past `n` consumed bytes. O(1) — the memmove is
    /// deferred to [`compact`](Self::compact).
    #[inline]
    fn consume(&mut self, n: usize) {
        self.rx_pos += n;
        self.sysex_scanned = 0;
    }

    #[allow(clippy::too_many_lines)]
    fn parse_one(&mut self) -> Step {
        let p = self.rx_pos;
        let avail = self.rx.len() - p;
        let Some(&cmd) = self.rx.get(p) else {
            return Step::Incomplete;
        };

        match cmd {
            PROTOCOL_VERSION => {
                let Some(&[major, minor]) = self.rx.get(p + 1..p + 3) else {
                    return Step::Incomplete;
                };
                self.protocol_version = format!("{major:o}.{minor:o}");
                self.consume(3);
                Step::Parsed(Message::ProtocolVersion)
            }
            ANALOG_MESSAGE..=ANALOG_MESSAGE_BOUND => {
                let Some(&[lsb, msb]) = self.rx.get(p + 1..p + 3) else {
                    return Step::Incomplete;
                };
                let value = i32::from(lsb) | (i32::from(msb) << 7);
                self.set_analog_value(cmd & 0x0F, value);
                self.consume(3);
                Step::Parsed(Message::Analog)
            }
            DIGITAL_MESSAGE..=DIGITAL_MESSAGE_BOUND => {
                let Some(&[lsb, msb]) = self.rx.get(p + 1..p + 3) else {
                    return Step::Incomplete;
                };
                let port = usize::from(cmd & 0x0F);
                let value = i32::from(lsb) | (i32::from(msb) << 7);
                for i in 0..8 {
                    // Update input pins from the port report; skip OUTPUT/PWM/etc
                    // so a digital-write echo can't clobber the host's cached
                    // output state. A pull-up button reports in MODE_PULLUP — the
                    // common, correct wiring for a simple button — so it must be
                    // accepted here too, not just bare MODE_INPUT, or its value
                    // never updates and the node looks dead.
                    if let Some(pin) = self.pins.get_mut(8 * port + i) {
                        if matches!(pin.mode, MODE_INPUT | MODE_PULLUP) {
                            pin.value = (value >> i) & 0x01;
                        }
                    }
                }
                self.consume(3);
                Step::Parsed(Message::Digital)
            }
            START_SYSEX => {
                // A sysex frame ends at END_SYSEX. Its data bytes are 7-bit, so
                // the first byte with the high bit set after the START_SYSEX is
                // either that END_SYSEX or the status byte of the *next*
                // message — the frame was cut short (its END_SYSEX lost). The
                // cut frame is dropped and decoding resumes at that status byte,
                // so a lost F7 costs one frame, never the intact one after it.
                // The scan resumes at `sysex_scanned`, so a frame arriving in
                // several reads is walked once in total, not once per read.
                let from = p + 1 + self.sysex_scanned;
                let Some(offset) = self.rx[from..].iter().position(|&b| b & 0x80 != 0) else {
                    self.sysex_scanned = avail - 1;
                    return Step::Incomplete;
                };
                let end = from + offset;
                if self.rx[end] != END_SYSEX {
                    self.consume(end - p);
                    return Step::Skipped;
                }
                // Move `rx` aside so the frame can be borrowed while
                // `parse_sysex` mutates the decoded state; it never touches
                // `rx` itself, so putting the buffer back is lossless and the
                // frame needs no copy.
                let rx = std::mem::take(&mut self.rx);
                let step = self.parse_sysex(&rx[p..=end]);
                self.rx = rx;
                self.consume(end - p + 1);
                step
            }
            _ => {
                // Stray / unaligned byte (data byte or unhandled status). Drop
                // one and re-sync on the next status boundary.
                self.consume(1);
                Step::Skipped
            }
        }
    }

    /// Parse a complete sysex frame `[F0, cmd, data.., F7]`. Mirrors the
    /// `firmata-rs` branches; unknown codes are skipped (no event), matching the
    /// desktop reader loop which logs and ignores `UnknownSysEx`.
    fn parse_sysex(&mut self, buf: &[u8]) -> Step {
        // buf[0] == START_SYSEX, buf[last] == END_SYSEX, buf[1] == sysex command.
        // Every branch reads `data` — the bytes between the command and the
        // END_SYSEX, possibly none — through checked access only: a frame is
        // whatever the wire delivered (line noise, a cut reply), and a panic
        // here takes down the browser runtime or the desktop actor.
        let Some(&sub) = buf.get(1) else {
            return Step::Skipped;
        };
        let data = buf.get(2..buf.len().saturating_sub(1)).unwrap_or_default();
        match sub {
            END_SYSEX => Step::Parsed(Message::EmptyResponse),
            ANALOG_MAPPING_RESPONSE => {
                self.profile.apply_analog_mapping(data);
                if self.pins.len() < self.profile.len() {
                    self.pins.resize_with(self.profile.len(), Pin::default);
                }
                Step::Parsed(Message::AnalogMappingResponse)
            }
            CAPABILITY_RESPONSE => {
                // A pin that advertises ANALOG is an analog input even when the
                // separate ANALOG_MAPPING_RESPONSE (which trails a large
                // capability dump and is easily missed during detection) never
                // arrives: the profile numbers those channels in pin order.
                self.profile = PinProfile::from_capability_response(data);
                self.pins = vec![Pin::default(); self.profile.len()];
                Step::Parsed(Message::CapabilityResponse)
            }
            EXTENDED_ANALOG => {
                // `sendAnalog` for a channel past 15: [channel, value 7-bit LSB first..].
                let Some((&channel, value)) = data.split_first() else { return Step::Skipped };
                let value = value
                    .iter()
                    .take(4)
                    .enumerate()
                    .fold(0i32, |acc, (i, &b)| acc | (i32::from(b) << (7 * i)));
                self.set_analog_value(channel, value);
                Step::Parsed(Message::Analog)
            }
            REPORT_FIRMWARE => {
                let [major, minor, name @ ..] = data else {
                    return Step::Skipped;
                };
                // Decimal, as the sketch sets them (`2.10`, not `2.12`).
                self.firmware_version = format!("{major}.{minor}");
                if !name.is_empty() {
                    // `printFirmwareVersion` sends the name as 7-bit (lsb, msb)
                    // pairs, like STRING_DATA (`firmata-rs` sliced the raw
                    // bytes, so every name read "S\0t\0a\0…").
                    self.firmware_name = decode_seven_bit_text(name);
                }
                Step::Parsed(Message::ReportFirmware)
            }
            I2C_REPLY => {
                // Minimum is `F0 77 addrLSB addrMSB regLSB regMSB END_SYSEX` (7
                // bytes, zero data): a device that never ACKs a read makes the
                // board stream exactly this empty reply alongside its "I2C: Too
                // few bytes received" string. Parse it (`data = []`) instead of
                // dropping it, so the target node sees a short read and can
                // surface the fault. The old `len < 8` guard silently discarded
                // every empty reply, hiding the NACK entirely.
                let Some(([address, register], bytes)) = data.split_first_chunk::<4>().map(|(head, bytes)| {
                    ([[head[0], head[1]], [head[2], head[3]]], bytes)
                }) else {
                    return Step::Skipped;
                };
                let seven = |[low, high]: [u8; 2]| i32::from(low) | (i32::from(high) << 7);
                self.i2c_data.push(I2cReply {
                    address: seven(address),
                    register: seven(register),
                    data: bytes.chunks_exact(2).map(|pair| pair[0] | (pair[1] << 7)).collect(),
                });
                Step::Parsed(Message::I2cReply)
            }
            MICROFLOW_BAUD => {
                let [a, b, c] = data else { return Step::Skipped };
                self.baud_ack = Some(u32::from(*a) | (u32::from(*b) << 7) | (u32::from(*c) << 14));
                Step::Parsed(Message::BaudAck)
            }
            STRING_DATA => {
                // `Firmata.sendString` payload: ASCII chars as 7-bit (lsb, msb)
                // pairs between the command byte and END_SYSEX. Recombine each
                // pair; skip embedded NULs. This is the board's own diagnostic
                // channel — e.g. "I2C: Too few bytes received" when a device
                // never ACKs, which otherwise vanished silently.
                self.strings.push(decode_seven_bit_text(data));
                Step::Parsed(Message::StringData)
            }
            _ => Step::Skipped,
        }
    }
}

impl FirmataClient {
    /// An analog report for `channel`: the value lands on the pin the board
    /// maps that channel to. Before the board has described itself the Uno
    /// layout applies (`14 + channel`).
    fn set_analog_value(&mut self, channel: u8, value: i32) {
        if let Some(pin) = self.profile.analog_pin(channel) {
            if let Some(slot) = self.pins.get_mut(pin as usize) {
                slot.value = value;
            }
        }
    }
}

/// Text sent as 7-bit (lsb, msb) pairs (`Firmata.sendString`, the firmware
/// name). Embedded NULs are skipped.
fn decode_seven_bit_text(body: &[u8]) -> String {
    body.chunks(2)
        .map(|pair| pair[0] | (pair.get(1).copied().unwrap_or(0) << 7))
        .filter(|&ch| ch != 0)
        .map(char::from)
        .collect()
}

/// Outcome of one `parse_one` attempt.
enum Step {
    /// A complete message was parsed and folded into state.
    Parsed(Message),
    /// A byte or unknown frame was dropped; try again immediately.
    Skipped,
    /// Not enough bytes for a complete message; wait for more.
    Incomplete,
}

mod features;
mod safe_state;
pub use features::{FirmwareFeature, MicroflowFeatures, PIN_MODE_MICROFLOW_I2C, PIN_MODE_PIXEL, PIN_MODE_STEPPER};
pub use safe_state::{encode_safe_state, SYSTEM_RESET};

pub mod probe;

#[cfg(any(test, feature = "sim-board"))]
pub mod fixtures;
#[cfg(any(test, feature = "sim-board"))]
pub mod sim;
#[cfg(test)]
mod tests;
