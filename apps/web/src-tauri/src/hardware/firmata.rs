//! Firmata detection: the desktop's driver of the shared probe handshake.
//!
//! The policy — one reset, listen for the boot announcement up to a deadline,
//! the second baud without a second reset, the capability read that ends on its
//! answer — is `microflow_core::firmata::probe`, shared with the browser. This
//! module performs its actions on a serial port: it opens the port once, keeps
//! it through the whole handshake, and hands that same open port to the caller.

use super::port_monitor::PortMonitor;
use super::types::{BoardState, PinInfo};
use microflow_core::firmata::probe::{self, Action, BaudSwitch, FastBaud, Observed, Probe};
use microflow_core::firmata::FirmataClient;
use std::time::{Duration, Instant};

/// The read timeout the port is handed over with.
const PORT_TIMEOUT_MS: u64 = 100;

/// A board that answered the Firmata probe: its open port, the pin table the
/// runtime is seeded from, and the `Connected` payload for the UI.
pub struct Detected {
    pub port: Box<dyn serialport::SerialPort>,
    pub pins_json: String,
    pub state: BoardState,
}

/// Detect Firmata on a port. Returns the open port + pin table on success; the
/// caller decides where the connection goes (the board link hands it to the
/// runtime actor).
pub fn detect(port_name: &str) -> Option<Detected> {
    if PortMonitor::should_skip_firmata_test(port_name) {
        return None;
    }

    log::info!("Starting Firmata detection on: {port_name}");
    let started = Instant::now();
    let port = match serialport::new(port_name, probe::FIRST_BAUD)
        .timeout(Duration::from_millis(u64::from(probe::POLL_MS)))
        .open()
    {
        Ok(port) => port,
        Err(e) => {
            log::info!("Failed to open {port_name}: {e}");
            return None;
        }
    };

    let mut link = SerialProbePort { port, started };
    let Some(found) = run_probe(&mut link) else {
        log::info!("Firmata not detected on: {port_name} ({:.0?})", started.elapsed());
        return None;
    };
    let mut port = link.port;
    let _ = port.set_timeout(Duration::from_millis(PORT_TIMEOUT_MS));

    // The board's pin profile, projected: `analogChannel` is the channel the
    // board maps the pin to (`A0` = 0), not the pin index. `PinInfo` serialises
    // as `[{ pin, supportedModes, analogChannel }]` — the pin profile the
    // runtime's `seed_pins` rebuilds, modes included.
    let pins: Vec<PinInfo> = found.client.profile.pin_infos();
    log::info!(
        "✓ Firmata: {} v{} on {port_name} at {} baud, {} pins ({:.0?})",
        found.client.firmware_name,
        found.client.firmware_version,
        found.baud,
        pins.len(),
        started.elapsed()
    );
    let pins_json = serde_json::to_string(&pins).unwrap_or_else(|_| "[]".to_string());

    Some(Detected {
        port,
        pins_json,
        state: BoardState::Connected {
            port: port_name.to_string(),
            firmware_name: found.client.firmware_name,
            firmware_version: found.client.firmware_version,
            pins,
        },
    })
}

/// What the probe needs of a serial port: the seam the handshake is tested at.
pub(super) trait ProbePort {
    /// A monotonic clock, in milliseconds.
    fn now_ms(&mut self) -> f64;
    /// Release DTR and RTS, wait `pulse_ms`, assert both.
    fn reset(&mut self, pulse_ms: u32);
    /// Switch the open port to `baud` and drop what was read at the old one.
    fn set_baud(&mut self, baud: u32) -> std::io::Result<()>;
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()>;
    /// What arrives within `wait_ms`: empty when nothing did.
    fn read(&mut self, wait_ms: u32) -> std::io::Result<Vec<u8>>;
}

/// The probe's answer: the detection codec (firmware + pin table filled in)
/// and the baud Firmata answered at.
pub(super) struct Found {
    pub client: FirmataClient,
    pub baud: u32,
}

/// Run the shared handshake on an open port. `None` when no Firmata answered
/// or the port failed.
pub(super) fn run_probe(port: &mut impl ProbePort) -> Option<Found> {
    run_probe_with(port, Probe::new(BaudSwitch::InPlace).with_fast_baud(fast_baud_policy()))
}

