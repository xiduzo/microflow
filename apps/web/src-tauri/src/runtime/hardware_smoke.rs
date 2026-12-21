//! Hardware smoke: the desktop runtime actor driving a real board.
//!
//! These tests need an Arduino-compatible board running `StandardFirmata` on a
//! USB serial port, so they are `#[ignore]`d and never run in CI. Run them
//! locally, one at a time (they share the board):
//!
//! ```sh
//! bun run smoke:hardware            # from apps/web; picks the first Arduino-like port
//! MICROFLOW_HW_PORT=/dev/cu.usbserial-2110 bun run smoke:hardware
//! ```
//!
//! Each test runs the real desktop path: the same Firmata detection the port
//! monitor uses, then the runtime actor (`Actor`) with the open port, driven by
//! the messages the webview sends. A test reads back what the board actually
//! did with `StandardFirmata`'s pin-state query (`0x6D` → `0x6E`), on the same
//! port, between the actor's reads. Nothing is wired to the board: pin 13 is the
//! on-board LED, so a passing run also blinks it.

use super::*;
use crate::hardware::SerialPortInfo;
use crate::runtime::event_batch::{FLUSH_INTERVAL, MAX_BUFFERED_EVENTS};
use microflow_core::flow::FlowEdge;
use microflow_core::flasher::{BoardConfig as CoreFlasher, UsbMatch};
use microflow_core::flow::{FlowNode, Position};
use std::sync::Mutex;

const PIN_STATE_QUERY: u8 = 0x6D;
const PIN_STATE_RESPONSE: u8 = 0x6E;
const START_SYSEX: u8 = 0xF0;
const END_SYSEX: u8 = 0xF7;
const MODE_OUTPUT: u8 = 1;
const LED_PIN: u8 = 13;

/// The port under test: `MICROFLOW_HW_PORT`, or the first USB serial port whose
/// VID/PID is an Arduino or an Arduino-clone bridge chip.
fn board_port() -> String {
    if let Ok(port) = std::env::var("MICROFLOW_HW_PORT") {
        return port;
    }
    let ports = crate::hardware::PortMonitor::get_ports().expect("list serial ports");
    ports
        .iter()
        .find(|p| p.usb_ids().is_some_and(|(vid, pid)| CoreFlasher::identify_usb(vid, pid).is_some()))
        .map_or_else(
            || {
                let names: Vec<_> =
                    ports.iter().map(|p| format!("{} {:?}/{:?}", p.port_name, p.vid, p.pid)).collect();
                panic!("no Arduino-like USB serial port found (set MICROFLOW_HW_PORT); ports: {names:?}")
            },
            |p| p.port_name.clone(),
        )
}

/// The real port, shared between the actor (through [`TeePort`]) and the test,
/// plus everything the board sent since the last [`Link::mark`].
struct Link {
    port: Box<dyn serialport::SerialPort>,
    received: Vec<u8>,
    /// When each read came in, and where in `received` it ended.
    reads: Vec<(Instant, usize)>,
    /// How many bytes the actor wrote.
    written: usize,
    /// What the actor wrote.
    writes: Vec<u8>,
}

impl Link {
    fn keep(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.received.extend_from_slice(bytes);
        self.reads.push((Instant::now(), self.received.len()));
    }
}

/// The actor's view of the port: reads and writes go to the real port; reads
/// are also kept in [`Link::received`] for the test to parse.
struct TeePort(Arc<Mutex<Link>>);

impl Read for TeePort {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut link = self.0.lock().unwrap();
        let n = link.port.read(buf)?;
        link.keep(&buf[..n]);
        Ok(n)
    }
}

impl SerialIo for TeePort {
    fn bytes_to_read(&mut self) -> std::io::Result<u32> {
        self.0.lock().unwrap().port.bytes_to_read()
    }

    fn baud(&mut self) -> Option<u32> {
        self.0.lock().unwrap().port.baud_rate().ok()
    }

    /// The real port's second handle, as the app's session reads it — so a
    /// smoke run exercises the reader thread — with the same tee.
    /// `MICROFLOW_HW_POLLED=1` gives none, so the actor reads the port itself:
    /// the path every Windows session takes.
    fn reader(&mut self) -> Option<Box<dyn Read + Send>> {
        if std::env::var("MICROFLOW_HW_POLLED").is_ok_and(|v| v == "1") {
            return None;
        }
        let port = self.0.lock().unwrap().port.reader()?;
        Some(Box::new(TeeReader { port, link: Arc::clone(&self.0) }))
    }
}

/// The reader thread's view of the port: reads come from the port's second
/// handle (the link is not held while one waits) and are kept in
/// [`Link::received`].
struct TeeReader {
    port: Box<dyn Read + Send>,
    link: Arc<Mutex<Link>>,
}

impl Read for TeeReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.port.read(buf)?;
        self.link.lock().unwrap().keep(&buf[..n]);
        Ok(n)
    }
}

impl Write for TeePort {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut link = self.0.lock().unwrap();
        let n = link.port.write(buf)?;
        link.written += n;
        link.writes.extend_from_slice(&buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.lock().unwrap().port.flush()
    }
}

/// The actor's webview events, shared with the test thread.
#[derive(Clone, Default)]
struct SharedEvents(Arc<Mutex<Vec<(Instant, String, serde_json::Value)>>>);

impl HostEvents for SharedEvents {
    fn emit<S: Serialize + Clone>(&self, event: &str, payload: S) {
        let payload = serde_json::to_value(payload).unwrap();
        self.0.lock().unwrap().push((Instant::now(), event.to_string(), payload));
    }
}

impl SharedEvents {
    fn named(&self, name: &str) -> Vec<serde_json::Value> {
        self.0.lock().unwrap().iter().filter(|(_, e, _)| e == name).map(|(_, _, p)| p.clone()).collect()
    }

    /// The `component-events` messages sent from `since` on: when, and what.
    fn messages_since(&self, since: Instant) -> Vec<(Instant, Vec<serde_json::Value>)> {
        let sent = self.0.lock().unwrap();
        sent.iter()
            .filter(|(at, name, _)| name == "component-events" && *at >= since)
            .map(|(at, _, payload)| (*at, payload.as_array().unwrap().clone()))
            .collect()
    }
}

/// A detected board with the runtime actor running on its port.
struct Board {
    link: Arc<Mutex<Link>>,
    tx: UnboundedSender<ActorMsg>,
    events: SharedEvents,
    stopped: Option<ActorStopped>,
    /// Whether the session reads the port on a thread of its own.
    has_reader: bool,
    _tokio: tokio::runtime::Runtime,
}

impl Board {
    /// Detect Firmata on the board port (resetting the board, as the port
    /// monitor does) and hand the open port to a fresh actor.
    fn connect() -> Self {
        Self::connect_batching(FLUSH_INTERVAL)
    }

    /// [`Board::connect`], with the actor holding component events for
    /// `interval`; zero sends every turn as a message of its own.
    fn connect_batching(interval: Duration) -> Self {
        let port_name = board_port();
        let detected = crate::hardware::detect_firmata(&port_name)
            .unwrap_or_else(|| panic!("no Firmata answer on {port_name}: is StandardFirmata flashed?"));
        let mut port = detected.port;
        port.set_timeout(Duration::from_millis(POLLED_READ_TIMEOUT_MS)).unwrap();
        let link = Arc::new(Mutex::new(Link { port, received: Vec::new(), reads: Vec::new(), written: 0, writes: Vec::new() }));

        let tokio = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_time().build().unwrap();
        let handle = tokio.handle().clone();
        let events = SharedEvents::default();
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (ended_tx, _ended_rx) = std::sync::mpsc::channel();
        let (actor_events, actor_link, self_tx, pins_json) =
            (events.clone(), Arc::clone(&link), tx.clone(), detected.pins_json);
        supervisor::install_panic_hook();
        let (reader_tx, reader_rx) = std::sync::mpsc::channel();
        let stopped = spawn_actor(rx, move || {
            let mut actor = Actor::new(
                actor_events,
                CloudPerformer::on_recording_pool(self_tx.clone(), handle).0,
                self_tx,
                ended_tx,
                Box::new(FlowRuntime::new),
            );
            actor.connect(Box::new(TeePort(actor_link)), pins_json, 1);
            actor.ui_events = EventBatch::new(interval, MAX_BUFFERED_EVENTS);
            let _ = reader_tx.send(actor.session.as_ref().is_some_and(BoardSession::has_reader));
            actor
        });
        let has_reader = reader_rx.recv().expect("the actor connected");
        Self { link, tx, events, stopped: Some(stopped), has_reader, _tokio: tokio }
    }

