//! Hardware smoke: what a real board's serial port does around a reset.
//!
//! The probe's deadlines are sized from these numbers. `#[ignore]`d — they need
//! a board running `StandardFirmata` (`bun run smoke:hardware`, from apps/web).
//! They print what they measure (run with `--nocapture`) and assert only what
//! the probe relies on.

use std::io::{Read, Write};
use std::time::{Duration, Instant};

fn board_port() -> String {
    std::env::var("MICROFLOW_HW_PORT").expect("MICROFLOW_HW_PORT names the board's port")
}

fn open(baud: u32) -> Box<dyn serialport::SerialPort> {
    serialport::new(board_port(), baud).timeout(Duration::from_millis(5)).open().expect("the port opens")
}

/// Everything read until `done` says so or `window` passes: the bytes, and when
/// each read ended (offset into the bytes).
fn read_until(
    port: &mut Box<dyn serialport::SerialPort>,
    window: Duration,
    done: impl Fn(&[u8]) -> bool,
) -> (Vec<u8>, Vec<(Instant, usize)>) {
    let until = Instant::now() + window;
    let (mut bytes, mut reads) = (Vec::new(), Vec::new());
    let mut buf = [0u8; 256];
    while Instant::now() < until {
        if let Ok(n) = port.read(&mut buf) {
            if n > 0 {
                bytes.extend_from_slice(&buf[..n]);
                reads.push((Instant::now(), bytes.len()));
                if done(&bytes) {
                    break;
                }
            }
        }
    }
    (bytes, reads)
}

/// The end of the first complete firmware report (`F0 79 … F7`) in `bytes`.
fn firmware_report_end(bytes: &[u8]) -> Option<usize> {
    let start = bytes.windows(2).position(|w| w == [0xF0, 0x79])?;
    bytes[start..].iter().position(|&b| b == 0xF7).map(|end| start + end + 1)
}

fn announcements(bytes: &[u8]) -> usize {
    bytes.windows(2).filter(|w| *w == [0xF0, 0x79]).count()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(" ")
}

fn stats(label: &str, samples: &[Option<Duration>]) -> String {
    let mut seen: Vec<Duration> = samples.iter().flatten().copied().collect();
    seen.sort_unstable();
    if seen.is_empty() {
        return format!("{label}: none of {}", samples.len());
    }
    format!(
        "{label}: {}/{} min {:.1?} median {:.1?} max {:.1?}",
        seen.len(),
        samples.len(),
        seen[0],
        seen[seen.len() / 2],
        seen[seen.len() - 1]
    )
}

