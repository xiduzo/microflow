# ADR-0062 — The fast baud survives a reset

- **Status:** proposed (2026-12-12)
- **Date:** 2026-12-12
- **Deciders:** sander
- **Amends:** [ADR-0060](0060-i2c-streams-on-microflow-firmware.md) (D5)

> **Decision:** Microflow's firmware (2.7) keeps a confirmed baud in its
> EEPROM and boots at it. The desktop session confirms the baud to a board
> that announces itself, and sends the board back to 57600 when the session
> ends. The desktop therefore switches such a board to 250000 by default.

## Context

ADR-0060 D5 built the switch to 250000 baud and left it off. A board that
resets in the middle of a session (a brown-out, the reset button, a servo on
the 5 V rail) booted at 57600; the host stayed at 250000 and heard nothing it
could decode, so the runtime's reset recovery (`runtime/session.rs`), which
starts from the board's firmware announcement, never ran.

A host could find out on its own: garbled bytes, then a query at 57600. That
has two costs. The board's 57600 announcement, read at 250000, decodes to
bytes that include valid Firmata commands (`0xE0`, an analog report), so a
flow gets a reading the board never sent. And a host that goes to 57600 to
check a board that did not reset sends that board bytes it decodes the same
way. Keeping the two ends at one baud avoids both.

## Decision

**D1 — The board remembers a confirmed baud.** `MICROFLOW_BAUD` with the baud
the board already runs at is the confirmation (ADR-0060). On it, a baud other
than 57600 is written to the last three bytes of the EEPROM (magic, code,
code inverted), when it is not there already.

**D2 — A board boots at its stored baud, and waits to be confirmed.** `setup()`
starts the serial port at the stored baud and announces there. If no
confirmation arrives within `BAUD_RESUME_CONFIRM_MS` (500 ms) the board
forgets the baud, goes to 57600 and announces again. A host new to the board
(any Firmata host, the browser, a later desktop session) finds it at 57600,
half a second later than otherwise. A stream of 57600-baud bytes cannot be
taken for a confirmation: read at 250000, it never contains a complete sysex.

**D3 — A switch to 57600 ends it.** The board acknowledges, switches, forgets
the stored baud, and waits for no confirmation.

**D4 — Feature bit.** `MicroflowFeatures::BAUD_RESUME` (`0x08`), with the
others on the I2C pins' capability entry. Not on native-USB boards, whose baud
is not a wire speed.

**D5 — The session keeps the baud.** `BoardSession` (`runtime/host.rs`,
`KeptBaud`) on a port at the fast baud watches what it reads for the start
of a firmware report and answers it with the confirmation, before the runtime
sees the bytes and re-applies the flow. It does so whatever state the runtime
is in, halted included. On drop, after the safe state, it writes the switch to
57600.

**D6 — The probe's policy.** `probe::FastBaud`: `Never`,
`WhenItSurvivesAReset`, `Whenever`. The desktop runs `WhenItSurvivesAReset`.
`MICROFLOW_FAST_BAUD=0` is `Never`; `MICROFLOW_FAST_BAUD=1` is `Whenever`,
which also takes a 2.6 board. The browser cannot switch in place and stays at
the baud the board answered at.

## Measurements

Nano clone (CH340), firmware 2.7, macOS. `lab_wired_button_and_pot`,
`lab_reset_recovery_time`, `lab_fast_baud_and_the_next_connect`.

| | 57600 | 250000 |
| --- | --- | --- |
| Pin-state round trip, one analog input at 5 ms, median / p99 | 5.48 / 7.81 ms | 3.67 / 6.20 ms |
| Reset in a session → firmware re-announced (every reset: 10 at 57600, 32 at 250000) | 1.47 s | 1.46 s |
| Reset in a session → LED restored | 1.62 s | 1.61 s |

| Connect | Time |
| --- | --- |
| To a board at 57600, switched to 250000 | 1.59 s |
| The next one, after a session that sent the board back | 1.58 s |
| The next one, after a session that just stopped | 2.08 s |
| The one after that | 1.58 s |

## Consequences

- A board on 2.6 or older is offered the update (`BUNDLED_FIRMWARE_VERSION`
  is 2.7) and stays at 57600 until it has it.
- The first connect after a crash or a pulled cable takes 0.5 s longer.
- The EEPROM's last three bytes belong to the firmware. A session writes them
  when it starts and when it ends: two writes of up to three bytes, against
  100 000 rated cycles.
- A confirmation that is lost leaves the board at 57600 and the host at
  250000 until the port is opened again. Not seen in 32 resets.
- A bridge that cannot carry 250000 fails the switch at connect, and both
  ends go back (ADR-0060 D5); nothing is stored.

## Alternatives rejected

- **The host falls back on garbled input.** See Context: phantom readings on
  the host, and garbage on a board that had not reset.
- **A heartbeat from the host.** It finds a lost board in the time of one
  beat, but writes into the bootloader's window after every reset.
- **RAM that survives the reset** (`.noinit`) in place of the EEPROM: lost in
  a brown-out, the case the switch was held back for.
