# Host timing: when a timer fires, how old an analog value is

The two places where the desktop host decides *when* something reaches a flow.
The decisions are in
[ADR-0061](../adr/0061-timers-and-analog-samples-arrive-on-time.md); this is
what a change must keep.

## Timers: the due time, not the delay

A node asks for a wakeup; core resolves it to a `Wakeup` whose `due_ms` is the
moment on the engine clock (`crates/microflow-core/src/runtime/context.rs`).
The actor arms `start + due_ms` on its timer thread
(`apps/web/src-tauri/src/runtime/timers.rs`), which posts `ActorMsg::Wake` to
the actor's queue at that moment.

On a Nano, a 60 Hz oscillator's ticks reach the runtime a median 35 µs after
they are due (p99 0.37 ms).

**Invariants**
- The deadline comes from `due_ms`. Arming `now + delay_ms` adds the rounding
  of `delay_ms` (up to 1 ms) and the time the turn took.
- `Actor::handle` reads the clock before every message. A turn that arms
  timers on a stale `now` arms them in the past.
- The timer thread waits in stages (`stage_of`). One wait for the whole
  deadline is a median 1.2 ms late on macOS at 16 ms.
- A fired timer is a message in the actor's queue. Running a timer's turn on
  the timer thread would take it out of the queue's order, which is what keeps
  a fast timer from starving serial reads (see `Actor::run`).
- No message is sent while the timers' lock is held: the actor arms and
  cancels from inside a turn.

`lab_timer_lateness` (`runtime/timers.rs`) prints staged against whole waits.
`a_quiet_boards_timers_keep_their_cadence` (`runtime/hardware_smoke.rs`)
measures the whole path on a board; `MICROFLOW_HW_POLLED=1` makes the actor
read the port itself, as on Windows.

## The actor's own serial read

A session whose port gives no second handle is read by the actor between
messages. Its idle read waits `POLLED_READ_TIMEOUT_MS` (1 ms): that is how
long a timer or a command can wait behind it on a quiet board. The reader
thread's `READ_TIMEOUT_MS` (10 ms) only decides how soon the thread notices
its session ended.

## Analog inputs: the sampling interval

`reconcile::analog_sampling_interval_ms` gives the board's one sampling
interval: 5 ms per analog input, up to the firmware's 19 ms. `plan_board`
writes it in the arm phase, before the analog enables, when it differs from
`AppliedBus::sampling_interval_ms`.

**Invariants**
- The interval follows the analog inputs alone. An I2C device has its own
  clock (ADR-0057, ADR-0060).
- `AppliedBus::default()` is a board fresh from reset: 19 ms. A re-announce
  plans from it, so the interval is written again.
- The budget is about 600 bytes/s of analog reports at 57600 baud. A faster
  link has room for more; the function does not know the link's speed.

`lab_analog_ceiling_and_latency_under_it` prints the cost of each interval per
number of inputs (`MICROFLOW_HW_ANALOG_CHANNELS`, `MICROFLOW_HW_ANALOG_MS`).

## The link: 250000 baud where the board keeps it

The desktop probe switches a board to 250000 baud when the board comes back
from a reset at that baud
([ADR-0062](../adr/0062-the-fast-baud-survives-a-reset.md)). A query's round
trip alongside one analog input is 3.7 ms there against 5.5 ms at 57600.

**Invariants**
- The session answers a firmware announcement with the baud confirmation
  before the runtime sees the bytes (`Actor::keep_baud`). The board waits
  500 ms for it; the runtime's re-apply of the flow is not a confirmation.
- A session that ends writes the switch to 57600 last, after the safe state.
  Everything before it is read at the session's baud.
- Only a board with `MicroflowFeatures::BAUD_RESUME` is switched by default. A
  board without it boots at 57600, where a host at 250000 cannot hear it.

`lab_reset_recovery_time` resets the board in a session;
`lab_fast_baud_and_the_next_connect` prints what the next connect costs.
