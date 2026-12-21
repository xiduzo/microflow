# Board connect, flash and bus timings

How long each step between "a board is plugged in" and "its pins answer" takes,
which waits the code holds, and the measurement each one rests on. Measured on
an Arduino Nano clone (ATmega328P, CH340 bridge, old 57600-baud bootloader,
StandardFirmata 2.5) on macOS. The lab tests that produce every number here are
the `lab_*` tests in `apps/web/src-tauri/src/hardware/hardware_smoke.rs` and
`apps/web/src-tauri/src/runtime/hardware_smoke.rs`:

```bash
cd apps/web/src-tauri
MICROFLOW_HW_PORT=/dev/cu.usbserial-XXX cargo test --lib lab_ -- --ignored --nocapture --test-threads=1
```

## The floor: a reset costs 3.6 s

| Fact | Measured |
| --- | --- |
| Opening the port resets the board (DTR asserts on open) | announcement 3.585 s after `open()`, 10/10 |
| Closing and reopening resets it again | 3.589 s, 10/10 |
| DTR edge → boot announcement, pulse of 250, 50 or 5 ms | 3.6 s, 10/10 each |
| of which the bootloader's window | ≈ 1.5 s |
| of which StandardFirmata's version blink | ≈ 2.1 s |
| Firmware query → answer, on a board that is up | 10 ms |
| Capability + analog-mapping queries → both answers | 47 ms |
| Bytes read while the board boots, at the wrong baud | 0 |
| Baud switched in place (no reopen, no reset) → firmware answer | 10 ms after boot; 80–90 ms cold |
| A query written into the bootloader's window | restarts the window: announcement 0.5 s later |

Nothing a host does makes a reset board answer sooner than 3.6 s. A connect is
that floor plus what the host adds.

### The bundled firmware no longer blinks

The 2.1 s above is `Firmata.begin()`'s version blink on the LED. The firmware
the app flashes (`crates/microflow-core/src/flasher/firmware/*.hex`, built by
`scripts/build-firmata.sh`) calls `Firmata.disableBlinkVersion()` and reports
firmware version 2.6 (`BUNDLED_FIRMWARE_VERSION`). The expected floor on the
measured Nano is the bootloader window alone, ≈ 1.5 s. Not yet measured on
hardware: every number in this document is from the 2.5 image, and the probe
constants below still carry the 2.5 margins. Upstream `StandardFirmata` and any
board that keeps a 2.5 image still blink, so the constants must keep fitting a
3.6 s boot.

A board that reports `StandardFirmata.ino` below 2.6 connects, is then
disconnected, and gets an offer to update (`ProbeOutdated` in
`microflow_core::bringup`; the prompt is `apps/web/src/board/flash-offer.ts`).
A no probes again and connects with the old firmware; reconnects never ask.

## The probe

One machine, `microflow_core::firmata::probe`, sans-IO, decides the handshake
for both hosts. The desktop drives it natively (`hardware/firmata.rs`), the
browser through `ProbeHandshake` in `microflow-firmata-wasm`
(`apps/web/src/board/board-link.ts`). Each host opens the port **once**.

1. Pulse DTR/RTS low for `RESET_PULSE_MS`, raise them, send one firmware query.
   A board that ignored the pulse answers that query in 10 ms.
2. Listen. The boot announcement is the answer; nothing more is written for
   `BOOT_QUIET_MS`, because a write into the bootloader delays the boot.
3. After the quiet time, ask again every `BOOT_REQUERY_MS` until `BOOT_TIMEOUT_MS`.
4. On a firmware report, send the capability and analog-mapping queries and end
   on the analog-mapping reply. It is the last answer the board owes, so every
   earlier answer has been read: no firmware report reaches the flow runtime
   later, where it would read as a board reset.
5. No report: the next baud. The desktop switches baud in place and asks at
   once (`ANSWER_TIMEOUT_MS`); the browser must reopen the port, which resets
   the board, so its second baud gets a whole boot deadline.