    fn apply(&self, nodes: Vec<FlowNode>) {
        self.apply_wired(nodes, vec![]);
    }

    fn apply_wired(&self, nodes: Vec<FlowNode>, edges: Vec<FlowEdge>) {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(ActorMsg::FlowUpdate {
                sync: microflow_core::flow_sync::FlowSync::Snapshot { version: 0, flow: microflow_core::flow::FlowUpdate { nodes, edges } },
                reply,
            })
            .unwrap();
        let applied = rx.blocking_recv().expect("the actor replied to the flow update");
        applied.expect("the flow applied");
    }

    fn call(&self, id: &str, method: &str, value: ComponentValue) {
        let msg = ActorMsg::Call { id: id.into(), method: method.into(), value };
        self.tx.send(msg).unwrap();
    }

    /// The board's own answer for `pin`: `(mode, state)`. Retries until
    /// `deadline`, since a query can land while the board is rebooting.
    fn pin_state(&self, pin: u8, deadline: Duration) -> Option<(u8, u32)> {
        let until = Instant::now() + deadline;
        while Instant::now() < until {
            let start = {
                let mut link = self.link.lock().unwrap();
                let start = link.received.len();
                link.port.write_all(&[START_SYSEX, PIN_STATE_QUERY, pin, END_SYSEX]).unwrap();
                start
            };
            let answer_by = Instant::now() + Duration::from_millis(300);
            while Instant::now() < answer_by {
                std::thread::sleep(Duration::from_millis(20));
                // The actor stopped reading once it dropped the session: read here.
                if self.stopped.is_none() {
                    let mut link = self.link.lock().unwrap();
                    let mut buf = [0u8; 256];
                    if let Ok(n) = link.port.read(&mut buf) {
                        link.keep(&buf[..n]);
                    }
                }
                let link = self.link.lock().unwrap();
                if let Some(answer) = parse_pin_state(&link.received[start..], pin) {
                    return Some(answer);
                }
            }
        }
        None
    }

