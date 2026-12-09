// The icon map (`ui/icon.tsx`) is closed: a name outside it renders the
// "unknown" badge. These tests hold it to every place an icon name comes from.

import { describe, expect, test } from "bun:test";
import { readFileSync } from "node:fs";
import path from "node:path";
import { ICONS, isIconName } from "@/ui/icon";
import { NODE_CATALOG } from "./catalog.generated";

const repoRoot = path.resolve(import.meta.dir, "../../../..");

/** Every `"icon": "<name>"` in a JSON text, at any depth. */
const iconsIn = (json: string): string[] =>
  [...json.matchAll(/"icon"\s*:\s*"([^"]+)"/g)].map((match) => match[1]!);

describe("icon map", () => {
  test("holds the icon of every node in the catalog", () => {
    const missing = Object.entries(NODE_CATALOG)
      .map(([type, entry]) => ({ type, icon: entry.defaults.icon }))
      .filter(({ icon }) => icon === undefined || !isIconName(icon));
    expect(missing).toEqual([]);
  });

  test("holds every collaborator icon the server accepts", () => {
    const source = readFileSync(path.join(repoRoot, "packages/api/src/routers/profile.ts"), "utf8");
    const list = source.match(/export const COLLAB_ICONS = \[([^\]]*)\]/)?.[1];
    const names = [...(list ?? "").matchAll(/"([^"]+)"/g)].map((match) => match[1]!);
    expect(names.length).toBeGreaterThan(0);
    expect(names.filter((name) => !isIconName(name))).toEqual([]);
  });

  test("holds every icon a stored flow document names", () => {
    const fixture = readFileSync(
      path.resolve(import.meta.dir, "../flows/fixtures/export-at-22ac4da.json"),
      "utf8",
    );
    const names = iconsIn(fixture);
    expect(names.length).toBeGreaterThan(0);
    expect(names.filter((name) => !isIconName(name))).toEqual([]);
  });

  test("answers a name that is not an icon, an inherited key included, with false", () => {
    expect(isIconName("NoSuchIcon")).toBe(false);
    expect(isIconName("constructor")).toBe(false);
    expect(Object.keys(ICONS).every(isIconName)).toBe(true);
  });
});
