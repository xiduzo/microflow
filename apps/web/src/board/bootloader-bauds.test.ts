import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { deviceKey, rememberBaud, rememberedBaud } from "./bootloader-bauds";

// bun has no `localStorage`: give this file one, and take it away again.
const scope = globalThis as { localStorage?: Storage };
const hadStorage = "localStorage" in scope;
const items = new Map<string, string>();
beforeAll(() => {
  if (hadStorage) return;
  scope.localStorage = {
    getItem: (key: string) => items.get(key) ?? null,
    setItem: (key: string, value: string) => void items.set(key, value),
    removeItem: (key: string) => void items.delete(key),
    clear: () => items.clear(),
    key: () => null,
    length: 0,
  };
});
afterAll(() => {
  if (!hadStorage) delete scope.localStorage;
});

const ch340 = { usbVendorId: 0x1a86, usbProductId: 0x7523 };

describe("the bootloader baud this device remembers", () => {
  test("is keyed by the port's USB ids", () => {
    expect(deviceKey(ch340)).toBe("1a86:7523");
    expect(deviceKey({})).toBeNull();
  });

  test("is the one the last flash of that device ended at", () => {
    expect(rememberedBaud(ch340)).toBeUndefined();
    rememberBaud(ch340, 115_200);
    expect(rememberedBaud(ch340)).toBe(115_200);
    rememberBaud(ch340, 57_600);
    expect(rememberedBaud(ch340)).toBe(57_600);
    expect(rememberedBaud({ usbVendorId: 0x2341, usbProductId: 0x0043 })).toBeUndefined();
  });

  test("a port without USB ids is never remembered", () => {
    rememberBaud({}, 115_200);
    expect(rememberedBaud({})).toBeUndefined();
  });
});
