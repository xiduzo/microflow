# Proposal: I2C as fast as analog and digital

Status: the recommended package is built (ADR-0060), and the fast baud is the
desktop's default on firmware 2.7 (ADR-0062). Nothing else in this
document is measured on hardware yet: every number is computed from frame
sizes, baud rates and bus timing, unless it says "measured". The hardware test
that measures them is at the end.

Target board: Arduino Nano (ATmega328P at 16 MHz, CH340 USB bridge), with one
to six MPU6050s on A4/A5.

## Where the time goes

| Cost | Value | Note |
| --- | --- | --- |
| Serial link, 57600 baud, 8N1 | 5760 B/s each way | full duplex |
| I2C reply frame | 7 B + 2 B per data byte | 7-bit sysex doubles the data |
| MPU6050 accel + temp + gyro (14 B) | 35 B reply, 6.1 ms on the wire | |
| MPU6050 accel only (6 B) | 19 B reply, 3.3 ms | |
| Host poll request | 9 B, 1.6 ms | host → board |
| 14-byte read on the I2C bus, 100 kHz | ≈ 1.8 ms | blocks `loop()` |
| 14-byte read on the I2C bus, 400 kHz | ≈ 0.5 ms | |
| Analog report | 3 B, every 19 ms per pin | sampling interval |
| Digital report | 3 B on change | |
| USB bridge + host scheduling | ≈ 1–3 ms | CH340 polls at 1 ms |
| Boot after a reset, stock 2.5 image | 3.6 s (measured) | 2.1 s is the version blink |
| Boot after a reset, 2.6 image | ≈ 1.5 s (expected) | bootloader window only |

Before this package, a host-polled 14-byte read took a host timer tick, then
1.6 ms request + 1.8 ms bus + 6.1 ms reply + 1–3 ms USB ≈ **11–13 ms** from
the tick to the value. A digital edge reaches the host in ≈ 1–3 ms, and an
analog value is at most 19 ms old. Stock continuous reads use the one sampling
interval, which also paces the analog reports (ADR-0057). The 32-byte Wire
buffer and Firmata's 64-byte sysex limit do not constrain a 14-byte read.

### Ceiling per device, 14-byte reads (6-byte in brackets)

The serial link from the board is the limit at 57600. These are totals for all
devices together, with one analog pin reporting (159 B/s) left over.

| Baud | 1 device | 3 devices | 6 devices |
| --- | --- | --- | --- |
| 57600 | 160 Hz (295) | 53 Hz (98) | 26 Hz (49) |
| 115200 | 325 Hz (600) | 108 Hz (200) | 54 Hz (100) |
| 250000 | 710 Hz → bus-bound | 237 Hz (430) | 118 Hz (215) |

The I2C bus is the second limit: six 14-byte reads take ≈ 11 ms per round at
100 kHz (≤ 90 Hz each) and ≈ 3 ms at 400 kHz. Only two MPU6050s fit on one bus
(addresses 0x68 and 0x69); six need a TCA9548A multiplexer.

## Candidates, ranked by gain against risk

| # | Change | Gain | Risk / compatibility | Upstreamable |
| --- | --- | --- | --- | --- |
| 1 | **Board-side per-device streams** (interval in the continuous-read frame) | No host timer, no request bytes; −1.6 ms and the timer jitter per read; works in a throttled background tab; analog stays at 19 ms | Low: new argc only; stock firmware never gets it (capability gate) | Yes: ConfigurableFirmata `I2CFirmata` and the protocol's `i2c.md` both lack it |
| 2 | **Boot blink off** | −2.1 s on every connect and reset | None for the protocol; old images get an update offer | Already a library call (`disableBlinkVersion`) |
| 3 | **400 kHz bus, opt-in per device** | Bus time per 14-byte read 1.8 → 0.5 ms; matters from 3 devices up | Low: only when every device is a known fast-mode preset; unknown parts keep 100 kHz | Yes: an `I2C_CONFIG` extension fits the spec's user-defined tail |
| 4 | **Fast baud, 250000** | 4.3× the link: 3 × 14-byte at 237 Hz, 6 at 118 Hz | Medium: the board has to come back from a reset at the session's baud (ADR-0062). The browser cannot switch at all (a reopen resets the board). | Unlikely: hosts expect a fixed 57600 |
| 5 | Wire timeout (`setWireTimeout`, 25 ms) | A stuck bus no longer hangs the board | None | Yes |
| 6 | 7-bit packing of I2C data (8 bytes in 7) | Reply 35 → 23 B (−34%) | Medium: a new reply sysex | Possible, low interest |
| 7 | Batching several devices into one reply | −6 B per device (−17%) | Medium: a new reply sysex | Unlikely |
| 8 | Skip unchanged replies | None for IMUs (noise changes every sample); helps slow sensors | Low | Possible |
| 9 | Larger Wire buffer | None for reads ≤ 32 B; costs RAM | Low | No need |

### UART error at 16 MHz (ATmega328P)