/// When the read that completed the firmware report came in, from `since`.
fn announced_after(since: Instant, bytes: &[u8], reads: &[(Instant, usize)]) -> Option<Duration> {
    let end = firmware_report_end(bytes)?;
    reads.iter().find(|(_, read_end)| *read_end >= end).map(|(at, _)| at.duration_since(since))
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn lab_does_opening_the_port_reset_the_board() {
    let window = Duration::from_secs(6);
    let (mut opens, mut first_bytes, mut reopen) = (Vec::new(), Vec::new(), Vec::new());
    for round in 0..10 {
        // A port left closed for a while, then opened with nothing written.
        std::thread::sleep(Duration::from_millis(500));
        let opening = Instant::now();
        let mut port = open(57600);
        let opened = Instant::now();
        opens.push(Some(opened - opening));
        let (bytes, reads) = read_until(&mut port, window, |b| firmware_report_end(b).is_some());
        first_bytes.push(reads.first().map(|(at, _)| at.duration_since(opened)));
        let announced = announced_after(opened, &bytes, &reads);
        if round == 0 {
            eprintln!("boot announcement after a bare open ({} bytes): {}", bytes.len(), hex(&bytes));
        }
        // Close and reopen at once.
        drop(port);
        let reopened_at = Instant::now();
        let mut port = open(57600);
        let (bytes, reads) = read_until(&mut port, window, |b| firmware_report_end(b).is_some());
        reopen.push(announced_after(reopened_at, &bytes, &reads));
        eprintln!("round {round}: open → announcement {announced:?}; close+reopen → announcement {:?}", reopen[round]);
        opens.push(None);
        reopen.push(announced);
    }
    eprintln!("{}", stats("open()", &opens));
    eprintln!("{}", stats("open → first byte", &first_bytes));
    eprintln!("{}", stats("open (either) → announcement complete", &reopen));
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn lab_boot_floor_from_the_dtr_edge() {
    let mut port = open(57600);
    let _ = read_until(&mut port, Duration::from_secs(6), |b| firmware_report_end(b).is_some());
    for pulse_ms in [250u64, 50, 5] {
        let (mut first, mut announced, mut answered) = (Vec::new(), Vec::new(), Vec::new());
        for _ in 0..10 {
            port.write_data_terminal_ready(false).unwrap();
            port.write_request_to_send(false).unwrap();
            std::thread::sleep(Duration::from_millis(pulse_ms));
            let _ = port.clear(serialport::ClearBuffer::Input);
            port.write_data_terminal_ready(true).unwrap();
            port.write_request_to_send(true).unwrap();
            let edge = Instant::now();
            let (bytes, reads) = read_until(&mut port, Duration::from_secs(6), |b| firmware_report_end(b).is_some());
            first.push(reads.first().map(|(at, _)| at.duration_since(edge)));
            announced.push(announced_after(edge, &bytes, &reads));
            assert_eq!(announcements(&bytes), usize::from(announced.last().unwrap().is_some()));
            // The board is in its loop: how fast does a firmware query answer?
            let asked = Instant::now();
            port.write_all(&[0xF0, 0x79, 0xF7]).unwrap();
            let (bytes, reads) = read_until(&mut port, Duration::from_secs(1), |b| firmware_report_end(b).is_some());
            answered.push(announced_after(asked, &bytes, &reads));
        }
        eprintln!("DTR low for {pulse_ms} ms, then high:");
        eprintln!("  {}", stats("edge → first byte", &first));
        eprintln!("  {}", stats("edge → announcement complete", &announced));
        eprintln!("  {}", stats("firmware query → answer, once booted", &answered));
    }

    // A query written while the board is still booting: is it answered later
    // (buffered by the bridge chip / UART) or lost?
    let mut answered_twice = 0;
    for _ in 0..5 {
        port.write_data_terminal_ready(false).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        let _ = port.clear(serialport::ClearBuffer::Input);
        port.write_data_terminal_ready(true).unwrap();
        std::thread::sleep(Duration::from_millis(1500));
        port.write_all(&[0xF0, 0x79, 0xF7]).unwrap();
        let (bytes, _) = read_until(&mut port, Duration::from_millis(3500), |b| announcements(b) >= 2);
        answered_twice += usize::from(announcements(&bytes) >= 2);
    }
    eprintln!("a query written 1.5 s into the boot was answered after it in {answered_twice}/5 runs");
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn lab_capabilities_and_the_wrong_baud() {
    let mut port = open(57600);
    let _ = read_until(&mut port, Duration::from_secs(6), |b| firmware_report_end(b).is_some());
    let analog_mapping_end = |b: &[u8]| {
        b.windows(2).position(|w| w == [0xF0, 0x6A]).and_then(|s| b[s..].iter().position(|&x| x == 0xF7).map(|e| s + e + 1))
    };
    let mut complete = Vec::new();
    for round in 0..10 {
        let asked = Instant::now();
        port.write_all(&[0xF0, 0x6B, 0xF7, 0xF0, 0x69, 0xF7]).unwrap();
        let (bytes, reads) = read_until(&mut port, Duration::from_secs(2), |b| analog_mapping_end(b).is_some());
        let end = analog_mapping_end(&bytes);
        complete.push(end.and_then(|end| reads.iter().find(|(_, e)| *e >= end).map(|(at, _)| *at - asked)));
        if round == 0 {
            eprintln!("capability + analog mapping reply ({} bytes): {}", bytes.len(), hex(&bytes));
        }
    }
    eprintln!("{}", stats("capability + analog-mapping queries → both complete", &complete));
    drop(port);

    // The wrong baud: what the boot looks like, and whether the right baud
    // answers afterwards without another reset.
    let (mut garbage, mut switched) = (Vec::new(), Vec::new());
    for round in 0..10 {
        std::thread::sleep(Duration::from_millis(200));
        let mut port = open(115_200);
        let opened = Instant::now();
        port.write_all(&[0xF9, 0xF0, 0x79, 0xF7]).unwrap();
        let (bytes, reads) = read_until(&mut port, Duration::from_millis(3500), |b| firmware_report_end(b).is_some());
        assert!(firmware_report_end(&bytes).is_none(), "Firmata parsed at the wrong baud: {}", hex(&bytes));
        garbage.push(reads.first().map(|(at, _)| at.duration_since(opened)));
        if round == 0 {
            eprintln!("boot at 115200 ({} bytes): {}", bytes.len(), hex(&bytes));
        }
        port.set_baud_rate(57600).unwrap();
        let _ = port.clear(serialport::ClearBuffer::Input);
        let asked = Instant::now();
        port.write_all(&[0xF0, 0x79, 0xF7]).unwrap();
        let (bytes, reads) = read_until(&mut port, Duration::from_millis(3500), |b| firmware_report_end(b).is_some());
        switched.push(announced_after(asked, &bytes, &reads));
    }
    eprintln!("{}", stats("wrong baud: open → first (garbage) byte", &garbage));
    eprintln!("{}", stats("baud switched on the open port, no reset: query → answer", &switched));
}

/// The real probe port, stamping what the handshake does on it.
struct Stamped {
    inner: super::firmata::SerialProbePort,
    edge: Option<Instant>,
    first_byte: Option<Instant>,
    bytes: Vec<u8>,
    capabilities_asked: Option<Instant>,
    bauds: Vec<u32>,
}

impl super::firmata::ProbePort for Stamped {
    fn now_ms(&mut self) -> f64 {
        self.inner.now_ms()
    }
    fn reset(&mut self, pulse_ms: u32) {
        self.inner.reset(pulse_ms);
        self.edge = Some(Instant::now());
    }
    fn set_baud(&mut self, baud: u32) -> std::io::Result<()> {
        self.bauds.push(baud);
        self.inner.set_baud(baud)
    }
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if bytes == [0xF0, 0x6B, 0xF7] {
            self.capabilities_asked = Some(Instant::now());
        }
        self.inner.write(bytes)
    }
    fn read(&mut self, wait_ms: u32) -> std::io::Result<Vec<u8>> {
        let bytes = self.inner.read(wait_ms)?;
        if !bytes.is_empty() {
            self.first_byte.get_or_insert_with(Instant::now);
            self.bytes.extend_from_slice(&bytes);
        }
        Ok(bytes)
    }
}

fn stamped(baud: u32) -> (Instant, Stamped) {
    let opening = Instant::now();
    let port = serialport::new(board_port(), baud).timeout(Duration::from_millis(10)).open().expect("the port opens");
    let inner = super::firmata::SerialProbePort { port, started: Instant::now() };
    (opening, Stamped { inner, edge: None, first_byte: None, bytes: Vec::new(), capabilities_asked: None, bauds: Vec::new() })
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn lab_connect_phases_over_thirty_cold_connects() {
    let (mut opened, mut edges, mut first, mut firmware, mut capabilities, mut totals) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut failures = 0;
    let mut announced = Vec::new();
    for round in 0..30 {
        // Closed for a moment, as between two sessions.
        std::thread::sleep(Duration::from_millis(200));
        let (opening, mut port) = stamped(microflow_core::firmata::probe::FIRST_BAUD);
        let open_done = Instant::now();
        let found = super::firmata::run_probe(&mut port);
        let done = Instant::now();
        let Some(found) = found else {
            failures += 1;
            eprintln!("round {round}: NO FIRMATA after {:.1?}; read {}", done - opening, hex(&port.bytes));
            continue;
        };
        assert_eq!(found.client.firmware_name, "StandardFirmata.ino");
        assert_eq!(found.client.profile.len(), 22, "round {round}: the whole pin table");
        assert!(port.bauds.is_empty(), "round {round}: found at the first baud");
        let (edge, asked) = (port.edge.unwrap(), port.capabilities_asked.unwrap());
        opened.push(Some(open_done - opening));
        edges.push(Some(edge - opening));
        first.push(port.first_byte.map(|at| at - edge));
        firmware.push(Some(asked - edge));
        capabilities.push(Some(done - asked));
        totals.push(Some(done - opening));
        announced.push(announcements(&port.bytes));
    }
    eprintln!("{}", stats("open()", &opened));
    eprintln!("{}", stats("open start → DTR edge", &edges));
    eprintln!("{}", stats("DTR edge → first byte", &first));
    eprintln!("{}", stats("DTR edge → firmware parsed (capability queries written)", &firmware));
    eprintln!("{}", stats("capability queries → pin table complete", &capabilities));
    eprintln!("{}", stats("connect total (open start → port ready to hand over)", &totals));
    eprintln!("firmware reports read per connect (the announcement, plus one per query the sketch buffered while booting): {announced:?}");
    assert_eq!(failures, 0, "every connect found the board");
}

#[test]
#[ignore = "needs a board running StandardFirmata (bun run smoke:hardware)"]
fn lab_failed_probe_time() {
    // The sketch runs at 57600: a probe that only knew 115200 and 230400 would
    // fail on it. The shared machine cannot be told other bauds, so this drives
    // the same port the same way and stops the clock where the machine would:
    // the boot deadline at a wrong baud, then one answer deadline.
    use microflow_core::firmata::probe::{ANSWER_TIMEOUT_MS, BOOT_QUIET_MS, BOOT_REQUERY_MS, BOOT_TIMEOUT_MS, RESET_PULSE_MS};
    use super::firmata::ProbePort;
    let mut wrong = Vec::new();
    for _ in 0..3 {
        let (opening, mut port) = stamped(115_200);
        port.reset(RESET_PULSE_MS);
        let edge = Instant::now();
        let mut seen = 0;
        // The machine's writes: one query at the pulse, then one a second
        // once the quiet period is over.
        port.write(&[0xF0, 0x79, 0xF7]).unwrap();
        let mut next_query = Duration::from_millis(u64::from(BOOT_QUIET_MS));
        while edge.elapsed() < Duration::from_millis(u64::from(BOOT_TIMEOUT_MS)) {
            if edge.elapsed() >= next_query {
                port.write(&[0xF0, 0x79, 0xF7]).unwrap();
                next_query += Duration::from_millis(u64::from(BOOT_REQUERY_MS));
            }
            seen += port.read(10).unwrap().len();
        }
        port.set_baud(230_400).unwrap();
        let switched = Instant::now();
        while switched.elapsed() < Duration::from_millis(u64::from(ANSWER_TIMEOUT_MS)) {
            port.write(&[0xF0, 0x79, 0xF7]).unwrap();
            for _ in 0..30 {
                seen += port.read(10).unwrap().len();
            }
        }
        wrong.push(Some(opening.elapsed()));
        assert!(firmware_report_end(&port.bytes).is_none(), "no Firmata at the wrong bauds");
        eprintln!("failed probe: {:.2?}, {seen} bytes of noise read", opening.elapsed());
    }
    eprintln!("{}", stats("a probe that finds no Firmata at either baud", &wrong));

    // And the second baud for real: 57600 found after a 115200 boot window,
    // with no reset in between.
    let mut found_second = Vec::new();
    for _ in 0..5 {
        let (_, mut port) = stamped(115_200);
        port.reset(RESET_PULSE_MS);
        let edge = Instant::now();
        while edge.elapsed() < Duration::from_millis(u64::from(BOOT_TIMEOUT_MS)) {
            let _ = port.read(10);
        }
        port.set_baud(57_600).unwrap();
        let asked = Instant::now();
        port.write(&[0xF0, 0x79, 0xF7]).unwrap();
        let mut bytes = Vec::new();
        while asked.elapsed() < Duration::from_millis(u64::from(ANSWER_TIMEOUT_MS)) && firmware_report_end(&bytes).is_none() {
            bytes.extend(port.read(10).unwrap());
        }
        found_second.push(firmware_report_end(&bytes).map(|_| asked.elapsed()));
    }
    eprintln!("{}", stats("second baud, no second reset: baud switch → firmware report", &found_second));
    assert!(found_second.iter().all(Option::is_some), "the second baud answered every time");
}

// --- I2C speed (docs/proposals/firmata-i2c-speed.md) ----------------------------

/// One I2C read to measure: `MICROFLOW_HW_I2C="0x68:0x3B:14,0x69:0x3B:14"`
/// (address:register:length; default one MPU6050 at 0x68, accel + temp + gyro).
#[derive(Debug, Clone, Copy)]
struct I2cTarget {
    address: u8,
    register: u8,
    length: u8,
}

fn i2c_targets() -> Vec<I2cTarget> {
    let spec = std::env::var("MICROFLOW_HW_I2C").unwrap_or_else(|_| "0x68:0x3B:14".to_string());
    let num = |s: &str| {
        let s = s.trim();
        s.strip_prefix("0x").map_or_else(|| s.parse::<u8>().ok(), |h| u8::from_str_radix(h, 16).ok())
    };
    spec.split(',')
        .filter(|s| !s.trim().is_empty())
        .map(|item| {
            let parts: Vec<&str> = item.split(':').collect();
            let field = |i: usize| parts.get(i).and_then(|s| num(s)).unwrap_or_else(|| panic!("bad MICROFLOW_HW_I2C entry {item:?}"));
            I2cTarget { address: field(0), register: field(1), length: field(2) }
        })
        .collect()
}

fn env_ms(name: &str, default: u32) -> u32 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return f64::NAN;
    }
    let at = ((sorted.len() - 1) as f64 * p).round() as usize;
    sorted[at]
}

fn summary(label: &str, mut ms: Vec<f64>) -> String {
    ms.sort_by(f64::total_cmp);
    format!(
        "{label}: n={} p50 {:.2} ms p95 {:.2} ms max {:.2} ms",
        ms.len(),
        percentile(&ms, 0.5),
        percentile(&ms, 0.95),
        ms.last().copied().unwrap_or(f64::NAN)
    )
}

/// A connected board's port with its codec, read with timestamps.
struct Session {
    port: Box<dyn serialport::SerialPort>,
    client: microflow_core::firmata::FirmataClient,
}

impl Session {
    fn send(&mut self, bytes: &[u8]) {
        self.port.write_all(bytes).expect("write");
    }

    /// Read for up to `wait`, feed the codec; the messages decoded, stamped.
    fn pump(&mut self, wait: Duration) -> Vec<(Instant, microflow_core::firmata::Message)> {
        let until = Instant::now() + wait;
        let mut buf = [0u8; 512];
        let mut out = Vec::new();
        loop {
            if let Ok(n) = self.port.read(&mut buf) {
                if n > 0 {
                    let at = Instant::now();
                    out.extend(self.client.feed(&buf[..n]).into_iter().map(|m| (at, m)));
                }
            }
            if Instant::now() >= until {
                return out;
            }
        }
    }
}

/// Probe the board (at the fast baud when `fast`), as the app connects.
fn connect_for_speed(fast: bool) -> (Session, u32, Duration) {
    use microflow_core::firmata::probe::{BaudSwitch, Probe};
    let (opening, mut port) = stamped(microflow_core::firmata::probe::FIRST_BAUD);
    let probe = Probe::new(BaudSwitch::InPlace).switching_to_fast_baud_if(fast);
    let found = super::firmata::run_probe_with(&mut port, probe).expect("Firmata answers");
    let took = opening.elapsed();
    let mut session = Session { port: port.inner.port, client: found.client };
    session.port.set_timeout(Duration::from_millis(1)).expect("timeout");
    (session, found.baud, took)
}

/// The round trip of a host request: pin 13 (the built-in LED, the one pin
/// this test drives) written and its state asked back, `n` times.
fn pin13_round_trips(session: &mut Session, n: usize) -> Vec<f64> {
    let frame = session.client.encode_set_pin_mode(13, microflow_core::firmata::MODE_OUTPUT);
    session.send(&frame);
    let mut trips = Vec::new();
    for i in 0..n {
        let mut frame = session.client.encode_digital_write(13, i % 2 == 0);
        frame.extend([0xF0, 0x6D, 13, 0xF7]); // PIN_STATE_QUERY 13
        let sent = Instant::now();
        session.send(&frame);
        let until = sent + Duration::from_millis(200);
        let mut buf = [0u8; 256];
        let mut seen = Vec::new();
        while Instant::now() < until {
            if let Ok(n) = session.port.read(&mut buf) {
                seen.extend_from_slice(&buf[..n]);
                if seen.windows(3).any(|w| w == [0xF0, 0x6E, 13]) && seen.ends_with(&[0xF7]) {
                    trips.push(sent.elapsed().as_secs_f64() * 1000.0);
                    break;
                }
            }
        }
    }
    let frame = session.client.encode_digital_write(13, false);
    session.send(&frame);
    trips
}

/// Configure the bus (400 kHz on firmware that takes a clock, unless
/// `MICROFLOW_HW_I2C_KHZ` says otherwise) and wake every MPU6050 among `targets`.
fn i2c_setup(session: &mut Session, targets: &[I2cTarget]) -> u16 {
    let features = session.client.microflow_features();
    let khz = if features.i2c_clock() { u16::try_from(env_ms("MICROFLOW_HW_I2C_KHZ", 400)).unwrap_or(400) } else { 100 };
    let config = if features.i2c_clock() {
        session.client.encode_i2c_config_clock(0, khz)
    } else {
        session.client.encode_i2c_config(0)
    };
    session.send(&config);
    for t in targets {
        if matches!(t.address, 0x68 | 0x69) && t.register == 0x3B {
            // MPU6050: clear SLEEP (PWR_MGMT_1 = 0).
            session.send(&session.client.encode_i2c_write(i32::from(t.address), &[0x6B, 0x00]));
        }
    }
    session.pump(Duration::from_millis(100));
    khz
}

/// Host-polled reads (stock firmware's way): each target read once, `n` times,
/// one request in flight at a time. Returns (target index, round trip ms).
fn polled_round_trips(session: &mut Session, targets: &[I2cTarget], n: usize) -> Vec<Vec<f64>> {
    let mut trips = vec![Vec::new(); targets.len()];
    session.client.i2c_data.clear();
    for _ in 0..n {
        for (i, t) in targets.iter().enumerate() {
            let sent = Instant::now();
            session.send(&session.client.encode_i2c_read_register(
                i32::from(t.address),
                i32::from(t.register),
                i32::from(t.length),
            ));
            let until = sent + Duration::from_millis(100);
            while Instant::now() < until {
                session.pump(Duration::from_millis(1));
                if let Some(reply) = session.client.i2c_data.pop() {
                    session.client.i2c_data.clear();
                    if reply.data.len() == usize::from(t.length) {
                        trips[i].push(sent.elapsed().as_secs_f64() * 1000.0);
                    }
                    break;
                }
            }
        }
    }
    trips
}

/// Board-side streams at `interval_ms` each with A0 reporting alongside, for
/// `window`: per target the samples and inter-arrival times, and A0's report
/// count.
fn streamed(session: &mut Session, targets: &[I2cTarget], interval_ms: u32, window: Duration) -> (Vec<Vec<f64>>, usize, usize) {
    use microflow_core::firmata::Message;
    session.send(&session.client.encode_report_analog(0, true));
    for t in targets {
        session.send(&session.client.encode_i2c_stream(
            i32::from(t.address),
            i32::from(t.register),
            i32::from(t.length),
            interval_ms,
        ));
    }
    session.client.i2c_data.clear();
    let mut last: Vec<Option<Instant>> = vec![None; targets.len()];
    let mut gaps = vec![Vec::new(); targets.len()];
    let (mut analog, mut short) = (0, 0);
    let until = Instant::now() + window;
    while Instant::now() < until {
        for (at, message) in session.pump(Duration::from_millis(2)) {
            match message {
                Message::Analog => analog += 1,
                Message::I2cReply => {
                    let reply = session.client.i2c_data.remove(0);
                    let Some(i) = targets.iter().position(|t| {
                        i32::from(t.address) == reply.address && i32::from(t.register) == reply.register
                    }) else {
                        continue;
                    };
                    if reply.data.len() < usize::from(targets[i].length) {
                        short += 1;
                        continue;
                    }
                    if let Some(before) = last[i] {
                        gaps[i].push(at.duration_since(before).as_secs_f64() * 1000.0);
                    }
                    last[i] = Some(at);
                }
                _ => {}
            }
        }
    }
    for t in targets {
        session.send(&session.client.encode_i2c_stop_stream(i32::from(t.address), i32::from(t.register)));
    }
    session.send(&session.client.encode_report_analog(0, false));
    session.pump(Duration::from_millis(100));
    (gaps, analog, short)
}

/// What the I2C package buys on this board: connect time, the round trip of a
/// host request (pin 13) and of a host-polled I2C read, and per-device sample
/// rate, jitter and short replies of board-side streams with A0 reporting
/// alongside — at 57600 and, where the firmware can switch, at the fast baud.
///
/// `MICROFLOW_HW_PORT=/dev/cu.wchusbserial… MICROFLOW_HW_I2C="0x68:0x3B:14,0x69:0x3B:14"
/// MICROFLOW_HW_I2C_MS=10 bun run smoke:hardware -- lab_i2c_speed --nocapture`
///
/// Drives only pin 13 as an output; I2C on A4/A5; A0 is read, never driven.
#[test]
#[ignore = "needs a board running Microflow's StandardFirmata with I2C devices (bun run smoke:hardware)"]
fn lab_i2c_speed() {
    let targets = i2c_targets();
    let interval_ms = env_ms("MICROFLOW_HW_I2C_MS", 10);
    let window = Duration::from_millis(u64::from(env_ms("MICROFLOW_HW_WINDOW_MS", 3000)));
    for fast in [false, true] {
        let (mut session, baud, took) = connect_for_speed(fast);
        let features = session.client.microflow_features();
        eprintln!(
            "\n== {} {} at {baud} baud: connect {:.0?}; features streams={} clock={} baud={}",
            session.client.firmware_name,
            session.client.firmware_version,
            took,
            features.streams(),
            features.i2c_clock(),
            features.baud(),
        );
        if fast && baud == microflow_core::firmata::probe::FIRST_BAUD {
            eprintln!("(the board did not switch: no fast baud to measure)");
            break;
        }
        eprintln!("{}", summary("pin 13 write + state query round trip", pin13_round_trips(&mut session, 50)));
        let khz = i2c_setup(&mut session, &targets);
        eprintln!("I2C bus at {khz} kHz, {} device read(s)", targets.len());
        for (t, trips) in targets.iter().zip(polled_round_trips(&mut session, &targets, 50)) {
            let label = format!("host-polled read 0x{:02X}/0x{:02X} ({} B) round trip", t.address, t.register, t.length);
            assert!(!trips.is_empty(), "0x{:02X} never answered: check the wiring", t.address);
            eprintln!("{}", summary(&label, trips));
        }
        if !features.streams() {
            eprintln!("(stock firmware: no streams)");
            continue;
        }
        let (gaps, analog, short) = streamed(&mut session, &targets, interval_ms, window);
        let seconds = window.as_secs_f64();
        for (t, gaps) in targets.iter().zip(gaps) {
            let rate = gaps.len() as f64 / seconds;
            let label = format!(
                "stream 0x{:02X}/0x{:02X} every {interval_ms} ms: {rate:.1} samples/s, gap",
                t.address, t.register
            );
            eprintln!("{}", summary(&label, gaps));
            assert!(rate > 0.0, "0x{:02X} streamed nothing", t.address);
        }
        eprintln!("A0 alongside: {:.1} reports/s; short I2C replies: {short}", analog as f64 / seconds);
    }
}
