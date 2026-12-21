# ADR-0061 — Timers and analog samples arrive on time

- **Status:** proposed (2026-12-12)
- **Date:** 2026-12-12
- **Deciders:** sander
- **Extends:** [ADR-0045](0045-core-time-is-the-engine-clock.md)
- **Amends:** [ADR-0057](0057-each-i2c-device-is-polled-at-its-own-rate.md) (D3)

> **Decision:** a wakeup carries the moment it is due on the engine clock, and
> the desktop host fires it at that moment from a timer thread of its own that
> waits in stages. The board's sampling interval is set from the number of
> analog inputs, so that together they use about a tenth of a 57600-baud link.

## Context

A flow driven by a timer or by an analog input was late in two places that a
sketch on the board is not.

- **Timers.** A 60 Hz oscillator's ticks reached the runtime a median 2.1 ms
  after they were due (p99 5.1 ms). Three things added up: the delay was
  rounded up to a whole millisecond, it was counted from when the timer was
  armed and not from the turn's `now`, and the thread that slept for it was
  woken late. macOS ends a 16 ms sleep a median 1.2 ms after its deadline
  (p99 3.7 ms), whatever the thread's QoS class.
- **Analog inputs.** `StandardFirmata` reports an analog pin every 19 ms, so a
  value was up to 19 ms old when it left the board, and 9.5 ms on average.
  ADR-0057 took the sampling interval away from the I2C devices and left it
  at the firmware's default.

On a session the actor reads itself (every port on Windows), a timer also
waited behind the idle serial read: up to 10 ms.

## Decision

**D1 — A wakeup carries its due time.** `Wakeup { …, delay_ms, due_ms }`:
`due_ms` is the moment on the engine clock, to the fraction of a millisecond.
A periodic timer's is its tick (`periodic_due_ms`); a one-shot's is the turn's
`now` plus its delay. `delay_ms` stays the wait to it, rounded up, for a host
whose timers take whole milliseconds (`setTimeout`).

**D2 — The desktop has a timer thread.** `runtime/timers.rs` holds the armed
timers in a heap and posts each one's `ActorMsg` to the actor's queue at its
deadline, `start + due_ms`. A fired timer is still a message in the queue, in
arrival order among the serial bytes, so a fast timer cannot starve the reads.
No Tokio task is spawned per wakeup.

**D3 — The wait is taken in stages.** The thread waits three quarters of the
time left, looks at the clock, and waits again, down to the last 200 µs. Each
stage's lateness is spent inside the time that was left. Five wake-ups per
timer instead of one.

**D4 — Every message is a turn on the current clock.** The actor reads the
clock once per message, before handling it. A flow update arms its timers from
now, like a wake does.

**D5 — The actor's own serial read waits 1 ms.** `POLLED_READ_TIMEOUT_MS`. It
bounds how long a message waits behind the idle read of a port the actor reads
itself. The reader thread's 10 ms is unchanged.

**D6 — The analog inputs set the sampling interval.**
`reconcile::analog_sampling_interval_ms`: 5 ms per analog input, up to the
firmware's 19 ms, and 19 ms with none. The plan writes it in the arm phase,
ahead of the analog enables, and only when the board holds another
(`AppliedBus::sampling_interval_ms`). A board that re-announces is planned
from the firmware default again. No I2C device moves it (ADR-0057 D2 and
ADR-0060 keep each device on its own clock).

## Measurements

Nano clone (CH340), Microflow `StandardFirmata` 2.6, 57600 baud, macOS.

| | Before | After |
| --- | --- | --- |
| 60 Hz oscillator, tick lateness median / p99 / max | 2.08 / 5.06 / 5.59 ms | 0.035 / 0.37 / 0.74 ms |
| The same, port read by the actor | 6.99 / 10.80 / 11.12 ms, 46.5 ticks/s | 0.60 / 1.56 / 2.70 ms, 62.5 ticks/s |
| 16 ms timer to the actor's queue, staged against whole wait | 1.64 / 5.35 ms (median / p99) | 0.15 / 2.42 ms |
| One analog input: reports per second | 52.5 | 200 |
| One analog input: oldest a value can be | 19 ms | 5 ms |
| Pin-state round trip with one analog input, median / p99 | 4.73 / 7.67 ms | 5.54 / 7.82 ms |

The staged-wait row is `lab_timer_lateness`, both ways turn about on a machine
under load. The rest are `a_quiet_boards_timers_keep_their_cadence`
(`MICROFLOW_HW_POLLED=1` for the second row) and
`lab_analog_ceiling_and_latency_under_it`.

## Consequences

- A moving analog input sends up to 200 Sensor events a second where it sent
  52. The webview still gets at most one message per frame
  ([the IPC batch](../perf/06-desktop-ipc-batch.md)). A node that publishes
  per event (MQTT, Figma) publishes that much more often.
- One analog input costs a query sent alongside 0.8 ms of round trip. Two
  inputs at 10 ms cost 0.2 ms.
- The browser host arms `delay_ms` with `setTimeout`; its timers are as late
  as the browser makes them.
- Windows wakes a waiting thread on its 15.6 ms clock tick unless the process
  asks for a finer one. D2, D3 and D5 are not measured there.

## Alternatives rejected

- **A raised thread QoS class** for the timer thread: measured, no change.
- **Sampling at 2 ms or 1 ms:** one pin's reports reach the host in clumps up
  to 22 ms apart, later than at 19 ms.
- **5 ms whatever the number of inputs:** four pins at 5 ms add 3.7 ms to the
  median round trip, and eight saturate the link.
- **Timers in the actor's own loop**, with a timed receive: no thread hop, but
  the queue is Tokio's, which has none, and with the hop a tick is a median
  35 µs late.
