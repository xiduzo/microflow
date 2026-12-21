# ADR-0060 — I2C streams on Microflow's firmware

- **Status:** accepted (2026-12-09)
- **Date:** 2026-12-09
- **Deciders:** sander
- **Extends:** [ADR-0057](0057-each-i2c-device-is-polled-at-its-own-rate.md)
- **Amended by:** [ADR-0062](0062-the-fast-baud-survives-a-reset.md) (D5: the baud survives a reset, and the switch is the default)

> **Decision:** on a board that runs Microflow's `StandardFirmata.ino` (2.6 and
> later), the runtime arms one board-side continuous read per I2C read, each
> with its own interval, and sets the bus clock to 400 kHz when every device on
> the bus is a known fast-mode part. Every other Firmata keeps ADR-0057's host
> polls. The probe can switch the serial link to 250000 baud, but does not by
> default.

## Context

ADR-0057 made each device's rate its own by polling from the host. A poll
costs a host timer, a 9-byte request and the request's trip to the board, and
a browser tab in the background throttles the timers. Stock Firmata's
continuous reads avoid all three but share the one sampling interval with the
analog reports. Microflow already ships its own build of `StandardFirmata`
(node-pixel, no version blink), so the interval can move into the query.

The measured and computed budget is in
[`docs/proposals/firmata-i2c-speed.md`](../proposals/firmata-i2c-speed.md).

## Decision

**D1 — Feature detection by capability.** The firmware lists pin mode `0x76`
(`PIN_MODE_MICROFLOW_I2C`) on each I2C pin of its capability response; the
resolution byte is a feature bit set (`MicroflowFeatures`: `0x01` streams,
`0x02` bus clock, `0x04` baud switch). Stock firmata ignores the mode; the
runtime sees it through the pin seed both hosts already pass
(`FirmataClient::has_i2c_streams`). No name or version compare decides a
protocol path.

**D2 — The stream frame.** `I2C_REQUEST` continuous (`0b10`) with a register,
a length and a 14-bit interval in ms (argc 8 on the board). A frame with the
same address and register replaces the query in place. Stop is
`I2C_REQUEST` stop (`0b11`) with the register (argc 4), and removes exactly that
query. The board runs streams on their own `due` times every `loop()` pass; the
sampling interval paces only analog reports and legacy continuous reads.

**D3 — The runtime picks streams or polls per flow.** With streams available
and at most `I2C_STREAM_SLOTS` (12) distinct (address, register) reads, every
poll becomes a stream: the shortest interval and the longest length of the
nodes that share a read. Otherwise every read is a host poll (ADR-0057). A
throttled read (no ACK) is re-armed at `PROBE_INTERVAL_MS`; a board
re-announcement re-arms all streams.

**D4 — Bus clock.** `I2C_CONFIG` with 2 more bytes carries the clock in kHz
(10–1000). The runtime sends 400 when every I2C node's preset is in
`max_clock_khz`'s list, else 100, and only to firmware with the clock bit.

**D5 — Baud switch, opt-in.** After the handshake the probe can ask the board
(`MICROFLOW_BAUD` sysex `0x0C`) to move to 250000, switch the port in place,
and confirm within 1 s, or both ends go back to 57600. A host that reopens the
port to change baud (the browser) never asks. The desktop asks only with
`MICROFLOW_FAST_BAUD=1`: a board that resets mid-session comes back at 57600
and a host left at 250000 does not hear it.

## Consequences

- No host timers and no per-read bytes to the board: the read rate holds in a
  background browser tab, and a read reaches the host one request trip (about
  1.6 ms) sooner.
- The serial link is still the ceiling: at 57600 a 14-byte read is a 35-byte
  reply, so the link carries about 160 of them a second in total.
- Old images keep working: no `0x76` in the capability response means polls,
  and a 2.5 image is offered an update (`ProbeOutdated`).
- A board holds at most 12 queries; one more read falls the whole flow back to
  polls.

## Considered and rejected

- **Batching several devices into one reply, 7-bit packing, skip-unchanged,
  a larger Wire buffer:** smaller gains or none for IMUs; see the proposal.
