# ADR-0059 — The Function node's JS engine is its own wasm module

- **Status:** accepted (2026-12-09)
- **Date:** 2026-12-09
- **Deciders:** sander
- **Extends:** [ADR-0006](0006-rehost-runtime-on-core.md), [ADR-0017](0017-wasm-fault-seam.md)

> **Decision:** the browser's flow runtime wasm (`microflow-runtime-wasm`) has
> no JS engine. boa, the checker in front of it and the Function node's
> `Script` are a wasm module of their own, `microflow-js-wasm`, which the
> browser loads only for a flow with a Function node (or when the code editor
> opens) and installs into the runtime. The Function node reaches its engine
> through one seam in core, `FunctionScript`; the desktop runs the same
> `Script` in process.

## Context

boa is most of the runtime wasm: of the 3.93 MB (1.34 MB gzip) module, the
runtime without it is 0.85 MB (0.33 MB gzip). Only a flow with a Function node
uses it, yet every browser session that connected a board or ran a flow
fetched and compiled all of it.

A runtime turn is synchronous (ADR-0006), and so is a Function node's call
into its engine. A wasm module cannot wait for another to load in the middle of
a turn, so the engine must be there before the runtime builds a Function node.

## Decision

**One seam in core.** `function_code` (`crates/microflow-core/src/function_code/`,
feature `runtime`) holds the `FunctionScript` trait — `problem`,
`set_variable`, `run` — and `FunctionCodeProblem`. The node
(`nodes/function/runtime.rs`) holds its code as a `FunctionScript` and knows
nothing of boa. `function_code/engine.rs` (feature `js`) is boa: `Script`, the
checker (`police`), the template, the engine limits, and `check_function_code`.
It sits outside `nodes/` because two crates reach it: the runtime through the
node, and `microflow-js-wasm` directly.

**Where a script comes from.** `make_script` asks, in order: an engine the host
installed on this thread (`install_function_engine`), then boa in process (with
`js`). With neither, the node keeps its code and slot values, says on its
badge that the engine is still loading (a warning), and makes its script at
its next message.

**The browser.** `microflow-runtime-wasm` is built with `runtime` and `cloud`,
not `js`. It exports `installFunctionEngine(engine)`: `engine.script(code)`
returns a `FunctionScript` of `microflow-js-wasm`, which is core's own
`Script`. Values cross as core's `function_code::wire` bytes — a tagged
encoding that keeps every number's bits (`NaN`, `±Infinity`, `-0`) and every
character; the problem crosses as its JSON. A call that throws across the
boundary is caught and becomes the call's error, never a trap of the runtime.
A script is freed when its node is dropped.

**Loading.** `WasmFlowUpdateSender` awaits `ensureFunctionEngine()` before it
hands on a sync that has a Function node: the runtime keeps running the flow it
has meanwhile, and nothing is dropped. A load that fails fails the send, for
the dispatcher to retry. The Function node shows `Loading JavaScript…` while
the engine loads. A flow page with a Function node prefetches and installs the
engine at idle (`prefetchFunctionEngine`), so the wait is normally over before
a sync needs it. The editor's code check (`checkFunctionCode`) loads only the
engine module.

**The desktop** builds core with `js` and installs nothing: boa in process,
unchanged.

## Consequences

- A browser flow without a Function node downloads and compiles 0.85 MB
  (0.33 MB gzip) of runtime wasm instead of 3.93 MB (1.34 MB gzip).
- A flow with one downloads the engine module as well: 3.27 MB (1.09 MB gzip).
- Both paths run the same `Script`. Core's Function sim tests run each scenario
  twice — in process, and through an installed engine that crosses the wire as
  the browser does — and `function-engine.wasm.test.ts` runs them on the
  compiled modules.
- A trigger in the browser pays two boundary crossings and the wire encoding of
  its input and result.
- A fourth wasm module to build: `bun run build:wasm:js` (part of
  `build:wasm`), and in `apps/web/Dockerfile`.
