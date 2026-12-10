// The bootloader baud the last successful flash of each device ran at, kept on
// this device. A clone Nano's bridge chip does not say which bootloader it
// carries (old 57600 or new 115200), so a first flash may start at the wrong
// baud and spend a round of sync attempts finding the right one; the next
// flash of that device starts where the last one ended. The desktop keeps the
// same memory in its app data dir (`src-tauri/src/flasher/baud_memory.rs`).
//
// Web Serial names a device by its USB ids only (no serial number), so two
// identical clones share an entry: a wrong entry costs what a wrong guess
// costs, and is put right by the flash that falls back.

import type { WebSerialPortInfo } from "./serial-port";

const KEY = "microflow-bootloader-bauds";

function storage(): Storage | null {
  try {
    return (globalThis as { localStorage?: Storage }).localStorage ?? null;
  } catch {
    // A SecurityError where site data is blocked.
    return null;
  }
}

/** The key a device is remembered by, or `null` for one without USB ids. */
export function deviceKey(info: WebSerialPortInfo): string | null {
  const { usbVendorId: vid, usbProductId: pid } = info;
  if (vid === undefined || pid === undefined) return null;
  const hex = (id: number) => id.toString(16).padStart(4, "0");
  return `${hex(vid)}:${hex(pid)}`;
}

function readAll(): Record<string, number> {
  try {
    const parsed = JSON.parse(storage()?.getItem(KEY) ?? "{}") as unknown;
    return parsed && typeof parsed === "object" ? (parsed as Record<string, number>) : {};
  } catch {
    return {};
  }
}

/** The baud the device's bootloader last answered at, if remembered. */
export function rememberedBaud(info: WebSerialPortInfo): number | undefined {
  const key = deviceKey(info);
  if (key === null) return undefined;
  const baud = readAll()[key];
  return typeof baud === "number" && Number.isInteger(baud) && baud > 0 ? baud : undefined;
}

/** The device's bootloader answered at `baud`. */
export function rememberBaud(info: WebSerialPortInfo, baud: number): void {
  const key = deviceKey(info);
  if (key === null) return;
  const all = readAll();
  if (all[key] === baud) return;
  all[key] = baud;
  try {
    storage()?.setItem(KEY, JSON.stringify(all));
  } catch {
    // Not remembered: the next flash guesses again.
  }
}
