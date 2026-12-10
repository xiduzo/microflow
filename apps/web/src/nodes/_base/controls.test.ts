import { describe, expect, test } from "bun:test";
import { button as levaButton, folder as levaFolder } from "leva";
import { button, folder } from "./controls";

describe("Leva-free schema helpers", () => {
  test("button builds what Leva's button builds", () => {
    const onClick = () => {};
    expect(button(onClick)).toEqual(levaButton(onClick));
    expect(button(onClick, { disabled: true })).toEqual(levaButton(onClick, { disabled: true }));
  });

  test("folder builds what Leva's folder builds", () => {
    const schema = { a: { value: 1 } };
    expect(folder(schema)).toEqual(levaFolder(schema));
    expect(folder(schema, { collapsed: true, order: 2 })).toEqual(
      levaFolder(schema, { collapsed: true, order: 2 }),
    );
  });
});
