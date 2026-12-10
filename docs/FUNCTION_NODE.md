# Function Node

The Function node runs user JavaScript on each value that reaches its `trigger`
handle. The code runs in [boa](https://github.com/boa-dev/boa), a JS engine
written in Rust: in process in the desktop app, and in the browser as a
WebAssembly module of its own (`microflow-js-wasm`) that the flow runtime wasm
calls synchronously ([ADR-0059](adr/0059-the-function-nodes-js-engine-is-its-own-wasm-module.md)).
No value goes through a webview or an IPC round trip.

Code: `crates/microflow-core/src/nodes/function/` — `runtime.rs` is the node,
`codegen.rs` the translation for the Arduino sketch — and
`crates/microflow-core/src/function_code/`: `mod.rs` the seam to the engine
(`FunctionScript`, and the `wire` its values cross a module boundary as),
`engine.rs` the engine (boa, the checker, the template; feature `js`).

## Where the engine is

The desktop builds core with `js` and runs boa in process. The browser's runtime
wasm has no engine: a flow with a Function node loads `microflow-js-wasm` and
installs it (`installFunctionEngine`) before the runtime builds the node.
`WasmFlowUpdateSender` holds a sync with a Function node until the engine is in;
the node shows `Loading JavaScript…` meanwhile. A flow page with a Function node
loads the engine at idle, so the wait is normally over before a sync needs it.
A node built with no engine at all keeps its code and slot values, shows a
warning, and makes its script at its next message.

## Handles and values

- `trigger` (in): the value becomes `input` in the code.
- `{{name}}` (in): every `{{name}}` in the code outside a comment is a handle
  (the editor's `templateVariables` and core's `template::variables` share one
  rule). The slot reads as the last value that arrived on it, as if it were a
  `const` holding that value; an array or a colour is a fresh copy for each
  trigger. Until every slot has a value, a trigger runs nothing.
- `value` (out): what the code returns, when it differs from the value the node
  holds. A call that throws sends nothing, and the node keeps its value.

| `ComponentValue`   | `input` / a slot in JS          |
| ------------------ | ------------------------------- |
| `Number(f64)`      | number (`NaN`, `±Infinity` too) |
| `Bool`             | boolean                         |
| `String`           | string                          |
| `Array`            | array                           |
| `Rgba { r,g,b,a }` | object `{ r, g, b, a }`         |

The result becomes: a number → `Number`, a boolean → `Bool`, an object or array →
its JSON text, a string → `String` (or `Array` when it is a JSON array's text),
anything else → `Number(0)`.

## What every trigger sees

The code is the body of a strict mode `function(input) { … }`. Each trigger sees
nothing of the trigger before it: no global, no change to a built-in, no object.
`this` in the body is an empty object made for that one call; in a function
called on nothing it is `undefined`. It is never the global object.

Utilities in scope: `toNumber`, `toString`, `toBool`, `ensureRange`, `oneOf`,
`isValid` (see the docs site page for their contracts).

Limits, per call:

- Loops: 10,000 iterations per call frame, counted over every loop in the frame.
  A called function has its own count. A `toJSON` on the result has its own count.
- Recursion: 512 nested calls.
- Promises: a `then` callback never runs. The call ends when the code returns.

## Allowed or refused

The node keeps one JS engine for all its triggers, so it runs only code that
cannot change what that engine had before the call. When the node is built, the
checker (`police` in `function_code/engine.rs`) reads the parsed code. Code it allows is
compiled once, as a function of its slot values, and each trigger passes `input`
and the slots as arguments. Code it refuses never runs: the node reports the
reason on its badge (`report_diagnostic`, level error) and sends nothing.

The reason is a `FunctionCodeProblem`: a plain-language message that names the
construct and what to use instead, with a 1-based line/column range in the code.
`check_function_code(code)` (core, `microflow_core::function_code`) gives it; the
engine wasm exports it as `checkFunctionCode` (the editor loads only that
module), and the editor shows it as a
Monaco marker while typing (debounced, read-only). Syntax errors come back the
same way.

The engine is replaced after 1024 calls, after a call boa stopped (loop or
recursion limit), and if its global object ever differs from how it was made.

`cargo bench -p microflow-core --features runtime,js -- function` measures a
trigger: `function/trigger` (`return input * 2;`) about 2.5 µs,
`function/trigger_modern` (a class, destructuring, a date) and
`function/trigger_map` (a `Map` and a `Set`) about 6–7 µs.

### What the checker allows

It allows code that keeps one rule: **no object that existed before the call is
ever a value.** Every way to change a built-in needs that built-in as a value, so
allowed code cannot change one. Anything the checker does not know is refused.

- `var`, `let`, `const`, functions, arrow functions, `if`, `switch`, every loop
  except `for await`, `try`/`catch`/`finally`, `throw`, labels.
- Object and array literals, spread, template literals, regular expression
  literals, `typeof`, `delete` of a property, every operator.
- Destructuring in declarations, parameters, `catch`, `for…of`/`for…in` and
  assignments: object and array patterns, defaults, rest, nesting. Each property a
  pattern takes counts as a read (see below).
- Optional chaining: `a?.b`, `a?.[i]`, `a?.b()`, `a?.()`. Each link follows the
  rule of the same link without `?`.
- `this` anywhere: the code is strict, so it is the call's empty object, what a
  function is called on, or `undefined`.
- Classes the code declares: constructors, methods, getters, setters, public and
  private fields, static fields, static blocks, `#x in o`, `extends` of a class
  or function of the code, `super(…)`, `super.x`, `super.m()`. A class and its
  prototype are made again on every trigger, so static fields start fresh.
  `super.x` is read or called only, never a target of `=`, `+=`, `||=`, `++`,
  `delete`, a pattern or a `for…in/of`: boa 0.20 evaluates those forms to the
  home object, a built-in prototype, instead of the value.
- `new` of a class or function the code made, and of `Error`, `TypeError`,
  `RangeError`, `Array`, `Date`, `Map`, `Set`.
- Maps and sets: `get`, `set`, `has`, `add`, `delete`, `clear`, `size`,
  `forEach`, `keys`, `values`, `entries`, spread and `for…of`.
- Dates: `new Date(…)`, `Date.now()`, `Date.UTC()`, `Date.parse()`, and the
  `get…`, `set…`, `toString`, `toDateString`, `toTimeString`, `toUTCString`,
  `toISOString` and `toJSON` methods of a date. boa does not implement
  `toLocaleString`, `toLocaleDateString` or `toLocaleTimeString` for dates:
  they throw.
- Calls of the utilities, `isNaN`, `isFinite`, `parseInt`, `parseFloat`,
  `Number`, `String`, `Boolean`; `Math.*`; `JSON.stringify`/`parse`;
  `Object.keys`/`values`/`entries`/`assign`/`fromEntries`; `Array.isArray`/`from`/`of`;
  `Number.isInteger` and its siblings; `String.fromCharCode`/`fromCodePoint`.
- Methods of arrays, strings, numbers and regular expressions that change only
  `this` and return no built-in (`map`, `filter`, `reduce`, `push`, `sort`,
  `split`, `replace`, `toFixed`, `test`, …: `METHODS` in `runtime.rs`).

Reads:

- `value.name` is allowed when no built-in prototype a value can have holds an
  object or an accessor under `name` (`PRIMITIVE_GETTERS` lists the accessors
  that give a primitive: `size`). So `constructor`, `__proto__` and built-in
  method names are refused as reads, and allowed only as method calls from the
  lists above. `Namespace.name` is refused also for names a namespace holds an
  object under (`Math.max` without a call).
- `value[key]` is allowed when `key` is a number by its syntax: a numeric literal
  or arithmetic, or a name only ever assigned numbers. A parameter is untyped,
  except a parameter of an arrow function held by a `const` and only ever called
  by that name, without spread: its value is what each call passes.

### What the checker refuses

| Construct | Message points to |
| --- | --- |
| Any global not listed above (`globalThis`, `Symbol`, `Reflect`, `WeakMap`, `Promise`, `Function`, `eval`, `console`, typed arrays, …) | a variable, `Map`/`Set`, a string key, a Delay node, a plain array, … |
| Assigning to an undeclared name, or declaring a name a global has (`const Math`) | declaring the name / another name |
| `extends` of a built-in (`extends Array`, `extends Map`) | — |
| A user method named like a built-in's own method (`apply`, `call`, `bind`, `constructor`, …) used as `obj.apply()` | renaming it |
| `value[key]` with a key that may be text | `obj.name`, a number index, or a `Map` |
| `Object.freeze`, `defineProperty`, `create`, `getPrototypeOf`, … | a plain assignment, a class or a plain object |
| Tagged templates, generators, `async`/`await`, `with`, `import()`, `new.target` | a plain call, an array, a Delay node |
| Assigning to a `{{var}}` | copying it: `let k = {{k}};` |
| A `{{var}}` in text, a regular expression, a property name or a name | joining it: `'k is ' + {{k}}` |
| `{ {{k}} }` | `{ k: {{k}} }` |
| Code that closes its function early | — |

### Coverage

`documented_and_idiomatic_scripts_run` in `runtime.rs` holds every Function
script the project ships or documents (the node's default code, the flow
fixtures, the docs site examples) and a set of scripts in common modern style
(destructuring, optional chains, classes, dates, `this`, sets). All of them run:
28 of 28 documented scripts and 17 of 17 idioms.

### How the safety is tested

- `policed_code_leaves_every_built_in_as_it_was`: runs every allowed example in
  one engine, then compares every built-in (properties, attributes, prototype,
  extensibility) with a snapshot taken before.
- `code_that_reaches_a_built_in_is_refused_with_a_reason`: adversarial scripts
  (prototype pollution through destructuring defaults and computed keys, class
  statics and `super`, `Date` patching, the `Function` constructor reached
  through `constructor`, Symbol keys, typed-parameter tricks, built-in bases)
  are refused with a message and a range inside the code, and never run.
- `a_refusal_says_what_and_where` pins messages and ranges, `{{var}}` slots and
  syntax errors included.
- Cross-trigger tests (`this_is_an_object_of_the_trigger_alone`,
  `a_class_is_made_anew_by_every_trigger`,
  `maps_sets_and_subclasses_are_made_anew_by_every_trigger`,
  `a_date_a_trigger_changes_is_not_the_next_triggers`,
  `what_destructuring_or_a_chain_reaches_is_not_the_next_triggers`) run on one
  trigger and check what the next trigger sees.
- `a_trigger_gives_what_a_new_engine_gives`: the kept engine gives what a new
  engine gives, for a slot in every position it may stand in.
- `nothing_the_engine_makes_hands_out_a_built_in_under_a_readable_name` and
  `the_date_methods_are_dates_alone` check the facts the read rules rest on.

## On the board

Exporting a flow as an Arduino sketch translates the code to C++ (`codegen.rs`).
The board runs a small subset of JavaScript; the docs site page lists it. Other
code gives a warning, and the node never runs on the board.
