import { describe, expect, test } from "bun:test";
import {
  DEFAULT_NODE_HEIGHT,
  DEFAULT_NODE_WIDTH,
  schematicLayout,
} from "./flow-schematic-layout";

describe("schematicLayout", () => {
  test("an empty flow has no boxes or wires", () => {
    expect(schematicLayout([], [])).toEqual({
      viewBox: `0 0 ${DEFAULT_NODE_WIDTH} ${DEFAULT_NODE_HEIGHT}`,
      boxes: [],
      wires: [],
    });
  });

  test("a node without a stored size is drawn at the default size", () => {
    const { boxes } = schematicLayout([{ id: "a", position: { x: 5, y: 6 } }], []);
    expect(boxes).toEqual([
      { id: "a", x: 5, y: 6, width: DEFAULT_NODE_WIDTH, height: DEFAULT_NODE_HEIGHT },
    ]);
  });

  test("the view box frames every box with padding", () => {
    const { viewBox } = schematicLayout(
      [
        { id: "a", position: { x: 0, y: 0 }, width: 100, height: 100 },
        { id: "b", position: { x: 900, y: 0 }, width: 100, height: 100 },
      ],
      [],
    );
    // 1000 wide, padded by 8% of it on every side.
    expect(viewBox).toBe("-80 -80 1160 260");
  });

  test("a wire runs from the source's right edge to the target's left edge", () => {
    const { wires } = schematicLayout(
      [
        { id: "a", position: { x: 0, y: 0 }, width: 100, height: 50 },
        { id: "b", position: { x: 300, y: 100 }, width: 100, height: 50 },
      ],
      [{ source: "a", target: "b" }],
    );
    expect(wires).toHaveLength(1);
    expect(wires[0]!.d).toBe("M100 25C200 25 200 125 300 125");
  });

  test("an edge to a node that is not there is not drawn", () => {
    const { wires } = schematicLayout(
      [{ id: "a", position: { x: 0, y: 0 } }],
      [{ source: "a", target: "gone" }],
    );
    expect(wires).toEqual([]);
  });

  test("a full flow node draws the same as its outline", () => {
    const full = {
      id: "a",
      type: "Led",
      position: { x: 1, y: 2 },
      data: { pin: 13 },
      width: 200,
      height: 90,
    };
    expect(schematicLayout([full], []).boxes).toEqual([
      { id: "a", x: 1, y: 2, width: 200, height: 90 },
    ]);
  });
});