| Baud | Error | Bridges |
| --- | --- | --- |
| 57600 | +2.1% (U2X off, Arduino's choice) | all |
| 115200 | +2.1% | all |
| 230400 | −3.5% | unreliable |
| 250000 | 0% | CH340, FTDI, 16U2 (used by 3D-printer firmware) |
| 500000 | 0% | CH340, FTDI, 16U2 |
| 1000000 | 0% | CH340, FTDI; 16U2 marginal |

250000 is the fastest rate that every bridge carries with no error. 500000 and
1M would leave the loop as the limit, not the link. Native-USB boards
(Leonardo, Micro) ignore the baud; their firmware answers the switch with 0.

## The package

Built: **1 + 2 + 3 + 5**, and **4** on the desktop for a board that keeps
its baud across a reset (`MICROFLOW_FAST_BAUD=0` turns it off).

| Part | Firmware | Host (core, both hosts) | Old firmware |
| --- | --- | --- | --- |
| Feature flag | Pin mode `0x76` on I2C pins, resolution = feature bits | `MicroflowFeatures`, `FirmataClient::has_i2c_streams` | No `0x76`: host polls |
| Streams | Continuous read with argc 8 (register, length, interval); keyed upsert and keyed stop (argc 4); 12 queries; own `due` per stream | `runtime` arms streams when ≤ 12 distinct reads (`I2C_STREAM_SLOTS`), else polls; throttle re-arms at 1 s; re-announce re-arms | Unchanged ADR-0057 polls |
| Bus clock | `I2C_CONFIG` argc ≥ 4 carries kHz (10–1000) | `reconcile` votes 400 when every node's preset is fast (`max_clock_khz`), else 100 | Never sent |
| Blink | `disableBlinkVersion()`, version 2.6 | `BUNDLED_FIRMWARE_VERSION` (2, 6); `ProbeOutdated` offers an update | 2.5 is offered an update once |
| Baud switch | Sysex `0x0C`: ack at the old baud, switch, revert after 1 s unless confirmed | `probe` `RequestBaud`/`SwitchBaud`, confirm or revert; `probe::FastBaud` | Not advertised: stays at 57600 |
| Baud resume (2.7) | A confirmed baud is stored and booted at; given up after 0.5 s unconfirmed | Feature bit `0x08`; the desktop session confirms on a re-announce and switches back when it ends (`KeptBaud`) | 2.6 switches only with `MICROFLOW_FAST_BAUD=1` |

Expected result for MPU6050s at 57600 with the package (computed): one device
at 100 Hz with 14-byte reads (61% of the link); three at 50 Hz with 14-byte
reads (91%) or 100 Hz with 6-byte reads (99%); six at 25 Hz with 14-byte
reads. With the fast baud: six at 100 Hz with 14-byte reads (84%). Each
sample reaches the host ≈ 8 ms after the board reads it at 57600, ≈ 3 ms at
250000.

## A reset at the fast baud

A board that resets during a session (brownout, a servo on the 5 V rail) boots
at the baud the session confirmed, announces there, and the session confirms
it again ([ADR-0062](../adr/0062-the-fast-baud-survives-a-reset.md)). Measured:
ten of ten resets re-announced in 1.46 s, as at 57600. A confirm whose ack is
lost leaves the board at 57600 and the host at 250000 until the port is
opened again.

## Upstream

- `firmata/arduino` (StandardFirmata): last release 2.5.9; dormant.
- ConfigurableFirmata 3.x (`I2CFirmata`): active; 8 queries, the global
  sampling interval, no clock control.
- `firmata/protocol` `i2c.md`: continuous reads run at the sampling interval;
  `I2C_CONFIG` has a user-defined tail.

Verdict: the per-query interval (with keyed stop) and the bus clock are worth
proposing to `firmata/protocol` and ConfigurableFirmata: small, backward
compatible frames that fix a real coupling. The baud switch and the `0x76`
feature mode are Microflow-specific and stay in Microflow's build.

## Measuring it

Flash the 2.6 image, then from `apps/web`:

```bash
MICROFLOW_HW_PORT=/dev/cu.wchusbserial-XXX \
MICROFLOW_HW_I2C="0x68:0x3B:14,0x69:0x3B:14" \
MICROFLOW_HW_I2C_MS=10 \
bun run smoke:hardware -- lab_i2c_speed --nocapture
```

`lab_i2c_speed` (`apps/web/src-tauri/src/hardware/hardware_smoke.rs`) connects
at 57600 and then at the fast baud. For each it prints: connect time, the pin 13
write + state-query round trip (the digital path), the host-polled round trip
of every I2C read, and per stream the samples per second and the gap p50, p95
and max, with A0's reports per second alongside. It drives only pin 13 as an
output. Options: `MICROFLOW_HW_I2C_KHZ` (default 400), `MICROFLOW_HW_WINDOW_MS`
(default 3000). `lab_connect_phases_over_thirty_cold_connects` measures the boot
floor of the new image.
