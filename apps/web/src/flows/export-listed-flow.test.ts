import { describe, expect, test } from "bun:test";
import { FlowDocument, type FlowData } from "@microflow/collab";
import { flowDataOfEncoded, listedFlowData } from "./export-listed-flow";

const DATA: FlowData = {
  nodes: [{ id: "led", type: "Led", position: { x: 1, y: 2 }, data: { pin: 13 } }],
  edges: [],
};

function encoded(data: FlowData): string {
  const document = FlowDocument.createEmpty();
  document.setFlowData(data.nodes, data.edges);
  const bytes = document.encode();
  document.destroy();
  return btoa(String.fromCharCode(...bytes));
}

const never = () => Promise.reject(new Error("not this source"));

describe("listedFlowData", () => {
  test("a cloud flow is read from its document, configuration included", async () => {
    const asked: string[] = [];
    const data = await listedFlowData(
      { id: "f1", role: "editor" },
      {
        loadLocal: never,
        openCloud: async (id) => {
          asked.push(id);
          return { ydocBase64: encoded(DATA) };
        },
      },
    );
    expect(asked).toEqual(["f1"]);
    expect(data.nodes.map((n) => [n.id, n.type, n.data.pin])).toEqual([["led", "Led", 13]]);
  });

  test("the local flow is read from this device", async () => {
    const data = await listedFlowData(
      { id: "local", role: "local" },
      { loadLocal: async () => DATA, openCloud: never },
    );
    expect(data).toBe(DATA);
  });

  test("a flow with no document exports empty", () => {
    expect(flowDataOfEncoded(null)).toEqual({ nodes: [], edges: [] });
  });
});