| Constant | Value | Measured | Why this margin |
| --- | --- | --- | --- |
| `BAUD_RATES` | 57600, 115200 | — | StandardFirmata's baud first |
| `RESET_PULSE_MS` | 50 ms | 5 ms resets the board | 10× the shortest pulse that worked; the reset RC is ≈ 1 ms |
| `BOOT_TIMEOUT_MS` | 6000 ms | 3.6 s | 1.67× the boot; a slow bootloader (8 s Leonardo windows aside) still fits |
| `BOOT_QUIET_MS` | 4000 ms | 3.6 s | longer than the boot, so a healthy board is never written to while it boots |
| `BOOT_REQUERY_MS` | 1000 ms | 10 ms answer | a board that boots late and announces nothing still answers within 1 s |
| `ANSWER_TIMEOUT_MS` | 1000 ms | ≤ 90 ms | 11× the slowest in-place answer |
| `CAPABILITY_TIMEOUT_MS` | 2000 ms | 47 ms | not fatal: a board that never sends its pin table connects without one |
| `REENUMERATION_WAIT_MS` | 2500 ms | not measured (no native-USB board on the bench) | the wait the hosts have always held for an AVR109 board |

| Connect, desktop | Time |
| --- | --- |
| `open()` | 5.5 ms |
| open → DTR edge | 60 ms |
| DTR edge → firmware report | 3.6 s |
| capability queries → pin table | 47 ms |
| **total, cold** | **3.7 s** (30 of 30 connects, one firmware report read each) |
| no Firmata at either baud | 7.4 s (0.06 + 6 + 1 + overhead) |
| browser, no Firmata at either baud | 12.1 s (two reopens × (0.05 + 6)) |

## After a flash