/// Which boards the probe switches to the fast baud (`probe::FAST_BAUD`).
/// By default the ones that keep it across a reset
/// ([`FastBaud::WhenItSurvivesAReset`]: Microflow's firmware from 2.7), whose
/// session the actor keeps alive through one (`runtime::host`).
/// `MICROFLOW_FAST_BAUD=0` leaves every board at the baud it answered at;
/// `MICROFLOW_FAST_BAUD=1` also switches a board that comes back from a reset
/// at 57600, where the session cannot hear it.
pub(super) fn fast_baud_policy() -> FastBaud {
    match std::env::var("MICROFLOW_FAST_BAUD").as_deref() {
        Ok("0") => FastBaud::Never,
        Ok("1") => FastBaud::Whenever,
        _ => FastBaud::WhenItSurvivesAReset,
    }
}

/// [`run_probe`] with a probe of the caller's (the hardware smoke tests pick
/// the baud policy).
pub(super) fn run_probe_with(port: &mut impl ProbePort, mut machine: Probe) -> Option<Found> {
    let mut client = FirmataClient::new();
    let mut observed = Observed::default();
    loop {
        let io = match machine.advance(port.now_ms(), observed) {
            Action::Reset { pulse_ms } => {
                port.reset(pulse_ms);
                Ok(())
            }
            Action::SetBaud { baud } => {
                log::info!("No Firmata answer yet; trying {baud} baud");
                // What the codec holds was read at the wrong baud.
                client = FirmataClient::new();
                observed = Observed::default();
                port.set_baud(baud)
            }
            Action::QueryFirmware => port.write(&client.encode_query_firmware()),
            Action::QueryCapabilities => port
                .write(&client.encode_query_capabilities())
                .and_then(|()| port.write(&client.encode_query_analog_mapping())),
            Action::RequestBaud { baud } => port.write(&client.encode_baud_request(baud)),
            Action::SwitchBaud { baud } => {
                log::info!("Switching the board to {baud} baud");
                client.discard_pending();
                client.baud_ack = None;
                probe::observe_codec(&mut observed, &client);
                port.set_baud(baud)
            }
            Action::Poll { delay_ms } => port.read(delay_ms).map(|bytes| {
                probe::observe(&mut observed, &client.feed(&bytes));
                probe::observe_codec(&mut observed, &client);
            }),
            Action::Connected { baud } => return Some(Found { client, baud }),
            Action::NoFirmata => return None,
        };
        if let Err(e) = io {
            // The port is gone or the device errored: not a board to wait for.
            log::warn!("Firmata probe I/O error: {e}");
            return None;
        }
    }
}

/// The real port, for the duration of one probe.
pub(super) struct SerialProbePort {
    pub(super) port: Box<dyn serialport::SerialPort>,
    pub(super) started: Instant,
}

impl ProbePort for SerialProbePort {
    fn now_ms(&mut self) -> f64 {
        self.started.elapsed().as_secs_f64() * 1000.0
    }

    fn reset(&mut self, pulse_ms: u32) {
        // Not every adapter has the lines; a board that ignores them may
        // already be running.
        let _ = self.port.write_data_terminal_ready(false);
        let _ = self.port.write_request_to_send(false);
        std::thread::sleep(Duration::from_millis(u64::from(pulse_ms)));
        // What the sketch sent before the reset is not this boot's answer.
        let _ = self.port.clear(serialport::ClearBuffer::Input);
        let _ = self.port.write_data_terminal_ready(true);
        let _ = self.port.write_request_to_send(true);
    }

    fn set_baud(&mut self, baud: u32) -> std::io::Result<()> {
        self.port.set_baud_rate(baud)?;
        self.port.clear(serialport::ClearBuffer::Input)?;
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.port.write_all(bytes)
    }