    /// Wait until the board reports `pin` as `(mode, state)`, or fail with
    /// what it last said.
    fn expect_pin(&self, pin: u8, want: (u8, u32), deadline: Duration, why: &str) {
        let until = Instant::now() + deadline;
        let mut last = None;
        while Instant::now() < until {
            last = self.pin_state(pin, Duration::from_secs(1));
            if last == Some(want) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("{why}: pin {pin} is {last:?} (mode, state), expected {want:?}");
    }

    /// Pulse DTR, which resets an Arduino with auto-reset (every Uno/Nano and
    /// their clones): the board reboots under the live session.
    fn reset_board(&self) {
        let mut link = self.link.lock().unwrap();
        let _ = link.port.write_data_terminal_ready(false);
        std::thread::sleep(Duration::from_millis(100));
        let _ = link.port.write_data_terminal_ready(true);
    }

    /// End the session the way the app does (dropping it writes the safe
    /// state), stop the actor, and keep the port so the test can still query.
    ///
    /// A session at the fast baud sends its board back to the first baud as
    /// it ends, and the port follows it there: an answer to a later query is
    /// the board saying it went.
    fn shut_down(&mut self) {
        use microflow_core::firmata::probe::{FAST_BAUD, FIRST_BAUD};
        self.tx.send(ActorMsg::Shutdown).unwrap();
        let stopped = self.stopped.take().expect("running");
        assert!(stopped.wait(Duration::from_secs(2)), "the actor stopped");
        let mut link = self.link.lock().unwrap();
        if link.port.baud_rate().ok() == Some(FAST_BAUD) {
            // The board answers the request at the old baud first.
            std::thread::sleep(Duration::from_millis(50));
            link.port.set_baud_rate(FIRST_BAUD).unwrap();
            let _ = link.port.clear(serialport::ClearBuffer::Input);
        }
    }
}

impl Drop for Board {
    fn drop(&mut self) {
        if self.stopped.is_some() {
            let _ = self.tx.send(ActorMsg::Shutdown);
            if let Some(stopped) = self.stopped.take() {
                let _ = stopped.wait(Duration::from_secs(2));
            }
        }
    }
}

/// The first `PIN_STATE_RESPONSE` for `pin` in `bytes`: `(mode, state)`, the
/// state being 7-bit little-endian groups.
fn parse_pin_state(bytes: &[u8], pin: u8) -> Option<(u8, u32)> {
    let mut i = 0;
    while i + 4 < bytes.len() {
        if bytes[i] == START_SYSEX && bytes[i + 1] == PIN_STATE_RESPONSE && bytes[i + 2] == pin {
            let mode = bytes[i + 3];
            let end = bytes[i + 4..].iter().position(|&b| b == END_SYSEX)? + i + 4;
            let state = bytes[i + 4..end].iter().rev().fold(0u32, |acc, &b| (acc << 7) | u32::from(b & 0x7F));
            return Some((mode, state));
        }
        i += 1;
    }
    None
}

fn node(id: &str, instance: &str, data: serde_json::Value) -> FlowNode {
    FlowNode { id: id.to_string(), node_type: Some(instance.to_string()), data, position: Position { x: 0.0, y: 0.0 } }
}

fn led() -> FlowNode {
    node("led", "Led", serde_json::json!({ "instance": "Led", "pin": LED_PIN }))
}

const ON: (u8, u32) = (MODE_OUTPUT, 1);
const OFF: (u8, u32) = (MODE_OUTPUT, 0);
const SETTLE: Duration = Duration::from_secs(3);

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn the_board_is_recognised_and_answers_firmata() {
    let port_name = board_port();
    let info = crate::hardware::PortMonitor::get_ports()
        .unwrap()
        .into_iter()
        .find(|p| p.port_name == port_name);
    if let Some((vid, pid)) = info.as_ref().and_then(SerialPortInfo::usb_ids) {
        let identified = CoreFlasher::identify_usb(vid, pid);
        eprintln!("{port_name}: {vid:04x}:{pid:04x} → {identified:?}");
        assert!(identified.is_some(), "a known board or clone bridge chip");
        if let Some(UsbMatch::BridgeChip { .. }) = identified {
            assert!(
                CoreFlasher::detect_from_usb(vid, pid).is_none(),
                "a bridge chip is offered a flash, never flashed without asking"
            );
        }
    }

    let detected = crate::hardware::detect_firmata(&port_name).expect("Firmata answers");
    let crate::hardware::BoardState::Connected { firmware_name, firmware_version, pins, .. } = detected.state else {
        panic!("detection did not report a connected board");
    };
    eprintln!("firmware {firmware_name} {firmware_version}, {} pins", pins.len());
    assert!(!firmware_name.is_empty() && firmware_name.is_ascii(), "the firmware name decodes: {firmware_name:?}");
    assert!(pins.len() >= 20, "an Uno-class pin table");
    let pins_json: serde_json::Value = serde_json::from_str(&detected.pins_json).unwrap();
    let pins_json = pins_json.as_array().unwrap();
    let led = &pins_json[usize::from(LED_PIN)];
    assert!(
        led["supportedModes"].as_array().unwrap().contains(&serde_json::json!(MODE_OUTPUT)),
        "pin 13 is a digital output: {led}"
    );
    assert!(pins_json.iter().any(|p| p["analogChannel"] == 0), "A0 is mapped");
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn a_led_flow_drives_the_board_and_exit_leaves_it_safe() {
    let mut board = Board::connect();
    board.apply(vec![led()]);

    board.call("led", "true", ComponentValue::Bool(true));
    board.expect_pin(LED_PIN, ON, SETTLE, "Led true");
    board.call("led", "false", ComponentValue::Bool(false));
    board.expect_pin(LED_PIN, OFF, SETTLE, "Led false");
    board.call("led", "toggle", ComponentValue::Bool(true));
    board.expect_pin(LED_PIN, ON, SETTLE, "Led toggle");

    // App exit: the session drop writes the safe state before the actor stops.
    board.shut_down();
    board.expect_pin(LED_PIN, OFF, SETTLE, "the safe state after exit");
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn a_board_reset_mid_session_restores_the_flow() {
    let board = Board::connect();
    board.apply(vec![led()]);
    board.call("led", "true", ComponentValue::Bool(true));
    board.expect_pin(LED_PIN, ON, SETTLE, "Led true");

    // The board reboots and re-announces its firmware; the runtime re-applies
    // the flow and restores the LED it was driving.
    let mark = board.link.lock().unwrap().received.len();
    board.reset_board();
    // The board announces its firmware once it has rebooted: proof the reset
    // happened, so the ON below is the runtime's restore, not a leftover.
    let until = Instant::now() + Duration::from_secs(10);
    loop {
        let announced = board.link.lock().unwrap().received[mark..].windows(2).any(|w| w == [START_SYSEX, 0x79]);
        if announced {
            break;
        }
        assert!(Instant::now() < until, "the board never re-announced its firmware after the reset");
        std::thread::sleep(Duration::from_millis(50));
    }
    board.expect_pin(LED_PIN, ON, Duration::from_secs(10), "the LED after a board reset");
    assert!(board.events.named("runtime-crashed").is_empty(), "no crash");
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn analog_input_reaches_the_flow() {
    let board = Board::connect();
    board.link.lock().unwrap().received.clear();
    board.apply(vec![node(
        "pot",
        "Sensor",
        serde_json::json!({ "instance": "Sensor", "pin": "A0", "type": "analog", "threshold": 0 }),
    )]);

    let until = Instant::now() + SETTLE;
    let mut analog_reports = 0;
    while Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
        // ANALOG_MESSAGE on channel 0: 0xE0.
        analog_reports = board.link.lock().unwrap().received.iter().fold(0, |n, &b| n + usize::from(b == 0xE0));
        if analog_reports >= 5 && !board.events.named("component-events").is_empty() {
            break;
        }
    }
    assert!(analog_reports >= 5, "the board streams A0 once the flow enables it ({analog_reports} reports)");
    let events = board.events.named("component-events");
    assert!(
        events.iter().any(|batch| batch.to_string().contains("\"pot\"")),
        "the Sensor emitted from the board's readings: {events:?}"
    );
    assert!(board.events.named("node-diagnostic").iter().all(|d| d["severity"] != "error"), "no node errors");
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn a_second_session_reconnects_to_the_same_board() {
    // Replug, as far as software can: the first session ends and releases
    // the port, and detection on the same port finds the board again.
    let mut first = Board::connect();
    first.apply(vec![led()]);
    first.shut_down();
    drop(first);

    let second = Board::connect();
    second.apply(vec![led()]);
    second.call("led", "true", ComponentValue::Bool(true));
    second.expect_pin(LED_PIN, ON, SETTLE, "Led true on the second session");
}

// --- Measurements ---------------------------------------------------------
//
// The tests below print what they measure (run with `--nocapture`) and assert
// only what must hold on any board. Outputs: pin 13 alone.

/// Everything logged during the run, for the tests that read the session log.
struct CapturedLog;

static LOG: Mutex<Vec<String>> = Mutex::new(Vec::new());

impl log::Log for CapturedLog {
    fn enabled(&self, _metadata: &log::Metadata) -> bool {
        true
    }
    fn log(&self, record: &log::Record) {
        LOG.lock().unwrap().push(format!("{} {}", record.level(), record.args()));
    }
    fn flush(&self) {}
}

/// Start capturing the log (once per process) and forget what was captured.
fn capture_log() {
    static INSTALL: std::sync::Once = std::sync::Once::new();
    INSTALL.call_once(|| {
        log::set_logger(&CapturedLog).expect("no other logger in the test binary");
        log::set_max_level(log::LevelFilter::Debug);
    });
    LOG.lock().unwrap().clear();
}

fn logged(needle: &str) -> Vec<String> {
    LOG.lock().unwrap().iter().filter(|line| line.contains(needle)).cloned().collect()
}

/// A 60 Hz Oscillator toggling the on-board LED: a wakeup and a serial write
/// every tick.
fn oscillator_on_the_led() -> (Vec<FlowNode>, Vec<FlowEdge>) {
    let edge = FlowEdge {
        id: Some("osc-led".into()),
        source: "osc".into(),
        target: "led".into(),
        source_handle: "value".into(),
        target_handle: "toggle".into(),
    };
    (vec![node("osc", "Oscillator", serde_json::json!({ "waveform": "sinus", "period": 1000 })), led()], vec![edge])
}

/// A Sensor on `A0`, which nothing is wired to: a floating input, reported by
/// the board every sampling interval.
fn floating_a0() -> FlowNode {
    node("pot", "Sensor", serde_json::json!({ "instance": "Sensor", "pin": "A0", "type": "analog", "threshold": 0 }))
}

/// The oscillator's period (`SAMPLE_MS` in core).
const TICK: Duration = Duration::from_millis(1000 / 60);

fn from_source(events: &[serde_json::Value], source: &str) -> usize {
    events.iter().filter(|event| event["source"] == source).count()
}

fn percentile(sorted: &[Duration], percent: usize) -> Duration {
    sorted[(sorted.len() * percent / 100).min(sorted.len() - 1)]
}

/// `label: median / p99 / max` of `samples`.
fn summary(label: &str, mut samples: Vec<Duration>) -> String {
    samples.sort_unstable();
    format!(
        "{label}: n={} median {:.2?} p99 {:.2?} max {:.2?}",
        samples.len(),
        percentile(&samples, 50),
        percentile(&samples, 99),
        samples[samples.len() - 1]
    )
}

/// The analog reports for channel 0 in `link.received`: the value, and when
/// the read that completed the message came in.
fn a0_reports(link: &Link) -> Vec<(Instant, u32)> {
    let bytes = &link.received;
    let mut reports = Vec::new();
    let mut read = 0;
    for i in 0..bytes.len().saturating_sub(2) {
        if bytes[i] != 0xE0 || bytes[i + 1] >= 0x80 || bytes[i + 2] >= 0x80 {
            continue;
        }
        while link.reads[read].1 < i + 3 {
            read += 1;
        }
        reports.push((link.reads[read].0, u32::from(bytes[i + 1]) | (u32::from(bytes[i + 2]) << 7)));
    }
    reports
}

/// What the runtime sees of the reports: it looks at a pin once per read, so
/// of the reports one read brought in (the two the board sends at once when a
/// pin is set to analog and then asked to report) only the last counts.
fn last_per_read(reports: &[(Instant, u32)]) -> Vec<(Instant, u32)> {
    let mut seen: Vec<(Instant, u32)> = Vec::new();
    for &report in reports {
        match seen.last_mut() {
            Some(last) if last.0 == report.0 => *last = report,
            _ => seen.push(report),
        }
    }
    seen
}

/// The reports that make the Sensor emit: the ones whose value is not the
/// last one's (it starts at 0, and re-emits nothing it already holds).
fn changes(reports: &[(Instant, u32)]) -> Vec<(Instant, u32)> {
    let mut last = 0;
    reports.iter().copied().filter(|(_, value)| std::mem::replace(&mut last, *value) != *value).collect()
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn the_board_is_read_on_its_own_thread_and_its_input_arrives_under_60hz_wakes() {
    capture_log();
    let board = Board::connect();
    let connected = logged("board connected");
    eprintln!("session log: {connected:?}; probe: {:?}", logged("✓ Firmata"));
    if cfg!(not(windows)) {
        assert!(board.has_reader, "the session reads the port on its own thread");
        assert!(connected.iter().any(|line| line.contains("read on its own thread")), "{connected:?}");
    }

    let (mut nodes, edges) = oscillator_on_the_led();
    nodes.push(floating_a0());
    board.apply_wired(nodes, edges);
    std::thread::sleep(Duration::from_secs(1));
    let (since, reports_before, changes_before, written_before) = {
        let link = board.link.lock().unwrap();
        let reports = a0_reports(&link);
        (Instant::now(), reports.len(), changes(&reports).len(), link.written)
    };
    let window = Duration::from_secs(5);
    std::thread::sleep(window);
    let (reports, changed, written) = {
        let link = board.link.lock().unwrap();
        let reports = a0_reports(&link);
        (reports.len() - reports_before, changes(&reports).len() - changes_before, link.written - written_before)
    };
    let messages = board.events.messages_since(since);
    let events: Vec<_> = messages.iter().flat_map(|(_, events)| events.clone()).collect();
    let (ticks, readings) = (from_source(&events, "osc"), from_source(&events, "pot"));
    let secs = window.as_secs_f64();
    eprintln!(
        "under a 60 Hz wake stream, per second: {:.1} oscillator ticks, {:.1} bytes written, \
         {:.1} A0 reports from the board ({:.1} with a new value), {:.1} Sensor events to the webview, \
         in {:.1} messages",
        ticks as f64 / secs,
        written as f64 / secs,
        reports as f64 / secs,
        changed as f64 / secs,
        readings as f64 / secs,
        messages.len() as f64 / secs
    );
    assert!(reports >= 100, "the board streams A0 ({reports} reports in {window:?})");
    // Every report with a new value is a Sensor event (threshold 0); the
    // window's edges may hold a few on one side and not the other.
    assert!(readings.abs_diff(changed) <= 3, "{readings} Sensor events for {changed} new values");
    assert!(ticks >= 55 * 5, "the oscillator kept ticking: {ticks} ticks in {window:?}");
    assert!(board.events.named("runtime-crashed").is_empty(), "no crash");
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn a_quiet_boards_timers_keep_their_cadence() {
    // A message per turn, so a message's time is its turn's time.
    let board = Board::connect_batching(Duration::ZERO);
    let (nodes, edges) = oscillator_on_the_led();
    board.apply_wired(nodes, edges);
    std::thread::sleep(Duration::from_secs(1));

    let window = Duration::from_secs(10);
    let since = Instant::now();
    std::thread::sleep(window);
    let until = since + window;
    let ticks: Vec<Instant> = board
        .events
        .messages_since(since)
        .into_iter()
        .filter(|(at, events)| *at < until && from_source(events, "osc") > 0)
        .map(|(at, _)| at)
        .collect();
    let rate = ticks.len() as f64 / window.as_secs_f64();
    // The ticks are due on a grid of `TICK` from the oscillator's start; how
    // late each one is, against the earliest of them.
    let first = ticks[0];
    let lateness: Vec<i128> = ticks
        .iter()
        .map(|at| {
            let since_first = i128::try_from(at.duration_since(first).as_micros()).unwrap();
            let tick = i128::try_from(TICK.as_micros()).unwrap();
            let slot = (since_first + tick / 2) / tick;
            since_first - slot * tick
        })
        .collect();
    let earliest = *lateness.iter().min().unwrap();
    let wake_latency: Vec<Duration> =
        lateness.iter().map(|late| Duration::from_micros(u64::try_from(late - earliest).unwrap())).collect();
    eprintln!("quiet board, 60 Hz oscillator on the LED: {rate:.1} ticks/s over {window:?}");
    eprintln!("{}", summary("wake latency (lateness against the tick grid)", wake_latency));
    assert!((58.0..=63.5).contains(&rate), "{rate:.1} ticks/s");

    // A 500 ms Interval for a minute.
    board.apply(vec![node("iv", "Interval", serde_json::json!({ "interval": 500 }))]);
    std::thread::sleep(Duration::from_millis(250));
    let minute = Duration::from_secs(60);
    let since = Instant::now();
    std::thread::sleep(minute);
    let until = since + minute;
    let fired = board
        .events
        .messages_since(since)
        .into_iter()
        .filter(|(at, events)| *at < until && from_source(events, "iv") > 0)
        .count();
    eprintln!("500 ms Interval: {fired} events in {minute:?}");
    assert!((119..=121).contains(&fired), "{fired} events in a minute");
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn a_session_ends_and_its_port_reopens_at_once_twenty_times() {
    capture_log();
    let port_name = board_port();
    let (mut stops, mut reopens, mut connects) = (Vec::new(), Vec::new(), Vec::new());
    for round in 0..20 {
        let connecting = Instant::now();
        let mut board = Board::connect();
        connects.push(connecting.elapsed());
        board.apply(vec![led(), floating_a0()]);
        board.call("led", "true", ComponentValue::Bool(true));
        std::thread::sleep(Duration::from_millis(100));
        let baud = board.link.lock().unwrap().port.baud_rate().unwrap();

        // End the session and let go of the port, as a disconnect does …
        let stopping = Instant::now();
        board.shut_down();
        drop(board);
        stops.push(stopping.elapsed());
        // … and open it again with nothing in between.
        let reopening = Instant::now();
        let reopened = serialport::new(&port_name, baud).timeout(Duration::from_millis(READ_TIMEOUT_MS)).open();
        reopens.push(reopening.elapsed());
        assert!(reopened.is_ok(), "round {round}: the port is not free right after its session: {:?}", reopened.err());
    }
    eprintln!("probe path, last connect: {:?}", logged("✓ Firmata").last());
    eprintln!("{}", summary("connect (reset + detect)", connects));
    eprintln!("{}", summary("end session (shutdown to port released)", stops));
    eprintln!("{}", summary("reopen", reopens));
    let stuck = logged("has not stopped");
    assert!(stuck.is_empty(), "{stuck:?}");
    assert_eq!(logged("read on its own thread").len(), 20, "every session had its reader");
}

/// Request → reply on the wire: `count` pin-state queries for the LED pin, each
/// timed from the write to the read that completed the answer.
fn pin_state_round_trips(board: &Board, count: usize) -> Vec<Duration> {
    let mut round_trips = Vec::new();
    // The wait between queries varies, so they are not in step with anything
    // the board does on a period (its sampling interval, a stream): a fixed
    // wait meets a periodic report at the same few phases, query after query.
    let mut seed: u32 = 0x2545_F491;
    for _ in 0..count {
        let (asked, start) = {
            let mut link = board.link.lock().unwrap();
            let start = link.received.len();
            link.port.write_all(&[START_SYSEX, PIN_STATE_QUERY, LED_PIN, END_SYSEX]).unwrap();
            (Instant::now(), start)
        };
        let answered = loop {
            std::thread::sleep(Duration::from_micros(200));
            let link = board.link.lock().unwrap();
            let tail = &link.received[start..];
            let found = (0..tail.len().saturating_sub(4)).find(|&i| {
                tail[i] == START_SYSEX && tail[i + 1] == PIN_STATE_RESPONSE && tail[i + 2] == LED_PIN
            });
            let end = found.and_then(|i| tail[i..].iter().position(|&b| b == END_SYSEX).map(|end| start + i + end + 1));
            if let Some(end) = end {
                break link.reads.iter().find(|(_, read_end)| *read_end >= end).unwrap().0;
            }
            assert!(asked.elapsed() < Duration::from_secs(2), "no pin-state answer");
        };
        round_trips.push(answered.saturating_duration_since(asked));
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        std::thread::sleep(Duration::from_micros(4000 + u64::from(seed >> 19)));
    }
    round_trips
}

/// A session under load — the oscillator on the LED and a floating A0 —
/// holding component events for `interval`. Returns, per second, the turns'
/// `component-events` messages and events; the pin-state round trips; and how
/// long each A0 report took from the read that brought it in to the message
/// that carried its Sensor event.
fn measure_under_load(interval: Duration) -> (f64, f64, Vec<Duration>, Vec<Duration>) {
    let board = Board::connect_batching(interval);
    board.link.lock().unwrap().received.clear();
    board.link.lock().unwrap().reads.clear();
    let session = Instant::now();
    let (mut nodes, edges) = oscillator_on_the_led();
    nodes.push(floating_a0());
    board.apply_wired(nodes, edges);
    std::thread::sleep(Duration::from_secs(1));

    // Messages a second, over a window with nothing else on the port.
    let window = Duration::from_secs(5);
    let since = Instant::now();
    std::thread::sleep(window);
    let until = since + window;
    let sent: Vec<_> = board.events.messages_since(since).into_iter().filter(|(at, _)| *at < until).collect();
    let messages = sent.len() as f64 / window.as_secs_f64();
    let events = sent.iter().map(|(_, events)| events.len()).sum::<usize>() as f64 / window.as_secs_f64();

    // Report → webview: every A0 report with a new value is one Sensor
    // event, in order.
    let reports = changes(&last_per_read(&a0_reports(&board.link.lock().unwrap())));
    let readings: Vec<(Instant, u32)> = board
        .events
        .messages_since(session)
        .into_iter()
        .flat_map(|(at, events)| events.into_iter().map(move |event| (at, event)))
        .filter(|(_, event)| event["source"] == "pot")
        .map(|(at, event)| (at, event["value"].as_f64().map_or(u32::MAX, |value| value as u32)))
        .collect();
    let paired = reports.len().min(readings.len());
    let mismatched = (0..paired).filter(|&i| reports[i].1 != readings[i].1).count();
    assert_eq!(
        mismatched,
        0,
        "{paired} reports and Sensor events line up one to one ({interval:?}); first reports {:?}, first events {:?}",
        reports.iter().take(6).map(|r| (r.0.duration_since(session), r.1)).collect::<Vec<_>>(),
        readings.iter().take(6).map(|r| (r.0.duration_since(session), r.1)).collect::<Vec<_>>()
    );
    assert!(reports.len().abs_diff(readings.len()) <= 2, "{} reports, {} Sensor events", reports.len(), readings.len());
    let to_webview: Vec<Duration> =
        (0..paired).map(|i| readings[i].0.saturating_duration_since(reports[i].0)).collect();

    let round_trips = pin_state_round_trips(&board, 300);
    assert!(board.events.named("runtime-crashed").is_empty(), "no crash");
    (messages, events, round_trips, to_webview)
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn batching_cuts_the_messages_and_leaves_the_wire_alone() {
    let (per_turn_messages, per_turn_events, per_turn_trips, per_turn_webview) = measure_under_load(Duration::ZERO);
    let (messages, events, trips, webview) = measure_under_load(FLUSH_INTERVAL);
    eprintln!("60 Hz oscillator on the LED + a floating A0, component-events per second:");
    eprintln!("  a message per turn: {per_turn_messages:.1} messages carrying {per_turn_events:.1} events");
    eprintln!("  batched ({FLUSH_INTERVAL:?}):     {messages:.1} messages carrying {events:.1} events");
    eprintln!("pin-state query → answer, under that load:");
    eprintln!("  {}", summary("a message per turn", per_turn_trips.clone()));
    eprintln!("  {}", summary("batched", trips.clone()));
    eprintln!("A0 report read → the message carrying its Sensor event:");
    eprintln!("  {}", summary("a message per turn", per_turn_webview));
    eprintln!("  {}", summary("batched", webview.clone()));

    let ceiling = 1.0 / FLUSH_INTERVAL.as_secs_f64() + 1.0;
    assert!(messages <= ceiling, "{messages:.1} messages/s batched (at most {ceiling:.1})");
    assert!(messages < per_turn_messages, "batching sends fewer messages");
    assert!((events - per_turn_events).abs() < per_turn_events * 0.1, "and as good as the same events");
    let mut webview = webview;
    webview.sort_unstable();
    let held_at_most = FLUSH_INTERVAL + Duration::from_millis(READ_TIMEOUT_MS);
    assert!(percentile(&webview, 99) <= held_at_most, "an event waits one interval at most: {:?}", percentile(&webview, 99));
    let median = |mut trips: Vec<Duration>| {
        trips.sort_unstable();
        percentile(&trips, 50)
    };
    let (before, after) = (median(per_turn_trips), median(trips));
    assert!(after <= before + Duration::from_millis(3), "the wire is no slower batched: {before:?} → {after:?}");
}

// --- Lab: what the wire carries ---------------------------------------------

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ")
}

/// With `MICROFLOW_HW_TRACE_DIR` set, keep `bytes` there as a hex fixture
/// (`crates/microflow-core/src/firmata/fixtures` replays them without a board).
fn record(name: &str, bytes: &[u8]) {
    let Ok(dir) = std::env::var("MICROFLOW_HW_TRACE_DIR") else { return };
    let lines: Vec<String> = bytes.chunks(16).map(hex).collect();
    let path = std::path::Path::new(&dir).join(name);
    std::fs::write(&path, lines.join("\n") + "\n").unwrap_or_else(|e| panic!("writing {}: {e}", path.display()));
    eprintln!("recorded {} bytes to {}", bytes.len(), path.display());
}

fn analog_sensor(channel: u8) -> FlowNode {
    let id = format!("a{channel}");
    node(&id, "Sensor", serde_json::json!({ "instance": "Sensor", "pin": format!("A{channel}"), "type": "analog", "threshold": 0 }))
}

fn i2c_device(address: u8, interval_ms: u32) -> FlowNode {
    node(
        "dev",
        "I2cDevice",
        serde_json::json!({
            "instance": "I2cDevice", "address": address, "register": 0, "readLength": 2,
            "output": "raw", "freq": interval_ms, "autoread": true,
        }),
    )
}

/// The analog reports in `received[from..]`: when the read that completed each
/// came in, and its channel.
fn analog_reports(link: &Link, from: usize) -> Vec<(Instant, u8)> {
    let bytes = &link.received;
    let mut reports = Vec::new();
    let (mut read, mut in_sysex) = (0, false);
    let mut i = from;
    while i + 2 < bytes.len() {
        match bytes[i] {
            START_SYSEX => in_sysex = true,
            END_SYSEX => in_sysex = false,
            0xE0..=0xEF if !in_sysex && bytes[i + 1] < 0x80 && bytes[i + 2] < 0x80 => {
                while link.reads[read].1 < i + 3 {
                    read += 1;
                }
                reports.push((link.reads[read].0, bytes[i] & 0x0F));
                i += 2;
            }
            _ => {}
        }
        i += 1;
    }
    reports
}

fn count(bytes: &[u8], needle: &[u8]) -> usize {
    bytes.windows(needle.len()).filter(|w| *w == needle).count()
}

/// Set the board's sampling interval from the test, behind the runtime's back.
fn set_sampling_interval(board: &Board, ms: u8) {
    board.link.lock().unwrap().port.write_all(&[START_SYSEX, 0x7A, ms & 0x7F, ms >> 7, END_SYSEX]).unwrap();
}

/// The numbers in the comma-separated `name`, or `default` when it is not set.
fn env_list(name: &str, default: &[u8]) -> Vec<u8> {
    std::env::var(name).map_or_else(
        |_| default.to_vec(),
        |list| list.split(',').map(|n| n.trim().parse().unwrap_or_else(|_| panic!("{name}: {n:?}"))).collect(),
    )
}

/// What each sampling interval costs, per number of analog inputs: the
/// reports' rate and evenness, and the round trip of a query sent alongside.
/// `MICROFLOW_HW_ANALOG_CHANNELS` (default `1,8`) and `MICROFLOW_HW_ANALOG_MS`
/// (default `19,10,5,2,1`) choose the rows.
#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn lab_analog_ceiling_and_latency_under_it() {
    let board = Board::connect();
    eprintln!("channels | interval | reports/s (all) | A0 reports/s | bytes/s in | A0 inter-arrival median / p99 / max | pin-state round trip median / p99 / max");
    for channels in env_list("MICROFLOW_HW_ANALOG_CHANNELS", &[1, 8]) {
        let mut nodes: Vec<FlowNode> = (0..channels).map(analog_sensor).collect();
        nodes.push(led());
        board.apply(nodes);
        for ms in env_list("MICROFLOW_HW_ANALOG_MS", &[19, 10, 5, 2, 1]) {
            set_sampling_interval(&board, ms);
            std::thread::sleep(Duration::from_millis(400));
            let (from, since) = (board.link.lock().unwrap().received.len(), Instant::now());
            let window = Duration::from_secs(3);
            std::thread::sleep(window);
            let (reports, bytes) = {
                let link = board.link.lock().unwrap();
                (analog_reports(&link, from), link.received.len() - from)
            };
            let traced = board.link.lock().unwrap().received.len();
            let secs = since.elapsed().as_secs_f64();
            let a0: Vec<Instant> = reports.iter().filter(|(_, channel)| *channel == 0).map(|(at, _)| *at).collect();
            let mut gaps: Vec<Duration> = a0.windows(2).map(|w| w[1].duration_since(w[0])).collect();
            gaps.sort_unstable();
            let mut trips = pin_state_round_trips(&board, 150);
            trips.sort_unstable();
            if (channels, ms) == (8, 1) {
                // A second of the saturated stream, pin-state answers included.
                let link = board.link.lock().unwrap();
                record("nano_ch340_analog_saturated.hex", &link.received[traced..(traced + 5888).min(link.received.len())]);
            }
            eprintln!(
                "{channels} | {ms} ms | {:.0} | {:.0} | {:.0} | {:.2?} / {:.2?} / {:.2?} | {:.2?} / {:.2?} / {:.2?}",
                reports.len() as f64 / secs,
                a0.len() as f64 / secs,
                bytes as f64 / secs,
                percentile(&gaps, 50),
                percentile(&gaps, 99),
                gaps[gaps.len() - 1],
                percentile(&trips, 50),
                percentile(&trips, 99),
                trips[trips.len() - 1],
            );
        }
        set_sampling_interval(&board, 19);
    }
    assert!(board.events.named("runtime-crashed").is_empty(), "no crash");
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn lab_digital_input_traffic() {
    let board = Board::connect();
    board.apply(vec![node("btn", "Button", serde_json::json!({ "instance": "Button", "pin": 2, "isPullup": true }))]);
    std::thread::sleep(Duration::from_millis(500));
    let from = board.link.lock().unwrap().received.len();
    std::thread::sleep(Duration::from_secs(3));
    let quiet = board.link.lock().unwrap().received.len() - from;
    eprintln!("a steady pull-up input on pin 2: {quiet} bytes from the board in 3 s");
    assert_eq!(quiet, 0, "a steady pin is silent");

    // A change the test can make with nothing wired: the pin's mode.
    let wait_for_port_report = |written: &[u8]| -> Option<(Duration, Vec<u8>)> {
        let (asked, from) = {
            let mut link = board.link.lock().unwrap();
            let from = link.received.len();
            link.port.write_all(written).unwrap();
            (Instant::now(), from)
        };
        while asked.elapsed() < Duration::from_millis(300) {
            std::thread::sleep(Duration::from_micros(200));
            let link = board.link.lock().unwrap();
            if let Some(at) = link.received[from..].windows(3).position(|w| w[0] == 0x90 && w[1] < 0x80 && w[2] < 0x80) {
                let end = from + at + 3;
                let arrived = link.reads.iter().find(|(_, read_end)| *read_end >= end).unwrap().0;
                return Some((arrived.saturating_duration_since(asked), link.received[from..end].to_vec()));
            }
        }
        None
    };
    let (mut floating, mut pulled, mut enabled) = (Vec::new(), Vec::new(), Vec::new());
    let mut seen = Vec::new();
    for _ in 0..20 {
        // INPUT (floating), then back to INPUT_PULLUP.
        let float = wait_for_port_report(&[0xF4, 2, 0]);
        std::thread::sleep(Duration::from_millis(50));
        let pull = wait_for_port_report(&[0xF4, 2, 11]);
        std::thread::sleep(Duration::from_millis(50));
        // Re-enabling the port's reporting makes the board answer with its value.
        let enable = wait_for_port_report(&[0xD0, 1]);
        for (into, got) in [(&mut floating, float), (&mut pulled, pull), (&mut enabled, enable)] {
            if let Some((took, bytes)) = got {
                into.push(took);
                seen.push(bytes);
            }
        }
    }
    seen.sort();
    seen.dedup();
    eprintln!("port reports seen: {:?}", seen.iter().map(|b| hex(b)).collect::<Vec<_>>());
    for (label, samples) in [("mode → INPUT", floating), ("mode → INPUT_PULLUP", pulled), ("REPORT_DIGITAL enable", enabled)] {
        if samples.is_empty() {
            eprintln!("{label}: no port report in 20 tries");
        } else {
            eprintln!("{} (of 20 tries; 3 bytes each)", summary(&format!("{label} → port report"), samples));
        }
    }
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn lab_an_i2c_device_that_never_answers() {
    let board = Board::connect();
    board.apply(vec![floating_a0()]);
    std::thread::sleep(Duration::from_millis(500));
    let window = Duration::from_secs(4);
    let measure = |label: &str| {
        let (from, diagnostics_before) =
            (board.link.lock().unwrap().received.len(), board.events.named("node-diagnostic").len());
        std::thread::sleep(window);
        let link = board.link.lock().unwrap();
        let bytes = &link.received[from..];
        let a0 = analog_reports(&link, from).len();
        let secs = window.as_secs_f64();
        eprintln!(
            "{label}: {:.0} bytes/s from the board, {:.1} I2C replies/s, {:.1} error strings/s, {:.1} A0 reports/s, {} node diagnostics in the window",
            bytes.len() as f64 / secs,
            count(bytes, &[START_SYSEX, 0x77]) as f64 / secs,
            count(bytes, &[START_SYSEX, 0x71]) as f64 / secs,
            a0 as f64 / secs,
            board.events.named("node-diagnostic").len() - diagnostics_before,
        );
    };
    measure("A0 alone");
    for ms in [100u32, 50, 20, 10] {
        let from = board.link.lock().unwrap().received.len();
        board.apply(vec![floating_a0(), i2c_device(0x42, ms)]);
        if ms == 100 {
            std::thread::sleep(Duration::from_millis(400));
            let link = board.link.lock().unwrap();
            let bytes = &link.received[from..];
            if let Some(start) = bytes.windows(2).position(|w| w == [START_SYSEX, 0x71]) {
                let end = (start + 64).min(bytes.len());
                eprintln!("no-ACK traffic for one interval: {}", hex(&bytes[start..end]));
                record("nano_ch340_i2c_no_ack.hex", &bytes[start..end]);
            }
        }
        std::thread::sleep(Duration::from_millis(1500));
        measure(&format!("A0 + an I2C device at an empty address, autoread every {ms} ms (after 1.5 s)"));
    }
    eprintln!("diagnostics: {:?}", board.events.named("node-diagnostic"));
    board.apply(vec![floating_a0()]);
    std::thread::sleep(Duration::from_millis(500));
    measure("A0 alone again");
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn lab_what_a_flow_update_writes() {
    let board = Board::connect();
    let base = || vec![floating_a0(), i2c_device(0x42, 100), led()];
    let written = |label: &str, nodes: Vec<FlowNode>| {
        let from = board.link.lock().unwrap().writes.len();
        board.apply(nodes);
        std::thread::sleep(Duration::from_millis(200));
        let link = board.link.lock().unwrap();
        eprintln!("{label}: {} bytes written: {}", link.writes.len() - from, hex(&link.writes[from..]));
    };
    written("first apply (A0 sensor + I2C autoread + LED)", base());
    let with = |interval: u32| {
        let mut nodes = base();
        nodes.push(node("iv", "Interval", serde_json::json!({ "interval": interval })));
        nodes
    };
    written("an unrelated node added", with(500));
    written("the unrelated node's setting changed", with(700));
    written("the same flow again (a node moved)", with(700));
    let mut second = with(700);
    second.push(node(
        "dev2",
        "I2cDevice",
        serde_json::json!({
            "instance": "I2cDevice", "address": 0x43, "register": 0, "readLength": 2,
            "output": "raw", "freq": 100, "autoread": true,
        }),
    ));
    written("a second I2C device added", second);
    written("the second I2C device removed", with(700));
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn lab_reset_recovery_time() {
    let (mut announced, mut restored) = (Vec::new(), Vec::new());
    for _ in 0..10 {
        let board = Board::connect();
        board.apply(vec![led()]);
        board.call("led", "true", ComponentValue::Bool(true));
        board.expect_pin(LED_PIN, ON, SETTLE, "Led true");
        let mark = board.link.lock().unwrap().received.len();
        board.reset_board();
        let edge = Instant::now();
        loop {
            let seen = board.link.lock().unwrap().received[mark..].windows(2).any(|w| w == [START_SYSEX, 0x79]);
            if seen {
                break;
            }
            assert!(edge.elapsed() < Duration::from_secs(10), "no re-announce");
            std::thread::sleep(Duration::from_millis(2));
        }
        announced.push(edge.elapsed());
        board.expect_pin(LED_PIN, ON, Duration::from_secs(10), "the LED after a board reset");
        restored.push(edge.elapsed());
    }
    eprintln!("{}", summary("reset edge → firmware re-announced", announced));
    eprintln!("{}", summary("reset edge → LED restored (as the board's pin state says)", restored));
}

// --- Lab: wired inputs ------------------------------------------------------

fn env_number(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(default)
}

/// The analog reports for `channel` in `received[from..]`: when the read that
/// completed each came in, and its value.
fn channel_reports(link: &Link, from: usize, channel: u8) -> Vec<(Instant, u32)> {
    let bytes = &link.received;
    let mut reports = Vec::new();
    let mut read = 0;
    for i in from..bytes.len().saturating_sub(2) {
        if bytes[i] != (0xE0 | channel) || bytes[i + 1] >= 0x80 || bytes[i + 2] >= 0x80 {
            continue;
        }
        while link.reads[read].1 < i + 3 {
            read += 1;
        }
        reports.push((link.reads[read].0, u32::from(bytes[i + 1]) | (u32::from(bytes[i + 2]) << 7)));
    }
    reports
}

/// The level of digital `pin` in each report of its port in `received[from..]`,
/// and when the read that completed the report came in.
fn pin_levels(link: &Link, from: usize, pin: u8) -> Vec<(Instant, bool)> {
    let bytes = &link.received;
    let mut levels = Vec::new();
    let mut read = 0;
    for i in from..bytes.len().saturating_sub(2) {
        if bytes[i] != (0x90 | (pin / 8)) || bytes[i + 1] >= 0x80 || bytes[i + 2] >= 0x80 {
            continue;
        }
        while link.reads[read].1 < i + 3 {
            read += 1;
        }
        let port = u16::from(bytes[i + 1]) | (u16::from(bytes[i + 2]) << 7);
        levels.push((link.reads[read].0, port & (1 << (pin % 8)) != 0));
    }
    levels
}

/// From each of `changes` to the first webview message at or after it that
/// carries an event of `source`.
fn to_the_webview(changes: &[Instant], messages: &[(Instant, Vec<serde_json::Value>)], source: &str) -> Vec<Duration> {
    let carrying: Vec<Instant> =
        messages.iter().filter(|(_, events)| from_source(events, source) > 0).map(|(at, _)| *at).collect();
    changes
        .iter()
        .filter_map(|change| carrying.iter().find(|at| *at >= change).map(|at| at.duration_since(*change)))
        .collect()
}

/// A button and a potentiometer (and a PN532 NFC reader) on a real board,
/// through the runtime actor:
/// what the wire carries at rest, and (with hands on the board) how long a
/// press and a turn take from the read that brought them in to the webview
/// message carrying their event.
///
/// From `apps/web` (a name after `bun run smoke:hardware --` adds to the
/// suite's filter, it does not narrow it):
///
/// `MICROFLOW_HW_POT=1 MICROFLOW_HW_NFC=0x24 MICROFLOW_HW_HANDS_S=20 cargo test
/// --manifest-path src-tauri/Cargo.toml --lib lab_wired_button_and_pot -- --ignored --nocapture`
///
/// - `MICROFLOW_HW_BUTTON_PIN` (default 3): the button's digital pin.
/// - `MICROFLOW_HW_BUTTON_PULLUP=1`: the button closes to ground and needs the
///   internal pull-up. Without it the pin is a plain input (external resistor).
/// - `MICROFLOW_HW_POT` (default 1): the potentiometer's analog channel.
/// - `MICROFLOW_HW_POT_THRESHOLD` (default 0): the Sensor's change threshold;
///   a new Sensor node has 1.
/// - `MICROFLOW_HW_NFC=0x24`: a PN532 on the I2C bus (A4/A5) at that address,
///   read by a `Pn532` node alongside.
/// - `MICROFLOW_HW_HANDS_S` (default 0): seconds to press and turn. At 0 only
///   the rest is measured.
/// - `MICROFLOW_HW_ARM_S` (default 0): wait up to this long for a first press
///   before the hands-on window opens. At 0 it opens at once.
///
/// Drives no pin.
#[test]
#[ignore = "needs a board running StandardFirmata with a button and a potentiometer (bun run smoke:hardware)"]
fn lab_wired_button_and_pot() {
    let button_pin = u8::try_from(env_number("MICROFLOW_HW_BUTTON_PIN", 3)).expect("a pin");
    let pot = u8::try_from(env_number("MICROFLOW_HW_POT", 1)).expect("an analog channel");
    let pullup = env_number("MICROFLOW_HW_BUTTON_PULLUP", 0) != 0;
    let threshold = env_number("MICROFLOW_HW_POT_THRESHOLD", 0);
    let hands = Duration::from_secs(env_number("MICROFLOW_HW_HANDS_S", 0));
    let arm = Duration::from_secs(env_number("MICROFLOW_HW_ARM_S", 0));

    let nfc = std::env::var("MICROFLOW_HW_NFC").ok().map(|address| {
        let address = address.trim();
        address
            .strip_prefix("0x")
            .map_or_else(|| address.parse::<u8>().ok(), |hex| u8::from_str_radix(hex, 16).ok())
            .unwrap_or_else(|| panic!("bad MICROFLOW_HW_NFC {address:?}"))
    });

    let board = Board::connect();
    let mut nodes = vec![
        node("btn", "Button", serde_json::json!({ "instance": "Button", "pin": button_pin, "isPullup": pullup })),
        node("pot", "Sensor", serde_json::json!({ "instance": "Sensor", "pin": format!("A{pot}"), "type": "analog", "threshold": threshold })),
    ];
    if let Some(address) = nfc {
        nodes.push(node("nfc", "Pn532", serde_json::json!({ "instance": "Pn532", "address": address, "pollIntervalMs": 300 })));
    }
    board.apply(nodes);
    std::thread::sleep(Duration::from_millis(1500));

    let measure = |label: &str, window: Duration| {
        let (from, written_before, since) = {
            let link = board.link.lock().unwrap();
            (link.received.len(), link.written, Instant::now())
        };
        let diagnostics_before = board.events.named("node-diagnostic").len();
        std::thread::sleep(window);
        let secs = since.elapsed().as_secs_f64();
        let messages = board.events.messages_since(since);
        let link = board.link.lock().unwrap();
        let bytes = link.received.len() - from;
        let written = link.written - written_before;
        let (i2c_replies, error_strings) =
            (count(&link.received[from..], &[START_SYSEX, 0x77]), count(&link.received[from..], &[START_SYSEX, 0x71]));
        let reports = channel_reports(&link, from, pot);
        let every_level = pin_levels(&link, 0, button_pin);
        drop(link);
        // The level the window opened at is the last one reported before it.
        let mut level = every_level.iter().rev().find(|(at, _)| *at < since).map(|(_, level)| *level);
        let resting = level.map_or("never reported", |high| if high { "high" } else { "low" });
        let levels: Vec<(Instant, bool)> = every_level.into_iter().filter(|(at, _)| *at >= since).collect();
        let edges: Vec<(Instant, bool)> =
            levels.iter().copied().filter(|(_, now)| level.replace(*now).is_some_and(|before| before != *now)).collect();

        let events: Vec<&serde_json::Value> = messages.iter().flat_map(|(_, events)| events).collect();
        let (pot_events, button_events) = (
            events.iter().filter(|event| event["source"] == "pot").count(),
            events.iter().filter(|event| event["source"] == "btn").count(),
        );
        eprintln!("\n== {label} ({secs:.1} s)");
        eprintln!(
            "wire: {:.0} bytes/s in, {:.0} bytes/s out; A{pot} {:.1} reports/s; pin {button_pin} {resting} at the start, {} port reports",
            bytes as f64 / secs,
            written as f64 / secs,
            reports.len() as f64 / secs,
            levels.len()
        );
        if nfc.is_some() {
            let cards: Vec<String> =
                events.iter().filter(|event| event["source"] == "nfc").map(|event| event["value"].to_string()).collect();
            eprintln!(
                "NFC reader: {:.1} I2C replies/s, {:.1} error strings/s, {} node diagnostics; {} events {cards:?}",
                i2c_replies as f64 / secs,
                error_strings as f64 / secs,
                board.events.named("node-diagnostic").len() - diagnostics_before,
                cards.len()
            );
        }
        eprintln!(
            "webview: {:.1} messages/s carrying {:.1} Sensor events/s and {button_events} Button events",
            messages.len() as f64 / secs,
            pot_events as f64 / secs,
        );
        if let (Some(low), Some(high)) = (reports.iter().map(|r| r.1).min(), reports.iter().map(|r| r.1).max()) {
            let seen = last_per_read(&reports);
            let moved: Vec<Instant> = seen.windows(2).filter(|w| w[0].1 != w[1].1).map(|w| w[1].0).collect();
            eprintln!(
                "A{pot}: {low}..{high}; {} of {} reports change the value ({:.1}/s)",
                moved.len(),
                seen.len(),
                moved.len() as f64 / secs
            );
            let latency = to_the_webview(&moved, &messages, "pot");
            if !latency.is_empty() {
                eprintln!("{}", summary(&format!("A{pot} changed report read → message with its Sensor event"), latency));
            }
        }
        if !edges.is_empty() {
            let bounces = edges.windows(2).filter(|w| w[1].0.duration_since(w[0].0) < Duration::from_millis(10)).count();
            eprintln!(
                "pin {button_pin}: {} edges ({} to high), {bounces} within 10 ms of the one before",
                edges.len(),
                edges.iter().filter(|edge| edge.1).count()
            );
            let instants: Vec<Instant> = edges.iter().map(|edge| edge.0).collect();
            let latency = to_the_webview(&instants, &messages, "btn");
            if !latency.is_empty() {
                eprintln!("{}", summary(&format!("pin {button_pin} edge read → message with a Button event"), latency));
            }
        }
        if let Some(event) = events.iter().find(|event| event["source"] == "btn") {
            eprintln!("a Button event: {event}");
        }
        (levels.len(), reports.len())
    };

    let (port_reports, analog_reports) = measure("at rest: hands off", Duration::from_secs(4));
    assert!(analog_reports > 0, "A{pot} reports once the flow enables it");
    eprintln!("{}", summary("pin-state query → answer, with these inputs live", pin_state_round_trips(&board, 150)));
    if port_reports > 0 {
        eprintln!("pin {button_pin} moved with hands off: a floating input? (MICROFLOW_HW_BUTTON_PULLUP=1 for a button to ground)");
    }
    if !hands.is_zero() {
        if !arm.is_zero() {
            // Wait for a first press, so the window opens when someone is there.
            eprintln!("\n>>> armed: the first press of the button opens the window (waiting up to {} s)", arm.as_secs());
            let (from, armed) = (board.link.lock().unwrap().received.len(), Instant::now());
            while pin_levels(&board.link.lock().unwrap(), from, button_pin).is_empty() {
                assert!(armed.elapsed() < arm, "nobody pressed the button in {arm:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
            eprintln!("first press after {:.1?}", armed.elapsed());
        }
        eprintln!("\n>>> press the button, turn the potentiometer and present a card for {} s", hands.as_secs());
        measure("hands on", hands);
    }
    assert!(board.events.named("runtime-crashed").is_empty(), "no crash");
    assert!(board.events.named("node-diagnostic").iter().all(|d| d["severity"] != "error"), "no node errors");
}

/// A `Pn532` node polling a PN532 for a long time: when (if ever) its I2C
/// replies stop. Prints the reply rate every 10 s and fails at the first
/// window without a reply.
///
/// `MICROFLOW_HW_NFC=0x24 MICROFLOW_HW_SOAK_S=1800 cargo test --manifest-path
/// src-tauri/Cargo.toml --lib lab_pn532_soak -- --ignored --nocapture`
///
/// - `MICROFLOW_HW_SOAK_S` (default 1200): how long to poll.
/// - `MICROFLOW_HW_POT`: also enable that analog channel, like the bench flow.
#[test]
#[ignore = "needs a board running StandardFirmata with a PN532 on I2C (bun run smoke:hardware)"]
fn lab_pn532_soak() {
    let address = std::env::var("MICROFLOW_HW_NFC").map_or(0x24, |address| {
        let address = address.trim();
        address
            .strip_prefix("0x")
            .map_or_else(|| address.parse::<u8>().ok(), |hex| u8::from_str_radix(hex, 16).ok())
            .unwrap_or_else(|| panic!("bad MICROFLOW_HW_NFC {address:?}"))
    });
    let soak = Duration::from_secs(env_number("MICROFLOW_HW_SOAK_S", 1200));
    let board = Board::connect();
    let mut nodes =
        vec![node("nfc", "Pn532", serde_json::json!({ "instance": "Pn532", "address": address, "pollIntervalMs": 300 }))];
    if let Ok(pot) = std::env::var("MICROFLOW_HW_POT") {
        nodes.push(node("pot", "Sensor", serde_json::json!({ "instance": "Sensor", "pin": format!("A{}", pot.trim()), "type": "analog", "threshold": 1 })));
    }
    board.apply(nodes);
    std::thread::sleep(Duration::from_millis(1500));

    let started = Instant::now();
    let (mut replies_total, mut errors_total) = (0, 0);
    while started.elapsed() < soak {
        let from = board.link.lock().unwrap().received.len();
        std::thread::sleep(Duration::from_secs(10));
        let link = board.link.lock().unwrap();
        let (replies, errors) =
            (count(&link.received[from..], &[START_SYSEX, 0x77]), count(&link.received[from..], &[START_SYSEX, 0x71]));
        // `D5 4B 00` (InListPassiveTarget: no target) as Firmata's 7-bit pairs.
        let no_card = count(&link.received[from..], &[0x55, 0x01, 0x4B, 0x00, 0x00, 0x00]);
        let bytes = link.received.len() - from;
        drop(link);
        replies_total += replies;
        errors_total += errors;
        let diagnostics = board.events.named("node-diagnostic").len();
        eprintln!(
            "{:>6.0} s: {replies} I2C replies ({no_card} \"no card\" responses), {errors} error strings, {diagnostics} node diagnostics so far",
            started.elapsed().as_secs_f64()
        );
        if replies == 0 {
            // Is the board itself still there, or only the reader gone?
            eprintln!("no reply in 10 s; {bytes} bytes in from the board in that window");
            let (start, asked) = {
                let mut link = board.link.lock().unwrap();
                link.port.write_all(&[START_SYSEX, PIN_STATE_QUERY, LED_PIN, END_SYSEX]).unwrap();
                (link.received.len(), Instant::now())
            };
            std::thread::sleep(Duration::from_secs(2));
            let link = board.link.lock().unwrap();
            let answered = count(&link.received[start..], &[START_SYSEX, PIN_STATE_RESPONSE, LED_PIN]) > 0;
            eprintln!(
                "a pin-state query {} within {:.1?}; {} bytes in since",
                if answered { "is answered" } else { "gets no answer" },
                asked.elapsed(),
                link.received.len() - start
            );
        }
        assert!(replies > 0, "the PN532 stopped replying after {:.0?} ({replies_total} replies, {errors_total} error strings before)", started.elapsed());
    }
    eprintln!("still replying after {soak:?}: {replies_total} replies, {errors_total} error strings");
}

#[test]
fn pin_state_responses_parse() {
    assert_eq!(parse_pin_state(&[0x90, 0, 0, START_SYSEX, PIN_STATE_RESPONSE, 13, 1, 1, END_SYSEX], 13), Some((1, 1)));
    // Multi-byte state: 200 = 0x48 | (0x01 << 7).
    assert_eq!(parse_pin_state(&[START_SYSEX, PIN_STATE_RESPONSE, 9, 3, 0x48, 0x01, END_SYSEX], 9), Some((3, 200)));
    assert_eq!(parse_pin_state(&[START_SYSEX, PIN_STATE_RESPONSE, 9, 3, 0x48], 9), None, "incomplete");
    assert_eq!(parse_pin_state(&[START_SYSEX, PIN_STATE_RESPONSE, 12, 1, 1, END_SYSEX], 13), None, "other pin");
}