`microflow_core::flasher::post_flash_wait_ms` says how long a host waits before
it probes: nothing for a board behind a USB-serial bridge (STK500v1/v2 — the
port stays, and the probe itself waits for the fresh sketch's announcement),
`REENUMERATION_WAIT_MS` for a native-USB board (AVR109) or an unknown one. No
host sleeps before a flash: the drivers reset the board themselves.

Both hosts keep the bootloader baud each device last answered at and start
the next flash of that device there, so a clone whose bootloader is not at its
board's default baud pays the wrong guess once per device. The desktop keeps it
in `bootloader-bauds.json` in the app data dir (`flasher/baud_memory.rs`,
keyed by USB ids + serial number, or USB ids + port name without one); the
browser in `localStorage` (`board/bootloader-bauds.ts`, keyed by USB ids, the
only identity Web Serial gives). On the modelled clock the wrong guess on a
115200 Nano costs 3.85 s (a flash of 5.48 s becomes 1.63 s;
`flasher/tests.rs::the_baud_a_flash_ended_at_is_where_the_next_flash_of_that_device_starts`).

A running flash reports a phase (`syncing`, `writing`, `done`, `error`) and the
share of pages written, through core's `flasher::progress::ProgressReporter`:
at most one report per 100 ms, a new phase at once. The drivers do not read
the image back, so there is no verify phase.

The browser's flash reads (`readExact` in `web-serial.ts`) resolve when the
bytes are in; they do not poll.

## Port scan

The desktop scans ports every 100 ms while no board is connected and every
250 ms while one is (`hardware/mod.rs::poll_interval_ms`).

## A reset in mid-session

| Step | Time |
| --- | --- |
| reset edge → re-announcement seen by the runtime | 3.59 s |
| reset edge → outputs restored (LED back on) | 3.74 s |

On Microflow's firmware 2.7 (no version blink) the same two steps take 1.46 s
and 1.61 s, at 57600 and at 250000 baud alike: a board in a 250000-baud
session boots at that baud and the session confirms it
([ADR-0062](adr/0062-the-fast-baud-survives-a-reset.md)).

## The fast baud and the next connect

| Connect (firmware 2.7) | Time |
| --- | --- |
| board at 57600, switched to 250000 after the handshake | 1.59 s |
| after a session that sent the board back to 57600 | 1.58 s |
| after a session that just stopped (crash, pulled cable) | 2.08 s |

The last one is the board booting at its stored baud, waiting 0.5 s for a
confirmation nobody sends, and announcing again at 57600
(`lab_fast_baud_and_the_next_connect`).

## Analog input: the ceiling

StandardFirmata sends one 3-byte report per channel per sampling interval. A
57600-baud link carries 5.9 kB/s; the board saturates it at eight channels and
5 ms.

| Channels | Interval | A0 reports/s | Bytes/s | A0 inter-arrival median / p99 | Pin-state round trip median / p99 |
| --- | --- | --- | --- | --- | --- |
| 1 | 19 ms | 53 | 158 | 19.4 / 19.6 ms | 4.0 / 6.1 ms |
| 1 | 10 ms | 100 | 300 | 10.2 / 10.5 ms | 4.0 / 5.9 ms |
| 1 | 5 ms | 200 | 600 | 5.1 / 5.3 ms | 4.3 / 6.1 ms |
| 1 | 2 ms | 497 | 1491 | bursts / 22.4 ms | 9.2 / 11.9 ms |
| 1 | 1 ms | 998 | 2993 | bursts / 11.1 ms | 10.8 / 12.4 ms |
| 8 | 19 ms | 52 | 1255 | 19.4 / 19.6 ms | 4.0 / 9.7 ms |
| 8 | 10 ms | 100 | 2397 | 10.2 / 10.4 ms | 4.1 / 9.6 ms |
| 8 | 5 ms | 200 | 4804 | 6.5 / 7.7 ms | 7.9 / 11.8 ms |
| 8 | 2 ms | 245 | 5888 | 5.4 / 5.6 ms | 18.4 / 20.0 ms |
| 8 | 1 ms | 245 | 5889 | 5.4 / 5.6 ms | 18.4 / 20.0 ms |

Below 5 ms a single channel arrives in bursts (the CH340 hands bytes over in
packets) and the round trip of a command doubles; eight channels stop at 245
reports/s each whatever is asked.

The runtime sets the interval from the number of analog inputs, so that
together they send about 600 bytes/s
([ADR-0061](adr/0061-timers-and-analog-samples-arrive-on-time.md)):

| Analog inputs | Interval | Oldest a value can be | Pin-state round trip median / p99 (at 19 ms: 4.7 / 7.7 ms) |
| --- | --- | --- | --- |
| 1 | 5 ms | 5 ms | 5.5 / 7.8 ms |
| 2 | 10 ms | 10 ms | 5.0 / 8.4 ms |
| 3 | 15 ms | 15 ms | not measured |
| 4 and up, or none | 19 ms | 19 ms | 4.8 / 11.4 ms (four) |

Those round trips are measured with queries sent at varying gaps
(`pin_state_round_trips`): queries at a fixed gap meet the periodic reports at
the same few phases and read up to 2 ms off, either way.

## Digital input

A steady input sends nothing. A port report is 3 bytes and follows its cause
in 3 ms (median; p99 3.2 ms).

## I2C

On Microflow's firmware (2.6 and up) the board reads each device itself, on
that node's own interval, and the host sends nothing per read
([ADR-0060](adr/0060-i2c-streams-on-microflow-firmware.md)); the rest of this
section is the host-polled path every other Firmata uses.

The runtime reads each I2C device with a read-once request every `freq` ms
of its node ([ADR-0057](adr/0057-each-i2c-device-is-polled-at-its-own-rate.md)).
No I2C device moves the board's sampling interval, so the analog reports keep
the interval the analog inputs set, whatever the I2C devices do. A poll is 9 bytes to the board and a reply
of 7 bytes plus 2 per data byte from it; the two directions do not share
bandwidth.

| Three 6-byte reads (e.g. MPU6050) | Bytes/s from the board | Bytes/s to the board |
| --- | --- | --- |
| every 100 ms | 570 | 270 |
| every 20 ms | 2850 | 1350 |

These are computed from the frame sizes, not measured.

A read of an address nothing answers costs 64 bytes per poll (a 57-byte error
string and an empty reply). After `NO_ACK_LIMIT` (8) consecutive empty replies
the runtime asks for it once every `PROBE_INTERVAL_MS` (1 s), and goes back to
its interval on the first reply with data (`runtime/i2c_throttle.rs`). The
node's "not responding" badge appears with the first empty reply and clears
with the first full one.

## What a flow update writes

`runtime/reconcile.rs` diffs the board's bus state: an update writes only what
changed.

| Update | Bytes written |
| --- | --- |
| first apply (analog sensor, I2C device, LED) | 16 |
| an unrelated node added, or its settings changed | 0 |
| a second I2C device added | 0 (its first poll follows one interval later) |
| that device removed | 0 |

Each I2C poll then writes 9 bytes.