    fn read(&mut self, wait_ms: u32) -> std::io::Result<Vec<u8>> {
        let wait = Duration::from_millis(u64::from(wait_ms));
        if self.port.timeout() != wait {
            self.port.set_timeout(wait)?;
        }
        let mut buf = [0u8; 512];
        match std::io::Read::read(&mut self.port, &mut buf) {
            Ok(n) => Ok(buf[..n].to_vec()),
            // Nothing within the wait: normal while the board boots.
            Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => {
                Ok(Vec::new())
            }
            Err(e) => Err(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use microflow_core::firmata::fixtures::{self, ScriptedBoard};

    /// The scripted board behind the probe's port seam, on a simulated clock:
    /// a read that waits moves the clock, as a real one does.
    struct ScriptedProbePort {
        board: ScriptedBoard,
        now: f64,
        written: Vec<u8>,
        fail_reads_after: Option<f64>,
    }

    impl ScriptedProbePort {
        fn new(board: ScriptedBoard) -> Self {
            Self { board, now: 0.0, written: Vec::new(), fail_reads_after: None }
        }
    }

    impl ProbePort for ScriptedProbePort {
        fn now_ms(&mut self) -> f64 {
            self.now
        }
        fn reset(&mut self, pulse_ms: u32) {
            self.now += f64::from(pulse_ms);
            self.board.reset(self.now);
        }
        fn set_baud(&mut self, baud: u32) -> std::io::Result<()> {
            self.board.set_baud(baud);
            Ok(())
        }
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
            self.written.extend_from_slice(bytes);
            self.board.write(self.now, bytes);
            Ok(())
        }
        fn read(&mut self, wait_ms: u32) -> std::io::Result<Vec<u8>> {
            self.now += f64::from(wait_ms);
            if self.fail_reads_after.is_some_and(|at| self.now >= at) {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            Ok(self.board.read(self.now))
        }
    }

    #[test]
    fn the_recorded_nano_connects_in_one_boot_on_one_open() {
        let mut port = ScriptedProbePort::new(ScriptedBoard::nano(57_600));
        let found = run_probe(&mut port).expect("Firmata answers");
        assert_eq!(found.baud, 57_600);
        assert_eq!(
            (found.client.firmware_name.as_str(), found.client.firmware_version.as_str()),
            ("StandardFirmata.ino", "2.5")
        );
        let pins = found.client.profile.pin_infos();
        assert_eq!(pins.len(), 22);
        assert_eq!(pins[14].analog_channel, 0, "A0 is pin 14");
        assert_eq!(port.board.resets(), 1, "the board boots once per connect");
        // One boot and one capability exchange: nothing slept on top.
        let floor = f64::from(probe::RESET_PULSE_MS) + fixtures::NANO_BOOT_MS + fixtures::NANO_CAPABILITY_MS;
        assert!(port.now < floor + 100.0, "connected after {} ms (floor {floor} ms)", port.now);
    }

    #[test]
    fn the_probe_leaves_reporting_to_the_runtime() {
        // The runtime switches a port's reporting on after it has set the pin
        // modes (`reconcile`); an enable from here would make the board report
        // floating pins nobody listens to.
        let mut port = ScriptedProbePort::new(ScriptedBoard::nano(57_600));
        run_probe(&mut port).expect("Firmata answers");
        assert!(!port.written.iter().any(|b| (0xD0..=0xDF).contains(b)), "no REPORT_DIGITAL: {:02X?}", port.written);
    }

    #[test]
    fn nothing_of_the_handshake_is_left_for_the_runtime_to_read() {
        // A firmware report read by the runtime means "the board reset".
        let mut port = ScriptedProbePort::new(ScriptedBoard::nano(57_600));
        run_probe(&mut port).expect("Firmata answers");
        assert_eq!(port.board.read(port.now + 10_000.0).len(), 0);
    }

    #[test]
    fn firmata_at_115200_is_found_on_the_same_open_without_a_second_reset() {
        let mut port = ScriptedProbePort::new(ScriptedBoard::nano(115_200));
        let found = run_probe(&mut port).expect("Firmata answers at the second baud");
        assert_eq!(found.baud, 115_200);
        assert_eq!(found.client.profile.len(), 22);
        assert_eq!(port.board.resets(), 1);
    }

    #[test]
    fn a_board_without_firmata_is_given_up_on_after_both_deadlines() {
        let mut port = ScriptedProbePort::new(ScriptedBoard::silent());
        assert!(run_probe(&mut port).is_none());
        let budget = f64::from(probe::RESET_PULSE_MS + probe::BOOT_TIMEOUT_MS + probe::ANSWER_TIMEOUT_MS);
        assert!((budget..budget + 50.0).contains(&port.now), "gave up after {} ms", port.now);
        assert_eq!(port.board.resets(), 1);
    }

    #[test]
    fn a_port_that_fails_mid_probe_ends_it_at_once() {
        let mut port = ScriptedProbePort::new(ScriptedBoard::nano(57_600));
        port.fail_reads_after = Some(500.0);
        assert!(run_probe(&mut port).is_none());
        assert!(port.now < 600.0, "did not wait out the deadline: {} ms", port.now);
    }
}
