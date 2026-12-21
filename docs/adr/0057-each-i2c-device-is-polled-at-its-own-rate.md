# ADR-0057 — Each I2C device is polled at its own rate

- **Status:** accepted (2026-12-09)
- **Date:** 2026-12-09
- **Deciders:** sander
- **Extends:** [ADR-0045](0045-core-time-is-the-engine-clock.md)
- **Amended by:** [ADR-0061](0061-timers-and-analog-samples-arrive-on-time.md) (D3: the analog inputs set the sampling interval; no I2C device does)

> **Decision:** the runtime reads an I2C device by sending a read-once
> `I2C_REQUEST` (mode `0b01`) every `freq` ms of that node, on an engine-clock
> timer the runtime owns. It does not arm Firmata continuous reads and it never
> writes `SAMPLING_INTERVAL`, so the board's sampling interval, which paces
> every analog report, stays at stock `StandardFirmata`'s 19 ms. Microflow
> ships stock `StandardFirmata`; nothing here needs a firmware change.

## Context

`StandardFirmata` has one `samplingInterval`. It paces two things: the analog
reports and the continuous I2C reads (mode `0b10`). A board cannot read one
device every 100 ms and report an analog pin every 19 ms.

When the I2C Device node streamed with continuous reads, the runtime set the
interval to the slowest rate any I2C node asked for, so that a fast node did
not read a slow sensor before its conversion. One I2C device at the default
100 ms took every analog input on the board from 53 to 10 reports a second.
Continuous reads have two more costs on stock firmware: at most 8 queries
(`MAX_QUERIES`), and `I2C_STOP_READING` removes the first query of an address,
or the last query left whatever its address, so changing one read meant
stopping and re-arming every read of its address in an exact count.

## Decision

**D1 — Polls, not streams.** `I2cDevice::board_wiring()` returns an
`I2cPoll { read, interval_ms }` when `autoread` is on. `reconcile::gather_wiring`
collects the polls by node id into the `DesiredBoard`; `plan_board` diffs them
against `AppliedBus::i2c_polls` into `i2c_polls_started` (new, or a changed
read or interval) and `i2c_polls_stopped`. A poll that did not change keeps
its timer and its cadence.

**D2 — One runtime timer per polling node.** The timer is the internal method
`_i2c_poll` on the node's id, handled by `FlowRuntime::wake` and never
dispatched to the node. It ticks with `periodic_delay_ms` from the time the
poll started, so a late wakeup does not push the later reads back. The first
read is one interval after the poll starts, after the node's
`device_init_writes`, the same as the generated sketch's `millis()` gate.

**D3 — The sampling interval is not a vote.** `BoardWiring` has no sampling
interval any more. No node writes it; the analog rate is the firmware's.

**D4 — The no-ACK throttle slows the poll.** After `NO_ACK_LIMIT` (8) short
replies in a row, the read is polled every `PROBE_INTERVAL_MS` (1 s); the first
full reply puts it back on its own interval (`runtime/i2c_throttle.rs`). Only
the unanswered read slows; a sibling on the same address keeps its rate.

**D5 — The board bytes stay where they were.** The bus config (`I2C_CONFIG`,
the MAX read-delay vote) is still the setup phase of the `BoardPlan`; polls
are timers, so the arm phase carries only the reporting enables.

## Consequences

- One I2C device no longer slows the analog inputs. The sim test
  `an_i2c_device_leaves_the_analog_rate_alone` holds A0 at 52 reports in a
  second next to a device read 10 times.
- Each poll costs 9 bytes host → board (the request) plus the reply board →
  host (7 bytes + 2 per data byte). The serial link is full duplex, so the
  requests do not take bandwidth from the reports. Three 6-byte reads every
  100 ms: 570 B/s from the board and 270 B/s to it, against 5.76 kB/s each way
  at 57600 baud.
- The read rate depends on the host's timers. A browser tab in the background
  has its timers throttled, so its polls slow down with its Interval and
  Oscillator nodes. A board-side stream did not.
- A poll is a little later than a stream would be: the request must reach the
  board first (about 1.6 ms at 57600 baud) before the board reads the device.
- There is no query limit: any number of devices can be polled.
- An edit of one device restarts only that device's timer; nothing is written
  to the board for it.

## Considered and rejected

- **The fastest rate any node needs as the sampling interval**, with continuous
  reads and the surplus I2C replies dropped on the host. The analog rate would
  stay up, but every device would stream at the fastest rate: three 6-byte reads
  at 19 ms are 3.0 kB/s, more than half the link, and nine tenths of it dropped.
- **A custom firmware** with per-query intervals. Microflow ships stock
  `StandardFirmata`.
