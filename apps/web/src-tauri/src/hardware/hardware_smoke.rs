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
