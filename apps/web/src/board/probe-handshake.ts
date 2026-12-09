// The Firmata probe handshake, as the browser drives it.
//
// The policy — one reset, listen for the boot announcement up to a deadline,
// leave the bootloader alone, end the capability read on its answer — is
// `microflow_core::firmata::probe`, the machine the desktop runs natively. It
// reaches the browser compiled into `microflow-firmata-wasm` (`ProbeHandshake`),
// so the baud order, the reset pulse and every deadline exist once, in core.
// `board-link.ts` performs the actions it returns.
//
// One thing differs per host and is told to the machine, not decided here: Web
// Serial cannot change the baud of an open port. The browser's machine is built
// for a host that reopens the port, which resets the board again, so its second
// baud gets a whole boot deadline; the desktop switches in place and its second
// baud is asked at once.

import type { ProbeAction } from "@/lib/bindings/ProbeAction";

export type { ProbeAction };

/** One probe of one port: the core machine, behind what the link needs of it. */
export interface Handshake {
  /** The baud to open the port at. */
  readonly firstBaud: number;
  /** One step: what to do next, given the clock and what the detection codec
   *  has decoded since the port was (re)opened. */
  advance(nowMs: number, observed: HandshakeObservation): ProbeAction;
}

/** What the driver can see of the decoded session, sampled per step. */
export interface HandshakeObservation {
  /** A firmware report has been decoded. */
  firmware: boolean;
  /** The analog-mapping response — the handshake's last answer — has been decoded. */
  analogMapping: boolean;
}

/** The compiled machine's surface (`ProbeHandshake` in `microflow-firmata-wasm`). */
export interface CompiledHandshake {
  advance(nowMs: number, firmwareSeen: boolean, analogMappingSeen: boolean): string;
}

/** Wrap a compiled `ProbeHandshake` as the link's `Handshake`. */
export function coreHandshake(machine: CompiledHandshake, firstBaud: number): Handshake {
  return {
    firstBaud,
    advance: (nowMs, observed) =>
      JSON.parse(machine.advance(nowMs, observed.firmware, observed.analogMapping)) as ProbeAction,
  };
}
