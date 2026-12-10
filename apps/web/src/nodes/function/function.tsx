import { dataSchema, defaults, type Data, type Value } from "./function.schema";
import { templateVariables } from "./function.handles";
import { NodeHandles } from "../_base/node-handles";
import { NodeContainer, useNodeControls, useNodeData, type BaseNode } from "../_base/_base";
import { BracesIcon } from "lucide-react";
import { button } from "../_base/controls";
import { lazy, Suspense, useEffect, useMemo, useState } from "react";
import { useNodeValue } from "@/nodes/live/node-data";
import { IconWithValue } from "../_base/icon-with-value";
import { prefetchFunctionEngine, useFunctionEngineState } from "@/runtime/function-code";

const FunctionCodeEditor = lazy(() =>
  import("./function-code-editor").then((m) => ({ default: m.FunctionCodeEditor })),
);

export function Function(props: Props) {
  // A flow with a Function node is open: fetch its JS engine while the page is
  // idle, so the runtime does not wait on it (ADR-0059).
  useEffect(() => prefetchFunctionEngine(), []);
  return (
    <NodeContainer {...props}>
      <Value />
      <Settings />
      <NodeHandles />
    </NodeContainer>
  );
}

function Value() {
  const data = useNodeData<Data>();
  const value = useNodeValue<Value>("")
  const preview = data.code.split("\n")[0]?.trim().slice(0, 24) ?? "";
  const engine = useFunctionEngineState();

  if (engine === "loading") return <IconWithValue icon={BracesIcon} value="Loading JavaScript…" />;
  if (engine === "failed") return <IconWithValue icon={BracesIcon} value="JavaScript engine failed to load" />;
  return <IconWithValue icon={BracesIcon} value={JSON.stringify(value)} />;
}

function Settings() {
  const data = useNodeData<Data>();
  const [editorOpened, setEditorOpened] = useState(false);

  const dynamicVars = useMemo(() => {
    return templateVariables(data.code ?? "");
  }, [data.code]);

  const { render, setNodeData } = useNodeControls(
    {
      "edit code": button(() => setEditorOpened(true)),
    },
    [],
  );

  return (
    <>
      {render()}
      {editorOpened && (
        <Suspense>
          <FunctionCodeEditor
            code={data.code}
            dynamicVars={dynamicVars}
            onSave={(code) => {
              setNodeData({ ...data, code });
              setEditorOpened(false);
            }}
            onClose={() => setEditorOpened(false)}
          />
        </Suspense>
      )}
    </>
  );
}

type Props = BaseNode<Data>;
Function.defaultProps = { data: defaults };
