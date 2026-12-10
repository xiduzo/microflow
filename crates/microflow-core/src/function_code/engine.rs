//! The Function node's JS engine: boa, with the checker ([`police`]) in front
//! of it. Gated behind the `js` feature (a full JS VM). The desktop runs it in
//! process; the browser loads it as a wasm module of its own
//! (`microflow-js-wasm`) once a flow has a Function node, and reaches it
//! through the [`FunctionScript`] seam (ADR-0059).
//!
//! A [`Script`] is one node's code, its `{{var}}` slot values, and a kept
//! engine. A `trigger` sees nothing of the trigger before it: no global, no
//! change to a built-in, no object. The script keeps one JS engine for all its
//! triggers, so it runs only code that cannot change what that engine had
//! before the call — code the checker allows. Other code is refused when the
//! script is made: it never runs, and the node reports why on its badge
//! ([`FunctionCodeProblem`]). The editor shows the same reason as the code is
//! typed ([`check_function_code`]).
//!
//! The code is compiled once, as strict mode code, into a function of its
//! `{{var}}` slots ([`template`]); a trigger passes `input` and the slot values
//! as arguments, and an empty object made for that call as `this`.
//!
//! A kept engine is replaced after [`ENGINE_CALLS`] calls, after a call boa
//! stopped (the loop or recursion limit), and when its global object is not as
//! it was ([`Engine::is_spent`]).

use super::{FunctionCodeProblem, FunctionScript};
use crate::runtime::ComponentValue;
use boa_engine::job::{FutureJob, JobQueue, NativeJob};
use boa_engine::object::builtins::JsArray;
use boa_engine::property::PropertyKey;
use boa_engine::{js_string, Context, JsError, JsNativeError, JsObject, JsString, JsValue, Source};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::OnceLock;

use police::Realm;
use template::Template;

/// Loop iterations one function call may run before boa throws.
const LOOP_ITERATION_LIMIT: u64 = 10_000;

/// Calls a kept engine serves before the node makes a new one. The code leaves
/// nothing behind that code can see; this bounds what the engine itself may
/// hold on to.
const ENGINE_CALLS: u32 = 1024;

/// Why a Function node would not run `code`, or `None` when it would.
#[must_use]
pub fn check_function_code(code: &str) -> Option<FunctionCodeProblem> {
    Template::new(code, realm()).factory().err().cloned()
}

/// One Function node's code, checked, with its `{{var}}` slot values and the
/// engine it runs in.
pub struct Script {
    variables: HashMap<String, ComponentValue>,
    /// The code, split at its slots and checked.
    template: Template,
    /// The engine the code runs in, made when first needed.
    engine: Option<Engine>,
}

impl Script {
    /// `code`, checked. Refused code is kept with its [`FunctionCodeProblem`]
    /// and never runs.
    #[must_use]
    pub fn new(code: &str) -> Self {
        Self { variables: HashMap::new(), template: Template::new(code, realm()), engine: None }
    }

    /// Give the `{{name}}` slot a value.
    fn set_variable(&mut self, name: &str, value: ComponentValue) {
        self.variables.insert(name.to_string(), value);
    }

    /// Run the code on `input`, with the `{{var}}` values the script holds.
    /// `None` when the code is refused, or a slot has no value yet.
    fn run_js(&mut self, input: &ComponentValue) -> Option<Result<JsValue, JsError>> {
        let factory = self.template.factory().ok()?;
        let slots = self.template.values(&self.variables)?;
        let engine = self.engine.get_or_insert_with(Engine::new);
        let result = engine.call(factory, &slots, input);
        if engine.is_spent() {
            self.engine = None;
        }
        Some(result)
    }
}

impl FunctionScript for Script {
    fn problem(&self) -> Option<FunctionCodeProblem> {
        self.template.factory().err().cloned()
    }

    fn set_variable(&mut self, name: &str, value: ComponentValue) {
        Script::set_variable(self, name, value);
    }

    fn run(&mut self, input: &ComponentValue) -> Option<Result<ComponentValue, String>> {
        self.run_js(input).map(|result| result.map(|value| js_value_to_component_value(&value)).map_err(|e| e.to_string()))
    }
}

/// What the checker knows about an engine no code has run in. Every engine is
/// made the same way, so one survey serves them all.
fn realm() -> &'static Realm {
    static REALM: OnceLock<Realm> = OnceLock::new();
    REALM.get_or_init(|| Realm::survey(&mut Engine::new().context))
}

/// A promise job queue that keeps nothing. A call is over when the code
/// returns: what it left for later (a `then` callback) never runs.
struct NoJobs;

impl JobQueue for NoJobs {
    fn enqueue_promise_job(&self, _job: NativeJob, _context: &mut Context) {}
    fn run_jobs(&self, _context: &mut Context) {}
    fn enqueue_future_job(&self, _future: FutureJob, _context: &mut Context) {}
}

/// The names of the utilities every Function's code can call
/// ([`Engine::inject_builtins`]).
const UTILITIES: [&str; 6] = ["toNumber", "toString", "toBool", "ensureRange", "oneOf", "isValid"];

/// A JS engine: a boa context with the utilities in it.
struct Engine {
    context: Context,
    /// What a result goes through before it leaves the engine: an object is
    /// handed on as its JSON text.
    finish: Option<JsObject>,
    /// The global object's keys before any user code ran.
    globals: Vec<PropertyKey>,
    /// The utilities as injected.
    utilities: Vec<(JsString, JsValue)>,
    /// The code as compiled — a function of the slot values that returns the
    /// function of `input` — with the text it was compiled from.
    compiled: Option<(String, JsObject)>,
    /// Texts compiled into this engine.
    compiles: u32,
    /// Calls this engine served.
    calls: u32,
    /// The engine must not serve another call.
    spent: bool,
}

impl Engine {
    fn new() -> Self {
        let mut context =
            Context::builder().job_queue(Rc::new(NoJobs)).build().unwrap_or_default();
        // boa counts loop iterations per call frame, across every loop in that
        // frame, and throws a runtime-limit error past the limit. Recursion is
        // capped by boa's default (512 nested calls).
        context.runtime_limits_mut().set_loop_iteration_limit(LOOP_ITERATION_LIMIT);
        Self::inject_builtins(&mut context);
        let finish = context
            .eval(Source::from_bytes(
                b"(function(res) { return (typeof res === 'object' && res !== null) ? JSON.stringify(res) : res; })",
            ))
            .ok()
            .and_then(|f| f.as_callable().cloned());
        let global = context.global_object();
        let utilities = UTILITIES
            .iter()
            .filter_map(|name| {
                let key = JsString::from(*name);
                let value = global.get(key.clone(), &mut context).ok()?;
                Some((key, value))
            })
            .collect();
        let globals = global.own_property_keys(&mut context).unwrap_or_default();
        Self { context, finish, globals, utilities, compiled: None, compiles: 0, calls: 0, spent: false }
    }

    /// Call the code — `factory`, a function of the slot values that returns
    /// the function of `input` — with `slots` and `input`. Compiles `factory`
    /// when it is not the text last compiled.
    fn call(&mut self, factory: &str, slots: &[&ComponentValue], input: &ComponentValue) -> Result<JsValue, JsError> {
        let result = self.call_compiled(factory, slots, input);
        self.calls += 1;
        // boa stopped the call where it stood; what it left is not known.
        let stopped = result.as_ref().is_err_and(|error| error.as_native().is_some_and(JsNativeError::is_runtime_limit));
        self.spent |= stopped || self.calls >= ENGINE_CALLS || !self.globals_as_made();
        self.context.clear_kept_objects();
        result
    }

    fn call_compiled(&mut self, factory: &str, slots: &[&ComponentValue], input: &ComponentValue) -> Result<JsValue, JsError> {
        let factory = self.compile(factory)?;
        let slots: Vec<JsValue> = slots.iter().map(|slot| component_value_to_js(slot, &mut self.context)).collect();
        // A new function each call: `arguments.callee` is this call's own.
        let function = factory.call(&JsValue::undefined(), &slots, &mut self.context)?;
        self.apply(&function, input)
    }

    /// `function(input)`, finished. Each is one boa call frame, so the loop
    /// iteration limit applies to the code as a whole, and again to a `toJSON`
    /// the result has.
    ///
    /// `this` in the code is an empty object made for this one call, in either
    /// kind of engine: not the global object.
    fn apply(&mut self, function: &JsValue, input: &ComponentValue) -> Result<JsValue, JsError> {
        let function = function
            .as_callable()
            .ok_or_else(|| JsNativeError::syntax().with_message("the code is not one function body"))?;
        let input = component_value_to_js(input, &mut self.context);
        let receiver = JsObject::with_object_proto(self.context.intrinsics());
        let result = function.call(&receiver.into(), &[input], &mut self.context)?;
        match &self.finish {
            Some(finish) => finish.call(&JsValue::undefined(), &[result], &mut self.context),
            None => Ok(result),
        }
    }

    fn compile(&mut self, factory: &str) -> Result<JsObject, JsError> {
        if let Some((source, function)) = &self.compiled {
            if source == factory {
                return Ok(function.clone());
            }
        }
        self.compiled = None;
        self.compiles += 1;
        let compiled = self.context.eval(Source::from_bytes(factory.as_bytes()))?;
        let function = compiled
            .as_callable()
            .cloned()
            .ok_or_else(|| JsNativeError::syntax().with_message("the code is not one function body"))?;
        self.compiled = Some((factory.to_string(), function.clone()));
        Ok(function)
    }

    /// Whether the global object has the keys it was made with, and the
    /// utilities under their names. The code cannot change either: a guard
    /// behind the checker.
    fn globals_as_made(&mut self) -> bool {
        let global = self.context.global_object();
        let same_keys = global.own_property_keys(&mut self.context).is_ok_and(|keys| keys == self.globals);
        same_keys
            && self.utilities.iter().all(|(name, value)| {
                let now = global.borrow().properties().get(&PropertyKey::from(name.clone()));
                now.is_some_and(|now| now.value().is_some_and(|now| JsValue::same_value(now, value)))
            })
    }

    /// Whether the node must make a new engine for the next call.
    fn is_spent(&self) -> bool {
        self.spent
    }

    fn inject_builtins(ctx: &mut Context) {
        let builtins = r#"
function toNumber(value, fallback) {
    if (fallback === undefined) fallback = 0;
    if (typeof value === "number") return isNaN(value) ? fallback : value;
    if (typeof value === "boolean") return value ? 1 : 0;
    var n = Number(value);
    return isNaN(n) ? fallback : n;
}

function toString(value) {
    if (value === null || value === undefined) return "";
    if (typeof value === "object") return JSON.stringify(value);
    return String(value);
}

function toBool(value) {
    if (typeof value === "string") {
        var lower = value.toLowerCase();
        if (lower === "false" || lower === "0" || lower === "") return false;
        return true;
    }
    return !!value;
}

function ensureRange(value, min, max, fallback) {
    if (fallback === undefined) fallback = min;
    var n = toNumber(value, NaN);
    if (isNaN(n) || n < min || n > max) return fallback;
    return n;
}

function oneOf(value, allowed, fallback) {
    for (var i = 0; i < allowed.length; i++) {
        if (value === allowed[i]) return value;
    }
    return fallback;
}

function isValid(value) {
    if (value === null || value === undefined) return false;
    if (typeof value === "number" && isNaN(value)) return false;
    return true;
}
"#;
        if let Err(e) = ctx.eval(Source::from_bytes(builtins.as_bytes())) {
            log::error!("[Function] Failed to inject built-in utilities: {e}");
        }
    }
}

/// A `ComponentValue` as the JS value a call receives for `input`: or for a
/// slot: the value its literal ([`template::literal`]) reads back as.
fn component_value_to_js(value: &ComponentValue, context: &mut Context) -> JsValue {
    match value {
        ComponentValue::Number(n) => JsValue::from(*n),
        ComponentValue::Bool(b) => JsValue::from(*b),
        ComponentValue::String(s) => JsValue::from(JsString::from(s.as_str())),
        ComponentValue::Array(items) => {
            let items: Vec<JsValue> = items.iter().map(|item| component_value_to_js(item, context)).collect();
            JsArray::from_iter(items, context).into()
        }
        ComponentValue::Rgba { r, g, b, a } => {
            let color = JsObject::with_object_proto(context.intrinsics());
            let channels = [
                (js_string!("r"), JsValue::from(*r)),
                (js_string!("g"), JsValue::from(*g)),
                (js_string!("b"), JsValue::from(*b)),
                (js_string!("a"), JsValue::from(*a)),
            ];
            for (name, channel) in channels {
                let _ = color.create_data_property_or_throw(name, channel, context);
            }
            color.into()
        }
    }
}

/// Convert a boa `JsValue` to a `ComponentValue`.
fn js_value_to_component_value(value: &JsValue) -> ComponentValue {
    match value {
        JsValue::Boolean(b) => ComponentValue::Bool(*b),
        JsValue::Integer(n) => ComponentValue::Number(f64::from(*n)),
        JsValue::Rational(n) => ComponentValue::Number(*n),
        JsValue::String(s) => {
            let s = s.to_std_string_lossy();
            if s.starts_with('[') {
                if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&s) {
                    if let Some(arr) = parsed.as_array() {
                        let items = arr.iter().map(json_to_component_value).collect();
                        return ComponentValue::Array(items);
                    }
                }
            }
            ComponentValue::String(s)
        }
        JsValue::Null | JsValue::Undefined => ComponentValue::Number(0.0),
        _ => ComponentValue::Number(0.0),
    }
}

/// Convert a `serde_json::Value` to a `ComponentValue`.
fn json_to_component_value(value: &serde_json::Value) -> ComponentValue {
    match value {
        serde_json::Value::Bool(b) => ComponentValue::Bool(*b),
        serde_json::Value::Number(n) => ComponentValue::Number(n.as_f64().unwrap_or(0.0)),
        serde_json::Value::String(s) => ComponentValue::String(s.clone()),
        serde_json::Value::Array(arr) => {
            ComponentValue::Array(arr.iter().map(json_to_component_value).collect())
        }
        serde_json::Value::Object(_) => ComponentValue::String(value.to_string()),
        serde_json::Value::Null => ComponentValue::Number(0.0),
    }
}

mod police {
    //! Which Function code may run.
    //!
    //! A trigger must see nothing of the trigger before it, and the node keeps
    //! one JS engine for all its triggers. So code may run only when it cannot
    //! change anything the engine had before the call: its global object and its
    //! built-ins. This module decides that from the parsed code alone ([`police`]).
    //! Code it cannot prove that for is refused, with a reason ([`Refusal`]).
    //!
    //! # The proof
    //!
    //! Call an object *standing* when it existed before the call (the global
    //! object, every built-in, the utilities) and *fresh* when the call made it.
    //! Allowed code keeps one invariant: **no standing object is ever a value** —
    //! not in a variable, not in a property of a fresh object, not as the result of
    //! an expression. Everything a standing object could be changed through needs
    //! it as a value (the target of an assignment or `delete`, `this` or an
    //! argument of a built-in), so standing objects stay as they were.
    //!
    //! The code runs as strict mode code, and the node calls it with a fresh
    //! object as `this`: so `this` is never the global object, in any function.
    //!
    //! The rules below are what keeps the invariant. Anything the checker does not
    //! know is refused: every `match` ends in a refusal.
    //!
    //! - **Names.** A name the code declares (`var`, `let`, `const`, a function, a
    //!   class, a parameter, a `catch` parameter, a destructuring pattern) must
    //!   not be a name the global object or its prototypes have
    //!   ([`Realm::globals`]). So a declared name read where its declaration does
    //!   not reach finds no standing object. A name the code does not declare is
    //!   refused, except `undefined`, `NaN`, `Infinity` and `arguments` as values,
    //!   the conversion functions and utilities as the function of a call
    //!   ([`CALLABLE_GLOBALS`]), the namespaces ([`namespace_call`]) directly
    //!   before `.name`, and the [`CONSTRUCTORS`] after `new`.
    //! - **Reads.** `value.name` is allowed for a name that no built-in the read
    //!   can reach — the prototypes of the kinds of value the code can have
    //!   ([`RECEIVERS`]) — holds an object or an accessor under
    //!   ([`Realm::unsafe_reads`]), except the accessors of
    //!   [`PRIMITIVE_GETTERS`]: the read then gives a fresh object or a primitive.
    //!   `value[key]` is allowed for a key that is numeric by its syntax
    //!   ([`Checker::numeric`]): none of those built-ins holds an object under
    //!   such a key ([`Realm::sound`]). A destructuring pattern's keys, an
    //!   optional chain's links and `super.name` are reads by the same rule.
    //! - **Method calls.** `value.name(…)` is allowed for a name that is safe to
    //!   read, and for the built-in methods of [`METHODS`], [`DATE_METHODS`] and
    //!   [`COLLECTION_METHODS`], which change nothing but `this` and what they
    //!   make, and return no standing object.
    //! - **Classes.** A class the code declares is made anew by each call. It may
    //!   extend a value: a class or function of the code.
    //! - **`new`** of a value, or of a global in [`CONSTRUCTORS`].
    //! - **Writes.** `value.name = …`, `value[key] = …`, `delete value.name` change
    //!   `value`, which is fresh. Assigning to a name needs the name declared.
    //! - **No way around.** `with`, `eval`, `Function`, generators, async
    //!   functions, tagged templates and any other syntax the checker does not
    //!   know are refused: so the kinds of value the code can have are the ones
    //!   [`RECEIVERS`] lists, plus the code's own classes and their instances,
    //!   with no typed array, promise or symbol among them.

    use boa_engine::ast::declaration::{Binding, Declaration, LexicalDeclaration, VariableList};
    use boa_engine::ast::expression::access::{PropertyAccess, PropertyAccessField, SimplePropertyAccess};
    use boa_engine::ast::expression::literal::{Literal, PropertyDefinition, TemplateElement};
    use boa_engine::ast::expression::operator::assign::{AssignOp, AssignTarget};
    use boa_engine::ast::expression::operator::binary::{ArithmeticOp, BinaryOp};
    use boa_engine::ast::expression::operator::unary::UnaryOp;
    use boa_engine::ast::expression::operator::update::UpdateTarget;
    use boa_engine::ast::expression::{Call, Expression, Identifier, Optional, OptionalOperation, OptionalOperationKind};
    use boa_engine::ast::function::{
        ArrowFunction, ClassElement, ClassElementName, FormalParameterList, FunctionBody, FunctionExpression,
    };
    use boa_engine::ast::pattern::{ArrayPatternElement, ObjectPatternElement, Pattern};
    use boa_engine::ast::property::{MethodDefinitionKind, PropertyName};
    use boa_engine::ast::scope::Scope;
    use boa_engine::ast::statement::iteration::{ForLoopInitializer, IterableLoopInitializer};
    use boa_engine::ast::statement::{Block, LabelledItem, Statement};
    use boa_engine::ast::{Script, StatementListItem};
    use boa_engine::interner::{Interner, Sym, ToInternedString};
    use boa_engine::parser::Parser;
    use boa_engine::property::PropertyKey;
    use boa_engine::{Context, JsObject, JsString, JsValue, Source};
    use std::collections::{HashMap, HashSet};

    /// Globals policed code may call by name. Each returns a primitive, or (for
    /// the utilities) one of its arguments.
    const CALLABLE_GLOBALS: [&str; 13] = [
        "toNumber",
        "toString",
        "toBool",
        "ensureRange",
        "oneOf",
        "isValid",
        "isNaN",
        "isFinite",
        "parseInt",
        "parseFloat",
        "Number",
        "String",
        "Boolean",
    ];

    /// The [`CALLABLE_GLOBALS`] that always return a number.
    const NUMERIC_GLOBALS: [&str; 3] = ["Number", "parseInt", "parseFloat"];

    /// Globals policed code may use as `Name.property`.
    const NAMESPACES: [&str; 7] = ["Math", "JSON", "Object", "Array", "Number", "String", "Date"];

    /// Globals the code may use with `new`. `new` of anything else must be of a
    /// value: a class or function the code made.
    const CONSTRUCTORS: [&str; 7] = ["Error", "TypeError", "RangeError", "Array", "Date", "Map", "Set"];

    /// The methods of `Map.prototype` and `Set.prototype` the code may call as
    /// `value.method(…)`, besides those [`METHODS`] has (`forEach`, `keys`,
    /// `values`, `entries`). Each changes only `this`, a map or set the call
    /// made, and returns a value it holds, a primitive or `this`.
    pub(super) const COLLECTION_METHODS: [&str; 6] = ["get", "set", "has", "add", "delete", "clear"];

    /// Accessors of the [`RECEIVERS`] the code may read: each gives a primitive.
    /// `size` is that of a map or a set.
    pub(super) const PRIMITIVE_GETTERS: [&str; 1] = ["size"];

    /// Whether `Namespace.method(…)` is a call policed code may make: one that
    /// returns a primitive or a fresh object, and changes nothing but an argument.
    fn namespace_call(realm: &Realm, namespace: &str, method: &str) -> bool {
        match namespace {
            "Math" => realm.math.contains(method),
            "JSON" => matches!(method, "stringify" | "parse"),
            "Object" => matches!(method, "keys" | "values" | "entries" | "assign" | "fromEntries"),
            "Array" => matches!(method, "isArray" | "from" | "of"),
            "Number" => {
                matches!(method, "isInteger" | "isFinite" | "isNaN" | "isSafeInteger" | "parseFloat" | "parseInt")
            }
            "String" => matches!(method, "fromCharCode" | "fromCodePoint"),
            "Date" => matches!(method, "now" | "UTC" | "parse"),
            _ => false,
        }
    }

    /// Built-in methods policed code may call as `value.method(…)`. Whatever
    /// built-in a fresh object or a primitive has under one of these names changes
    /// only `this` and what it makes, hands a callback only fresh objects and
    /// primitives, and returns no standing object.
    pub(super) const METHODS: [&str; 73] = [
        // Object.prototype
        "hasOwnProperty",
        "isPrototypeOf",
        "propertyIsEnumerable",
        "toLocaleString",
        "toString",
        "valueOf",
        // Array.prototype
        "at",
        "concat",
        "copyWithin",
        "entries",
        "every",
        "fill",
        "filter",
        "find",
        "findIndex",
        "findLast",
        "findLastIndex",
        "flat",
        "flatMap",
        "forEach",
        "includes",
        "indexOf",
        "join",
        "keys",
        "lastIndexOf",
        "map",
        "pop",
        "push",
        "reduce",
        "reduceRight",
        "reverse",
        "shift",
        "slice",
        "some",
        "sort",
        "splice",
        "unshift",
        "values",
        // String.prototype
        "charAt",
        "charCodeAt",
        "codePointAt",
        "endsWith",
        "localeCompare",
        "match",
        "matchAll",
        "normalize",
        "padEnd",
        "padStart",
        "repeat",
        "replace",
        "replaceAll",
        "search",
        "split",
        "startsWith",
        "substr",
        "substring",
        "toLocaleLowerCase",
        "toLocaleUpperCase",
        "toLowerCase",
        "toUpperCase",
        "trim",
        "trimEnd",
        "trimStart",
        // Number.prototype
        "toExponential",
        "toFixed",
        "toPrecision",
        // RegExp.prototype
        "exec",
        "test",
        // Error.prototype, Function.prototype, BigInt.prototype, Boolean.prototype:
        // `toString`, `valueOf`, `toLocaleString` above.
        // Array.prototype, again
        "toReversed",
        "toSorted",
        "toSpliced",
        "with",
        "next",
    ];

    /// The methods of `Date.prototype` policed code may call as
    /// `value.method(…)`. Each reads or changes only `this`, a date, and returns a
    /// primitive; no other built-in a read can reach has one of these names
    /// (`toString`, `valueOf` and `toLocaleString` are in [`METHODS`]).
    pub(super) const DATE_METHODS: [&str; 41] = [
        "getDate",
        "getDay",
        "getFullYear",
        "getHours",
        "getMilliseconds",
        "getMinutes",
        "getMonth",
        "getSeconds",
        "getTime",
        "getTimezoneOffset",
        "getUTCDate",
        "getUTCDay",
        "getUTCFullYear",
        "getUTCHours",
        "getUTCMilliseconds",
        "getUTCMinutes",
        "getUTCMonth",
        "getUTCSeconds",
        "getYear",
        "setDate",
        "setFullYear",
        "setHours",
        "setMilliseconds",
        "setMinutes",
        "setMonth",
        "setSeconds",
        "setTime",
        "setUTCDate",
        "setUTCFullYear",
        "setUTCHours",
        "setUTCMilliseconds",
        "setUTCMinutes",
        "setUTCMonth",
        "setUTCSeconds",
        "setYear",
        "toDateString",
        "toISOString",
        "toJSON",
        "toTimeString",
        "toUTCString",
        "toGMTString",
    ];

    /// What the checker needs to know about an engine no code has run in.
    pub(super) struct Realm {
        /// Every name an identifier can find on the global object: its own keys
        /// and its prototypes'.
        globals: HashSet<String>,
        /// Every property name one of the [`receivers`] of a value holds an
        /// object or an accessor under. Reading another name from a fresh object
        /// or a primitive never gives a standing object.
        unsafe_reads: HashSet<String>,
        /// The same for the namespaces and their prototypes. No value has a
        /// namespace among its prototypes, so these names matter only in
        /// `Namespace.name`.
        unsafe_namespace_reads: HashSet<String>,
        /// `Math`'s functions.
        math: HashSet<String>,
        /// None of the [`receivers`] holds an object or an accessor
        /// under a key a numeric expression can turn into (an index, a number's
        /// text, `undefined`), and the survey is whole. False means nothing is
        /// policed.
        sound: bool,
    }

    /// An expression whose value is objects code can reach without a global name:
    /// the prototypes of what syntax makes.
    #[cfg(test)]
    const HIDDEN_BUILT_INS: &str = r"(function() {
        var proto = Object.getPrototypeOf;
        return [
            proto(function*(){}), proto(async function(){}), proto(async function*(){}),
            proto((function*(){})()), proto((async function*(){})()),
            proto([][Symbol.iterator]()), proto(''[Symbol.iterator]()),
            proto(new Map()[Symbol.iterator]()), proto(new Set()[Symbol.iterator]()),
            proto(/x/[Symbol.matchAll]('')), proto(Int8Array),
            Object.getOwnPropertyDescriptor((function() { 'use strict'; return arguments; })(), 'callee').get,
            proto(new Error('')), proto(/x/), proto(1n), proto(Symbol.iterator), proto(function(){}), proto(() => 0)
        ];
    })()";

    /// How many objects [`HIDDEN_BUILT_INS`] lists.
    #[cfg(test)]
    const HIDDEN_BUILT_IN_COUNT: usize = 18;

    /// Every built-in of `context`: the global object, and each object reachable
    /// from it or from what syntax makes ([`HIDDEN_BUILT_INS`]) through a
    /// property, an accessor or a prototype. The global object is first. `None`
    /// when the hidden ones cannot be listed.
    ///
    /// Evaluates [`HIDDEN_BUILT_INS`] in `context`, which declares nothing.
    #[cfg(test)]
    pub(super) fn built_ins(context: &mut Context) -> Option<Vec<JsObject>> {
        let hidden = context.eval(Source::from_bytes(HIDDEN_BUILT_INS.as_bytes())).ok()?;
        let hidden = hidden.as_object()?;
        let mut pending = Vec::new();
        let mut index = 0u32;
        while let Ok(JsValue::Object(object)) = hidden.get(index, context) {
            pending.push(object);
            index += 1;
        }
        if pending.len() != HIDDEN_BUILT_IN_COUNT {
            return None;
        }
        pending.push(context.global_object());
        let mut found: Vec<JsObject> = Vec::new();
        while let Some(object) = pending.pop() {
            if found.iter().any(|seen| JsObject::equals(seen, &object)) {
                continue;
            }
            for key in object.own_property_keys(context).ok()? {
                let Some(property) = object.borrow().properties().get(&key) else { continue };
                for value in [property.value(), property.get(), property.set()].into_iter().flatten() {
                    if let Some(value) = value.as_object() {
                        pending.push(value.clone());
                    }
                }
            }
            if let Some(prototype) = object.prototype() {
                pending.push(prototype);
            }
            found.push(object);
        }
        Some(found)
    }

    /// An expression whose value is the built-ins a property read in policed code
    /// can find its property on: the prototype of every kind of value policed
    /// code can have, and the namespaces. Their own prototypes follow in
    /// [`receivers`].
    ///
    /// The kinds are what the allowed syntax makes (a number, a string, a boolean,
    /// a `BigInt`, an object, an array, a function, an arrow function, a regular
    /// expression, an `arguments` object, a date), what the engine throws, and
    /// what the allowed built-ins return: arrays, plain objects, a match, and
    /// the iterators of an array, a string and `matchAll`. A class the code
    /// declares, and what `new` makes of it, have prototypes the call made.
    pub(super) const RECEIVERS: &str = r"(function() {
        var args = function() { return arguments; };
        return [
            0, '', true, 1n, {}, [], function(){}, () => 0, /x/, args(), new Date(0),
            new Map(), new Set(), new Map()[Symbol.iterator](), new Set()[Symbol.iterator](),
            new Error(''), new TypeError(''), new RangeError(''), new SyntaxError(''),
            new ReferenceError(''), new EvalError(''), new URIError(''),
            [][Symbol.iterator](), ''[Symbol.iterator](), ''.matchAll(/x/g), /x/.exec('x'), JSON.parse('{}')
        ].map(Object.getPrototypeOf).concat([Math, JSON, Object, Array, Number, String, Date]);
    })()";

    /// How many objects [`RECEIVERS`] lists.
    const RECEIVER_COUNT: usize = 34;

    /// The objects of [`RECEIVERS`] and all their prototypes, each once: those
    /// of values, then those of the namespaces that are not among the first.
    /// `None` when they cannot be listed. Evaluates [`RECEIVERS`] in `context`,
    /// which declares nothing.
    fn receivers(context: &mut Context) -> Option<(Vec<JsObject>, Vec<JsObject>)> {
        let listed = context.eval(Source::from_bytes(RECEIVERS.as_bytes())).ok()?;
        let listed = listed.as_object()?;
        let mut values: Vec<JsObject> = Vec::new();
        let mut namespaces: Vec<JsObject> = Vec::new();
        let mut count = 0;
        while let Ok(JsValue::Object(object)) = listed.get(count, context) {
            count += 1;
            let found = if count as usize > RECEIVER_COUNT - NAMESPACES.len() { &mut namespaces } else { &mut values };
            let mut holder = Some(object);
            while let Some(object) = holder {
                holder = object.prototype();
                if !found.iter().any(|seen| JsObject::equals(seen, &object)) {
                    found.push(object);
                }
            }
        }
        namespaces.retain(|object| !values.iter().any(|seen| JsObject::equals(seen, object)));
        (count as usize == RECEIVER_COUNT).then_some((values, namespaces))
    }

    impl Realm {
        /// Survey `context`, an engine no user code has run in.
        pub(super) fn survey(context: &mut Context) -> Self {
            let global = context.global_object();
            let mut globals = HashSet::new();
            let mut holder = Some(global.clone());
            while let Some(object) = holder {
                for key in object.own_property_keys(context).unwrap_or_default() {
                    if let PropertyKey::String(name) = key {
                        globals.insert(name.to_std_string_lossy());
                    }
                }
                holder = object.prototype();
            }

            let mut unsafe_reads = HashSet::new();
            let mut unsafe_namespace_reads = HashSet::new();
            let receivers = receivers(context);
            let mut sound = receivers.is_some();
            let (values, namespaces) = receivers.unwrap_or_default();
            let all = values.iter().map(|object| (object, false)).chain(namespaces.iter().map(|object| (object, true)));
            for (object, namespace) in all {
                for key in object.own_property_keys(context).unwrap_or_default() {
                    let name = match &key {
                        PropertyKey::String(name) => name.to_std_string_lossy(),
                        PropertyKey::Symbol(_) => continue,
                        PropertyKey::Index(index) => index.get().to_string(),
                    };
                    let Some(property) = object.borrow().properties().get(&key) else { continue };
                    let holds_object = property.value().is_some_and(JsValue::is_object);
                    let accessor = property.get().is_some() || property.set().is_some();
                    if holds_object || accessor && !PRIMITIVE_GETTERS.contains(&name.as_str()) {
                        // A key a numeric expression can turn into.
                        sound &= name != "undefined" && name.parse::<f64>().is_err();
                        if namespace {
                            unsafe_namespace_reads.insert(name);
                        } else {
                            unsafe_reads.insert(name);
                        }
                    }
                }
            }
            // `Object.prototype.constructor` is among what the survey must find.
            sound &= unsafe_reads.contains("constructor") && globals.contains("constructor");

            let mut math = HashSet::new();
            if let Ok(JsValue::Object(namespace)) = global.get(JsString::from("Math"), context) {
                for key in namespace.own_property_keys(context).unwrap_or_default() {
                    let PropertyKey::String(name) = &key else { continue };
                    let callable = namespace
                        .borrow()
                        .properties()
                        .get(&key)
                        .and_then(|property| property.value().cloned())
                        .is_some_and(|value| value.is_callable());
                    if callable {
                        math.insert(name.to_std_string_lossy());
                    }
                }
            }
            Self { globals, unsafe_reads, unsafe_namespace_reads, math, sound }
        }

        #[cfg(test)]
        pub(super) fn is_sound(&self) -> bool {
            self.sound
        }

        /// Whether policed code may read `value.name`.
        #[cfg(test)]
        pub(super) fn may_read(&self, name: &str) -> bool {
            !self.unsafe_reads.contains(name)
        }
    }

    /// Why the checker refuses code: a message for the person who wrote it, and
    /// the word of the code it is about — its text, and which occurrence of that
    /// word it is (counting from 0, outside comments, strings and regular
    /// expressions).
    pub(super) struct Refusal {
        pub(super) message: String,
        pub(super) at: Option<(String, usize)>,
    }

    /// What [`police`] found.
    pub(super) enum Verdict {
        /// The text does not parse.
        Unparsed(boa_engine::parser::Error),
        /// The text is not one function of one function: the code closed its
        /// function early.
        NotOneFunction,
        /// How often each slot name is read as a value, and why the code is
        /// refused, if it is.
        Checked { reads: Vec<usize>, refusal: Option<Refusal> },
    }

    fn parse(text: &str, interner: &mut Interner) -> Result<Script, boa_engine::parser::Error> {
        Parser::new(Source::from_bytes(text.as_bytes())).parse_script(&Scope::new_global(), interner)
    }

    /// Whether two texts parse to the same script: whether they differ only in
    /// their comments.
    pub(super) fn same_script(a: &str, b: &str) -> bool {
        let mut interner = Interner::default();
        match (parse(a, &mut interner), parse(b, &mut interner)) {
            (Ok(a), Ok(b)) => a.to_interned_string(&interner) == b.to_interned_string(&interner),
            _ => false,
        }
    }

    /// The function `(function(<parameters>) { … })`, when that is all `item` is.
    fn sole_function<'a>(
        items: &'a [StatementListItem],
        parameters: &[&str],
        interner: &Interner,
    ) -> Option<&'a FunctionExpression> {
        let [StatementListItem::Statement(Statement::Expression(Expression::Parenthesized(inner)))] = items else {
            return None;
        };
        let Expression::FunctionExpression(function) = inner.expression() else { return None };
        has_parameters(function, parameters, interner).then_some(function)
    }

    /// Whether `function` is anonymous and takes exactly `parameters`, plainly.
    fn has_parameters(function: &FunctionExpression, parameters: &[&str], interner: &Interner) -> bool {
        let formal = function.parameters().as_ref();
        !function.has_binding_identifier()
            && formal.len() == parameters.len()
            && formal.iter().zip(parameters).all(|(formal, expected)| {
                let plain = !formal.is_rest_param() && formal.variable().init().is_none();
                let Binding::Identifier(name) = formal.variable().binding() else { return false };
                plain && text_of(interner, name.sym()) == *expected
            })
    }

    fn text_of(interner: &Interner, sym: Sym) -> String {
        interner.resolve_expect(sym).join(str::to_owned, String::from_utf16_lossy, true)
    }

    /// Check `factory` — code spliced into
    /// `(function(<slots>) { return function(input) { 'use strict';\n…\n}; })`.
    pub(super) fn police(factory: &str, slots: &[String], realm: &Realm) -> Verdict {
        let mut interner = Interner::default();
        let script = match parse(factory, &mut interner) {
            Ok(script) => script,
            Err(error) => return Verdict::Unparsed(error),
        };
        let slot_names: Vec<&str> = slots.iter().map(String::as_str).collect();
        let Some(outer) = sole_function(script.statements().statements(), &slot_names, &interner) else {
            return Verdict::NotOneFunction;
        };
        let [StatementListItem::Statement(Statement::Return(returned))] = outer.body().statements() else {
            return Verdict::NotOneFunction;
        };
        let Some(Expression::FunctionExpression(inner)) = returned.target() else { return Verdict::NotOneFunction };
        if !has_parameters(inner, &["input"], &interner) {
            return Verdict::NotOneFunction;
        }

        let slot_syms: Vec<Sym> = slots.iter().map(|slot| interner.get_or_intern(slot.as_str())).collect();
        let mut checker = Checker {
            interner: &interner,
            realm,
            slots: &slot_syms,
            collecting: true,
            refusal: None,
            seen: HashMap::new(),
            declared: HashSet::new(),
            untyped: HashSet::new(),
            sources: Vec::new(),
            numeric: HashSet::new(),
            reads: vec![0; slots.len()],
            frame: Frame { this_ok: true, strict: false },
            declarations: HashMap::new(),
            rebound: HashSet::new(),
            escaped: HashSet::new(),
            arrows: Vec::new(),
            calls: Vec::new(),
        };
        // Pass one: what the code declares, and what it assigns to each name.
        checker.function(None, outer.parameters(), None, Kind::Top);
        checker.function(None, inner.parameters(), Some(inner.body()), Kind::Top);
        let mut shadowed: Vec<String> =
            checker.declared.iter().map(|name| checker.text(*name)).filter(|name| realm.globals.contains(name)).collect();
        shadowed.sort();
        if let Some(name) = shadowed.into_iter().next() {
            let message = format!("`{name}` is a built-in name, so the code can't declare it. Pick another name, like `my{}`.", capitalised(&name));
            return Verdict::Checked { reads: checker.reads, refusal: Some(Refusal { message, at: Some((name, 0)) }) };
        }
        if !realm.sound {
            let message = "Function code can't run in this build of Microflow.".to_string();
            return Verdict::Checked { reads: checker.reads, refusal: Some(Refusal { message, at: None }) };
        }
        checker.settle_numeric();
        // Pass two: the rules.
        checker.collecting = false;
        checker.function(None, inner.parameters(), Some(inner.body()), Kind::Top);
        Verdict::Checked { reads: checker.reads, refusal: checker.refusal }
    }

    fn capitalised(name: &str) -> String {
        let mut chars = name.chars();
        chars.next().map(|first| first.to_uppercase().chain(chars).collect()).unwrap_or_default()
    }

    /// What to say about the global `name` where the code uses it as a value, or
    /// calls or constructs it, and may not.
    fn global_message(name: &str, realm: &Realm) -> String {
        match name {
            "globalThis" | "window" | "self" | "global" => format!(
                "`{name}` isn't available in a Function node: each run starts clean, so there is nothing global to reach. Use a variable you declare instead."
            ),
            "eval" | "Function" => format!("`{name}` isn't available in a Function node. Write the code directly instead."),
            "Symbol" => "`Symbol` isn't available in a Function node. Use a string as the key instead.".to_string(),
            "Reflect" | "Proxy" => format!("`{name}` isn't available in a Function node. Work with the object directly."),
            "Promise" | "setTimeout" | "setInterval" | "setImmediate" | "queueMicrotask" | "fetch" | "XMLHttpRequest" => format!(
                "`{name}` isn't available in a Function node: it returns its result right away. Use a Delay or Interval node to wait."
            ),
            "WeakMap" => "`WeakMap` isn't available in a Function node. Use a `Map` instead.".to_string(),
            "WeakSet" => "`WeakSet` isn't available in a Function node. Use a `Set` instead.".to_string(),
            "RegExp" => "`RegExp` isn't available in a Function node. Use a regular expression literal instead, like `/ab+c/i`.".to_string(),
            "Intl" => "`Intl` isn't available in a Function node. Use `toFixed` or string methods to format values.".to_string(),
            "console" => "`console` isn't available in a Function node. Return the value to see it on the node's output.".to_string(),
            "require" | "module" | "exports" | "process" | "document" | "navigator" | "localStorage" => {
                format!("`{name}` isn't available: a Function node can't load modules or reach the app or the page.")
            }
            "ArrayBuffer" | "SharedArrayBuffer" | "DataView" | "Atomics" | "Int8Array" | "Uint8Array" | "Uint8ClampedArray"
            | "Int16Array" | "Uint16Array" | "Int32Array" | "Uint32Array" | "Float32Array" | "Float64Array" | "BigInt64Array"
            | "BigUint64Array" => format!("`{name}` isn't available in a Function node. Use a plain array instead, like `[1, 2, 3]`."),
            name if CALLABLE_GLOBALS.contains(&name) => format!(
                "`{name}` can only be called here, as in `{name}(x)`. To pass it on, wrap it: `x => {name}(x)`."
            ),
            name if CONSTRUCTORS.contains(&name) => format!("`{name}` can only be used with `new` here, as in `new {name}()`."),
            name if NAMESPACES.contains(&name) => format!("`{name}` can only be used as `{name}.something` here, not on its own."),
            name if realm.globals.contains(name) => format!("`{name}` isn't available in a Function node."),
            name => format!("`{name}` isn't declared. Declare it first, like `let {name} = …`, or check the spelling."),
        }
    }

    /// What to say about `Namespace.method(…)` the code may not call.
    fn namespace_message(namespace: &str, method: &str) -> String {
        let alternative = match (namespace, method) {
            ("Object", "freeze" | "seal" | "preventExtensions") => " Each run makes its objects anew, so there is nothing to protect.",
            ("Object", "defineProperty" | "defineProperties") => " Assign the property instead: `obj.name = value`.",
            ("Object", "create" | "getPrototypeOf" | "setPrototypeOf") => " Use a class or a plain object instead.",
            _ => "",
        };
        format!("`{namespace}.{method}` isn't available in a Function node.{alternative}")
    }

    struct Checker<'a> {
        interner: &'a Interner,
        realm: &'a Realm,
        /// The slot names, which are the outer function's parameters.
        slots: &'a [Sym],
        /// Pass one (gather declarations and assignments) or pass two (the rules).
        collecting: bool,
        /// Why the code is refused: the first rule it breaks.
        refusal: Option<Refusal>,
        /// How often pass two has met each word of the code so far.
        seen: HashMap<String, usize>,
        /// Every name the code declares, anywhere.
        declared: HashSet<Sym>,
        /// Declared names whose value the checker knows nothing about: parameters,
        /// functions, `catch` parameters, the names of `for…in` and `for…of`.
        untyped: HashSet<Sym>,
        /// What is assigned to a name by `=`, `+=`, a logical assignment or its
        /// declaration. A name is numeric when all of these are.
        sources: Vec<(Sym, &'a Expression)>,
        /// Declared names that only ever hold a number, a `BigInt` or `undefined`.
        numeric: HashSet<Sym>,
        reads: Vec<usize>,
        /// What holds where the checker stands.
        frame: Frame,
        /// How often the code declares each name.
        declarations: HashMap<Sym, usize>,
        /// Names a `for…in`, a `for…of` or a destructuring assignment assigns to.
        rebound: HashSet<Sym>,
        /// Names read as a value anywhere: not only called.
        escaped: HashSet<Sym>,
        /// The arrow functions a `const` holds, by the name that holds them.
        arrows: Vec<(Sym, &'a ArrowFunction)>,
        /// Every call of a name, and its arguments.
        calls: Vec<(Sym, &'a [Expression])>,
    }

    /// What holds for the code where the checker stands.
    #[derive(Clone, Copy)]
    struct Frame {
        /// `this` is a fresh object, a primitive or `undefined` — never the
        /// global object.
        this_ok: bool,
        /// The code is strict mode code.
        strict: bool,
    }

    /// What kind of function the checker enters: what `this` is in it.
    #[derive(Clone, Copy)]
    enum Kind {
        /// The code's own function, which the node calls with a fresh object as
        /// `this`.
        Top,
        /// A `function` or an object literal's method: called on nothing, its
        /// `this` is the global object, unless it is strict.
        Plain,
        /// An arrow function: the `this` of where it stands.
        Arrow,
        /// What a class holds — a method, the constructor, a field's value, a
        /// static block — which is strict: `this` is what it is called on, or
        /// `undefined`.
        Class,
    }

    impl<'a> Checker<'a> {
        /// Refuse the code, unless it is refused already. Pass two only.
        fn refuse(&mut self, message: String, at: Option<(String, usize)>) {
            if !self.collecting && self.refusal.is_none() {
                self.refusal = Some(Refusal { message, at });
            }
        }

        /// Pass two meets the word `word`: which occurrence it is.
        fn see(&mut self, word: &str) -> Option<(String, usize)> {
            if self.collecting {
                return None;
            }
            let count = self.seen.entry(word.to_string()).or_default();
            *count += 1;
            Some((word.to_string(), *count - 1))
        }

        fn see_sym(&mut self, sym: Sym) -> Option<(String, usize)> {
            let word = self.text(sym);
            self.see(&word)
        }

        fn text(&self, sym: Sym) -> String {
            text_of(self.interner, sym)
        }

        fn slot(&self, name: Identifier) -> Option<usize> {
            self.slots.iter().position(|slot| *slot == name.sym())
        }

        /// The name, when the code neither declares it nor has it as a slot: a
        /// global.
        fn global(&self, expression: &Expression) -> Option<String> {
            let Expression::Identifier(name) = expression else { return None };
            (!self.declared.contains(&name.sym())).then(|| self.text(name.sym()))
        }

        /// The namespace `expression` names, if it names one.
        fn namespace(&self, expression: &Expression) -> Option<String> {
            self.global(expression).filter(|name| NAMESPACES.contains(&name.as_str()))
        }

        fn declare(&mut self, name: Identifier, typed: bool) {
            self.see_sym(name.sym());
            if self.collecting {
                self.declared.insert(name.sym());
                *self.declarations.entry(name.sym()).or_default() += 1;
                if !typed {
                    self.untyped.insert(name.sym());
                }
            }
        }

        fn declare_binding(&mut self, binding: &'a Binding, typed: bool) {
            match binding {
                Binding::Identifier(name) => self.declare(*name, typed),
                Binding::Pattern(pattern) => self.pattern(pattern, false),
            }
        }

        /// A destructuring pattern: one that declares its names (`assign` false)
        /// or one that assigns to names and properties. Each property it takes is
        /// a read, by the rules of a read: `{ name }` as `value.name`, `{ [key]:
        /// name }` as `value[key]`. An array pattern iterates, as `for…of` does.
        /// What it binds is untyped.
        fn pattern(&mut self, pattern: &'a Pattern, assign: bool) {
            match pattern {
                Pattern::Object(object) => {
                    for element in object.bindings() {
                        match element {
                            ObjectPatternElement::SingleName { name, ident, default_init } => {
                                self.pattern_key(name);
                                self.bound(*ident, assign);
                                self.default_value(default_init.as_ref());
                            }
                            ObjectPatternElement::RestProperty { ident } => self.bound(*ident, assign),
                            ObjectPatternElement::AssignmentPropertyAccess { name, access, default_init } => {
                                self.pattern_key(name);
                                self.write(access);
                                self.default_value(default_init.as_ref());
                            }
                            ObjectPatternElement::AssignmentRestPropertyAccess { access } => self.write(access),
                            ObjectPatternElement::Pattern { name, pattern, default_init } => {
                                self.pattern_key(name);
                                self.pattern(pattern, assign);
                                self.default_value(default_init.as_ref());
                            }
                        }
                    }
                }
                Pattern::Array(array) => {
                    for element in array.bindings() {
                        match element {
                            ArrayPatternElement::Elision => {}
                            ArrayPatternElement::SingleName { ident, default_init } => {
                                self.bound(*ident, assign);
                                self.default_value(default_init.as_ref());
                            }
                            ArrayPatternElement::PropertyAccess { access, default_init } => {
                                self.write(access);
                                self.default_value(default_init.as_ref());
                            }
                            ArrayPatternElement::Pattern { pattern, default_init } => {
                                self.pattern(pattern, assign);
                                self.default_value(default_init.as_ref());
                            }
                            ArrayPatternElement::SingleNameRest { ident } => self.bound(*ident, assign),
                            ArrayPatternElement::PropertyAccessRest { access } => self.write(access),
                            ArrayPatternElement::PatternRest { pattern } => self.pattern(pattern, assign),
                        }
                    }
                }
            }
        }

        /// A name a pattern binds.
        fn bound(&mut self, name: Identifier, assign: bool) {
            if assign {
                self.assigned(name);
                if self.collecting {
                    self.untyped.insert(name.sym());
                    self.rebound.insert(name.sym());
                }
            } else {
                self.declare(name, false);
            }
        }

        /// The property an object pattern takes: read by the rules of a read.
        fn pattern_key(&mut self, name: &'a PropertyName) {
            match name {
                PropertyName::Literal(name) => {
                    let at = self.see_sym(*name);
                    if !self.collecting && !self.safe_read(*name, false) {
                        let message = self.read_message(*name);
                        self.refuse(message, at);
                    }
                }
                PropertyName::Computed(key) => {
                    self.value(key);
                    if !self.collecting && !self.numeric(key) {
                        let at = self.key_word(key);
                        self.refuse(COMPUTED_KEY.to_string(), at);
                    }
                }
            }
        }

        fn default_value(&mut self, value: Option<&'a Expression>) {
            if let Some(value) = value {
                self.value(value);
            }
        }

        /// Names are numeric until an assignment says otherwise; an assignment of
        /// a numeric name to another keeps both, so this runs to a fixed point.
        ///
        /// A parameter is untyped, except one of an arrow function a `const`
        /// holds and the code only ever calls by that name, with no spread: each
        /// call assigns its arguments to the parameters (a missing one is
        /// `undefined`). Arrow functions have no `arguments` of their own to
        /// change a parameter through.
        fn settle_numeric(&mut self) {
            let once = |declarations: &HashMap<Sym, usize>, name: Sym| declarations.get(&name) == Some(&1);
            for (name, arrow) in self.arrows.clone() {
                if !once(&self.declarations, name) || self.escaped.contains(&name) {
                    continue;
                }
                let calls: Vec<&'a [Expression]> =
                    self.calls.iter().filter(|(called, _)| *called == name).map(|(_, arguments)| *arguments).collect();
                if calls.iter().any(|arguments| arguments.iter().any(|argument| matches!(argument, Expression::Spread(_)))) {
                    continue;
                }
                let parameters: Option<Vec<Sym>> = arrow
                    .parameters()
                    .as_ref()
                    .iter()
                    .map(|parameter| match parameter.variable().binding() {
                        Binding::Identifier(name) if !parameter.is_rest_param() && parameter.variable().init().is_none() => {
                            Some(name.sym())
                        }
                        _ => None,
                    })
                    .collect();
                let Some(parameters) = parameters else { continue };
                if !parameters.iter().all(|parameter| once(&self.declarations, *parameter) && !self.rebound.contains(parameter)) {
                    continue;
                }
                for (index, parameter) in parameters.iter().enumerate() {
                    self.untyped.remove(parameter);
                    for arguments in &calls {
                        if let Some(argument) = arguments.get(index) {
                            self.sources.push((*parameter, argument));
                        }
                    }
                }
            }
            self.numeric = self.declared.difference(&self.untyped).copied().collect();
            loop {
                let demoted: Vec<Sym> = self
                    .sources
                    .iter()
                    .filter(|(name, source)| self.numeric.contains(name) && !self.numeric(source))
                    .map(|(name, _)| *name)
                    .collect();
                if demoted.is_empty() {
                    return;
                }
                for name in demoted {
                    self.numeric.remove(&name);
                }
            }
        }

        /// Whether `expression` is, by its syntax alone, a number, a `BigInt` or
        /// `undefined` (an uninitialised numeric name) whenever it has a value.
        fn numeric(&self, expression: &Expression) -> bool {
            match expression {
                Expression::Literal(Literal::Num(_) | Literal::Int(_) | Literal::BigInt(_)) | Expression::Update(_) => {
                    true
                }
                Expression::Identifier(name) => self.numeric.contains(&name.sym()),
                Expression::Unary(unary) => matches!(unary.op(), UnaryOp::Minus | UnaryOp::Plus | UnaryOp::Tilde),
                Expression::Binary(binary) => match binary.op() {
                    BinaryOp::Arithmetic(ArithmeticOp::Add) | BinaryOp::Logical(_) => {
                        self.numeric(binary.lhs()) && self.numeric(binary.rhs())
                    }
                    BinaryOp::Arithmetic(_) | BinaryOp::Bitwise(_) => true,
                    BinaryOp::Comma => self.numeric(binary.rhs()),
                    BinaryOp::Relational(_) => false,
                },
                Expression::Assign(assign) => match assign.op() {
                    AssignOp::Assign => self.numeric(assign.rhs()),
                    AssignOp::Add | AssignOp::BoolAnd | AssignOp::BoolOr | AssignOp::Coalesce => {
                        let AssignTarget::Identifier(name) = assign.lhs() else { return false };
                        self.numeric.contains(&name.sym()) && self.numeric(assign.rhs())
                    }
                    _ => true,
                },
                Expression::Conditional(conditional) => {
                    self.numeric(conditional.if_true()) && self.numeric(conditional.if_false())
                }
                Expression::Parenthesized(inner) => self.numeric(inner.expression()),
                Expression::Call(call) => match call.function() {
                    Expression::PropertyAccess(PropertyAccess::Simple(access)) => {
                        self.namespace(access.target()).as_deref() == Some("Math")
                    }
                    function => self.global(function).is_some_and(|name| NUMERIC_GLOBALS.contains(&name.as_str())),
                },
                _ => false,
            }
        }

        /// Enter code of `kind`, whose own text is strict (`strict`); give back
        /// what [`Checker::leave`] needs.
        fn enter(&mut self, kind: Kind, strict: bool) -> Frame {
            let was = self.frame;
            let strict = was.strict || strict || matches!(kind, Kind::Class);
            let this_ok = match kind {
                Kind::Top | Kind::Class => true,
                // A strict function called on nothing has `undefined` for `this`.
                Kind::Plain => strict,
                Kind::Arrow => was.this_ok,
            };
            self.frame = Frame { this_ok, strict };
            was
        }

        fn leave(&mut self, was: Frame) {
            self.frame = was;
        }

        /// A function: its own name, its parameters, its body.
        fn function(
            &mut self,
            name: Option<Identifier>,
            parameters: &'a FormalParameterList,
            body: Option<&'a FunctionBody>,
            kind: Kind,
        ) {
            if let Some(name) = name {
                self.declare(name, false);
            }
            let was = self.enter(kind, body.is_some_and(FunctionBody::strict));
            for parameter in parameters.as_ref() {
                self.declare_binding(parameter.variable().binding(), false);
                if let Some(default) = parameter.variable().init() {
                    self.value(default);
                }
            }
            if let Some(body) = body {
                self.items(body.statements());
            }
            self.leave(was);
        }

        /// A class. All of it is strict. A computed key is evaluated where the
        /// class stands; what the class holds runs with the class or an instance
        /// as `this`. A class that `extends` is refused: `super` reaches the
        /// prototype it extends.
        fn class(
            &mut self,
            heritage: Option<&'a Expression>,
            constructor: Option<&'a FunctionExpression>,
            elements: &'a [ClassElement],
        ) {
            let strict = self.frame.strict;
            self.frame.strict = true;
            // A class of the code, or a function: never a built-in.
            if let Some(heritage) = heritage {
                self.value(heritage);
            }
            if let Some(constructor) = constructor {
                self.function(None, constructor.parameters(), Some(constructor.body()), Kind::Class);
            }
            for element in elements {
                match element {
                    ClassElement::MethodDefinition(method) => {
                        if let ClassElementName::PropertyName(name) = method.name() {
                            self.property_name(name);
                        }
                        match method.kind() {
                            MethodDefinitionKind::Get | MethodDefinitionKind::Set | MethodDefinitionKind::Ordinary => {
                                self.function(None, method.parameters(), Some(method.body()), Kind::Class);
                            }
                            kind => self.refuse_method(kind),
                        }
                    }
                    ClassElement::FieldDefinition(field) | ClassElement::StaticFieldDefinition(field) => {
                        self.property_name(field.name());
                        self.field_value(field.field());
                    }
                    ClassElement::PrivateFieldDefinition(field) => self.field_value(field.field()),
                    ClassElement::PrivateStaticFieldDefinition(_, value) => self.field_value(value.as_ref()),
                    ClassElement::StaticBlock(block) => {
                        let was = self.enter(Kind::Class, true);
                        self.items(block.statements().statements());
                        self.leave(was);
                    }
                }
            }
            self.frame.strict = strict;
        }

        /// A class field's value, evaluated with the instance (or the class) as
        /// `this`.
        fn field_value(&mut self, value: Option<&'a Expression>) {
            let was = self.enter(Kind::Class, true);
            self.default_value(value);
            self.leave(was);
        }

        fn items(&mut self, items: &'a [StatementListItem]) {
            for item in items {
                match item {
                    StatementListItem::Statement(statement) => self.statement(statement),
                    StatementListItem::Declaration(Declaration::FunctionDeclaration(function)) => {
                        self.function(Some(function.name()), function.parameters(), Some(function.body()), Kind::Plain);
                    }
                    StatementListItem::Declaration(Declaration::ClassDeclaration(class)) => {
                        self.declare(class.name(), false);
                        self.class(class.super_ref(), class.constructor(), class.elements());
                    }
                    StatementListItem::Declaration(Declaration::Lexical(LexicalDeclaration::Const(variables))) => {
                        self.variables(variables, true);
                    }
                    StatementListItem::Declaration(Declaration::Lexical(LexicalDeclaration::Let(variables))) => {
                        self.variables(variables, false);
                    }
                    StatementListItem::Declaration(Declaration::GeneratorDeclaration(_)) => {
                        let at = self.see("function");
                        self.refuse(GENERATOR.to_string(), at);
                    }
                    StatementListItem::Declaration(
                        Declaration::AsyncFunctionDeclaration(_) | Declaration::AsyncGeneratorDeclaration(_),
                    ) => {
                        let at = self.see("async");
                        self.refuse(ASYNC.to_string(), at);
                    }
                }
            }
        }

        fn block(&mut self, block: &'a Block) {
            self.items(block.statement_list().statements());
        }

        /// Declared variables; `constant` for a `const` declaration.
        fn variables(&mut self, variables: &'a VariableList, constant: bool) {
            for variable in variables.as_ref() {
                self.declare_binding(variable.binding(), true);
                if let Some(init) = variable.init() {
                    if let (Binding::Identifier(name), true) = (variable.binding(), self.collecting) {
                        self.sources.push((name.sym(), init));
                        if let (Expression::ArrowFunction(arrow), true) = (init, constant) {
                            self.arrows.push((name.sym(), arrow));
                        }
                    }
                    self.value(init);
                }
            }
        }

        /// The name a `for…in` or `for…of` assigns to on every turn.
        fn loop_name(&mut self, initializer: &'a IterableLoopInitializer) {
            match initializer {
                IterableLoopInitializer::Identifier(name) => self.bound(*name, true),
                IterableLoopInitializer::Var(variable) => self.declare_binding(variable.binding(), false),
                IterableLoopInitializer::Let(binding) | IterableLoopInitializer::Const(binding) => {
                    self.declare_binding(binding, false);
                }
                IterableLoopInitializer::Access(access) => self.write(access),
                IterableLoopInitializer::Pattern(pattern) => self.pattern(pattern, true),
            }
        }

        fn statement(&mut self, statement: &'a Statement) {
            match statement {
                Statement::Block(block) => self.block(block),
                Statement::Var(declaration) => self.variables(&declaration.0, false),
                Statement::Empty | Statement::Continue(_) | Statement::Break(_) => {}
                Statement::Expression(expression) => self.value(expression),
                Statement::If(branch) => {
                    self.value(branch.cond());
                    self.statement(branch.body());
                    if let Some(otherwise) = branch.else_node() {
                        self.statement(otherwise);
                    }
                }
                Statement::DoWhileLoop(repeat) => {
                    self.statement(repeat.body());
                    self.value(repeat.cond());
                }
                Statement::WhileLoop(repeat) => {
                    self.value(repeat.condition());
                    self.statement(repeat.body());
                }
                Statement::ForLoop(repeat) => {
                    match repeat.init() {
                        Some(ForLoopInitializer::Expression(expression)) => self.value(expression),
                        Some(ForLoopInitializer::Var(declaration)) => self.variables(&declaration.0, false),
                        Some(ForLoopInitializer::Lexical(lexical)) => {
                            self.variables(lexical.declaration().variable_list(), false);
                        }
                        None => {}
                    }
                    for expression in [repeat.condition(), repeat.final_expr()].into_iter().flatten() {
                        self.value(expression);
                    }
                    self.statement(repeat.body());
                }
                Statement::ForInLoop(repeat) => {
                    self.loop_name(repeat.initializer());
                    self.value(repeat.target());
                    self.statement(repeat.body());
                }
                Statement::ForOfLoop(repeat) if !repeat.r#await() => {
                    self.loop_name(repeat.initializer());
                    self.value(repeat.iterable());
                    self.statement(repeat.body());
                }
                Statement::Switch(switch) => {
                    self.value(switch.val());
                    for case in switch.cases() {
                        if let Some(condition) = case.condition() {
                            self.value(condition);
                        }
                        self.items(case.body().statements());
                    }
                }
                Statement::Return(returned) => {
                    if let Some(value) = returned.target() {
                        self.value(value);
                    }
                }
                Statement::Labelled(labelled) => match labelled.item() {
                    LabelledItem::Statement(statement) => self.statement(statement),
                    LabelledItem::FunctionDeclaration(function) => {
                        self.function(Some(function.name()), function.parameters(), Some(function.body()), Kind::Plain);
                    }
                },
                Statement::Throw(throw) => self.value(throw.target()),
                Statement::Try(attempt) => {
                    self.block(attempt.block());
                    if let Some(catch) = attempt.catch() {
                        if let Some(parameter) = catch.parameter() {
                            self.declare_binding(parameter, false);
                        }
                        self.block(catch.block());
                    }
                    if let Some(finally) = attempt.finally() {
                        self.block(finally.block());
                    }
                }
                Statement::ForOfLoop(_) => {
                    let at = self.see("await");
                    self.refuse(ASYNC.to_string(), at);
                }
                Statement::With(_) => {
                    let at = self.see("with");
                    self.refuse("`with` isn't available in a Function node. Name the object instead: `obj.x`.".to_string(), at);
                }
            }
        }

        /// A name that is assigned to: it must be the code's own, and not a slot.
        ///
        /// A name assigned to anywhere counts as escaped: what it holds is no
        /// longer only what its declaration gave it, and an assignment's value
        /// (`f ||= 0` is `f`) can hand it on without a read of the name.
        fn assigned(&mut self, name: Identifier) {
            let at = self.see_sym(name.sym());
            if self.collecting {
                self.escaped.insert(name.sym());
            } else if self.slot(name).is_some() {
                let slot = self.text(name.sym());
                let message = format!("`{slot}` is an input, so the code can't assign to it. Copy it first, like `let value = {slot};`.");
                self.refuse(message, at);
            } else if !self.declared.contains(&name.sym()) {
                let name = self.text(name.sym());
                let message = if self.realm.globals.contains(&name) {
                    format!("`{name}` is a built-in, so the code can't assign to it. Declare a name of your own instead.")
                } else {
                    format!("`{name}` isn't declared. Declare it first, like `let {name} = …`.")
                };
                self.refuse(message, at);
            }
        }

        /// A name read as a value.
        fn name_value(&mut self, name: Identifier) {
            let at = self.see_sym(name.sym());
            if self.collecting {
                self.escaped.insert(name.sym());
                return;
            }
            if let Some(slot) = self.slot(name) {
                self.reads[slot] += 1;
            } else if !self.declared.contains(&name.sym())
                && !matches!(self.text(name.sym()).as_str(), "undefined" | "NaN" | "Infinity" | "arguments")
            {
                let message = global_message(&self.text(name.sym()), self.realm);
                self.refuse(message, at);
            }
        }

        /// What to say about reading `name` where it may not be read.
        fn read_message(&self, name: Sym) -> String {
            let name = self.text(name);
            let method = METHODS.contains(&name.as_str())
                || DATE_METHODS.contains(&name.as_str())
                || COLLECTION_METHODS.contains(&name.as_str());
            match name.as_str() {
                "constructor" | "__proto__" | "caller" | "callee" => format!(
                    "`.{name}` reaches a built-in, which a Function node can't touch. To check what a value is, use `typeof` or `Array.isArray`."
                ),
                _ if method => format!(
                    "`.{name}` can only be called here, as in `value.{name}(…)`. To pass it on, wrap it in an arrow function."
                ),
                _ => format!(
                    "`.{name}` is the name of a built-in, so it can only be called here, as in `value.{name}()`. If it is a field of your own, rename it."
                ),
            }
        }

        /// The word to point at for a computed key: the name, if it is one.
        fn key_word(&mut self, key: &Expression) -> Option<(String, usize)> {
            match key {
                Expression::Identifier(name) => {
                    let word = self.text(name.sym());
                    // `value(key)` met it just now.
                    let count = self.seen.get(&word).copied().unwrap_or(1);
                    Some((word, count.saturating_sub(1)))
                }
                _ => None,
            }
        }

        /// Refuse a method of `kind`: a generator or an async one.
        fn refuse_method(&mut self, kind: MethodDefinitionKind) {
            if kind == MethodDefinitionKind::Generator {
                self.refuse(GENERATOR.to_string(), None);
            } else {
                let at = self.see("async");
                self.refuse(ASYNC.to_string(), at);
            }
        }

        /// Whether reading `name` from a fresh object or a primitive — or, with
        /// `namespace`, from a namespace — is sure to give a fresh object or a
        /// primitive.
        fn safe_read(&self, name: Sym, namespace: bool) -> bool {
            let name = self.text(name);
            !(self.realm.unsafe_reads.contains(&name) || namespace && self.realm.unsafe_namespace_reads.contains(&name))
        }

        /// The object of a property access, as a value.
        fn object(&mut self, target: &'a Expression) {
            self.value(target);
        }

        /// A property access whose value is used: `object.name`, `object[key]`.
        fn read(&mut self, access: &'a SimplePropertyAccess) {
            let namespace = self.namespace(access.target()).is_some();
            if !namespace {
                self.object(access.target());
            }
            self.read_field(access.field(), false, namespace);
        }

        /// The field of a read (`method` false) or of a method call, from a value
        /// or (`namespace`) from a namespace.
        fn read_field(&mut self, field: &'a PropertyAccessField, method: bool, namespace: bool) {
            let name = match field {
                PropertyAccessField::Const(name) => *name,
                PropertyAccessField::Expr(key) => match key.as_ref() {
                    Expression::Literal(Literal::String(name)) => *name,
                    key => {
                        self.value(key);
                        if !self.collecting && !self.numeric(key) {
                            let at = self.key_word(key);
                            self.refuse(COMPUTED_KEY.to_string(), at);
                        }
                        return;
                    }
                },
            };
            let at = match field {
                PropertyAccessField::Const(_) => self.see_sym(name),
                PropertyAccessField::Expr(_) => None,
            };
            let allowed = self.safe_read(name, namespace) || (method && {
                let name = self.text(name);
                METHODS.contains(&name.as_str())
                    || DATE_METHODS.contains(&name.as_str())
                    || COLLECTION_METHODS.contains(&name.as_str())
            });
            if !self.collecting && !allowed {
                let message = self.read_message(name);
                self.refuse(message, at);
            }
        }

        /// A property read, of any kind of access. Every expression that gives
        /// a property's value goes through here, so one rule covers a plain
        /// read and a logical assignment (`super.x ??= 0` is `super.x`).
        fn read_access(&mut self, access: &'a PropertyAccess) {
            match access {
                PropertyAccess::Simple(access) => self.read(access),
                PropertyAccess::Super(access) => {
                    self.see("super");
                    self.read_field(access.field(), false, false);
                }
                // `value.#name`: only an object a class of the code made has it.
                PropertyAccess::Private(access) => self.object(access.target()),
            }
        }

        /// A property access that is written to or deleted: it changes its object,
        /// which is a fresh one.
        fn write(&mut self, access: &'a PropertyAccess) {
            match access {
                PropertyAccess::Simple(access) => {
                    self.object(access.target());
                    if let PropertyAccessField::Expr(key) = access.field() {
                        self.value(key);
                    }
                }
                // `value.#name`: only an object a class of the code made has it.
                PropertyAccess::Private(access) => self.object(access.target()),
                // boa 0.20 evaluates `super.x++`, `for (super.x of …)` and
                // destructuring into `super.x` to the home object (a built-in
                // prototype), not to the value. `super` is therefore read or
                // called only, never a target; `this.x` writes the same field.
                PropertyAccess::Super(_) => {
                    let at = self.see("super");
                    if !self.collecting {
                        self.refuse(SUPER_TARGET.to_string(), at);
                    }
                }
            }
        }

        /// An optional chain: `a?.b`, `a?.[k]`, `a?.b(…)`, `a?.(…)`. Each link is
        /// what it is without the `?`: a read, or a method call when a call
        /// follows it.
        fn optional(&mut self, optional: &'a Optional) {
            self.object(optional.target());
            let chain = optional.chain();
            for (index, link) in chain.iter().enumerate() {
                match link.kind() {
                    OptionalOperationKind::SimplePropertyAccess { field } => {
                        let next = chain.get(index + 1).map(OptionalOperation::kind);
                        let method = matches!(next, Some(OptionalOperationKind::Call { .. }));
                        self.read_field(field, method, false);
                    }
                    OptionalOperationKind::PrivatePropertyAccess { .. } => {}
                    OptionalOperationKind::Call { args } => {
                        for argument in args {
                            self.value(argument);
                        }
                    }
                }
            }
        }

        fn call(&mut self, call: &'a Call) {
            match call.function() {
                Expression::Identifier(name) => {
                    if self.collecting {
                        self.calls.push((name.sym(), call.args()));
                    }
                    let at = self.see_sym(name.sym());
                    let callable = self.slot(*name).is_some()
                        || self.declared.contains(&name.sym())
                        || CALLABLE_GLOBALS.contains(&self.text(name.sym()).as_str());
                    if !self.collecting && !callable {
                        let name = self.text(name.sym());
                        let message = if CONSTRUCTORS.contains(&name.as_str()) {
                            format!("`{name}` needs `new` here: `new {name}(…)`.")
                        } else {
                            global_message(&name, self.realm)
                        };
                        self.refuse(message, at);
                    }
                    if let Some(slot) = self.slot(*name) {
                        if !self.collecting {
                            self.reads[slot] += 1;
                        }
                    }
                }
                Expression::PropertyAccess(PropertyAccess::Simple(access)) => {
                    if let Some(namespace) = self.namespace(access.target()) {
                        let at = self.see(&namespace);
                        let method = match access.field() {
                            PropertyAccessField::Const(method) => Some(self.text(*method)),
                            PropertyAccessField::Expr(key) => {
                                self.value(key);
                                None
                            }
                        };
                        let allowed = method.as_deref().is_some_and(|method| namespace_call(self.realm, &namespace, method));
                        if !self.collecting && !allowed {
                            let message = match method {
                                Some(method) => namespace_message(&namespace, &method),
                                None => format!("`{namespace}[…]` isn't available in a Function node. Name the method: `{namespace}.name(…)`."),
                            };
                            self.refuse(message, at);
                        }
                    } else {
                        self.object(access.target());
                        self.read_field(access.field(), true, false);
                    }
                }
                // `super.name(…)`: a method of the code's own class, or of what
                // a read may find.
                Expression::PropertyAccess(PropertyAccess::Super(access)) => {
                    self.read_field(access.field(), true, false);
                }
                function => self.value(function),
            }
            for argument in call.args() {
                self.value(argument);
            }
        }

        fn property_name(&mut self, name: &'a PropertyName) {
            match name {
                PropertyName::Computed(key) => self.value(key),
                PropertyName::Literal(name) => {
                    self.see_sym(*name);
                }
            }
        }

        /// An expression whose value is used. Its value is a fresh object or a
        /// primitive, or the expression is refused.
        #[allow(clippy::too_many_lines)]
        fn value(&mut self, expression: &'a Expression) {
            match expression {
                Expression::Identifier(name) => self.name_value(*name),
                Expression::Literal(_) | Expression::RegExpLiteral(_) => {}
                Expression::ArrayLiteral(array) => {
                    for element in array.as_ref().iter().flatten() {
                        self.value(element);
                    }
                }
                Expression::ObjectLiteral(object) => {
                    for property in object.properties() {
                        match property {
                            PropertyDefinition::IdentifierReference(name) => {
                                // `{ {{k}} }` has no property name.
                                if self.slot(*name).is_some() {
                                    let slot = self.text(name.sym());
                                    let message = format!("`{{ {slot} }}` doesn't name the property. Write it out, like `{{ value: {slot} }}`.");
                                    let count = self.seen.get(&slot).copied().unwrap_or_default();
                                    self.refuse(message, Some((slot, count)));
                                }
                                self.name_value(*name);
                            }
                            PropertyDefinition::Property(name, value) => {
                                self.property_name(name);
                                self.value(value);
                            }
                            PropertyDefinition::MethodDefinition(method) => {
                                self.property_name(method.name());
                                match method.kind() {
                                    MethodDefinitionKind::Get | MethodDefinitionKind::Set | MethodDefinitionKind::Ordinary => {
                                        self.function(None, method.parameters(), Some(method.body()), Kind::Plain);
                                    }
                                    kind => self.refuse_method(kind),
                                }
                            }
                            PropertyDefinition::SpreadObject(source) => self.value(source),
                            PropertyDefinition::CoverInitializedName(..) => self.refuse(UNKNOWN.to_string(), None),
                        }
                    }
                }
                Expression::Spread(spread) => self.value(spread.target()),
                Expression::FunctionExpression(function) => {
                    let name = function.name().filter(|_| function.has_binding_identifier());
                    self.function(name, function.parameters(), Some(function.body()), Kind::Plain);
                }
                Expression::ArrowFunction(function) => {
                    self.function(None, function.parameters(), Some(function.body()), Kind::Arrow);
                }
                Expression::ClassExpression(class) => {
                    if let (Some(name), Some(_)) = (class.name(), class.name_scope()) {
                        self.declare(name, false);
                    }
                    self.class(class.super_ref(), class.constructor(), class.elements());
                }
                Expression::This => {
                    let at = self.see("this");
                    if !self.collecting && !self.frame.this_ok {
                        self.refuse("`this` here could be the global object, which a Function node can't touch.".to_string(), at);
                    }
                }
                Expression::PropertyAccess(access) => self.read_access(access),
                Expression::SuperCall(call) => {
                    self.see("super");
                    for argument in call.arguments() {
                        self.value(argument);
                    }
                }
                Expression::Debugger => {}
                Expression::Optional(optional) => self.optional(optional),
                Expression::BinaryInPrivate(binary) => self.value(binary.rhs()),
                Expression::TemplateLiteral(template) => {
                    for element in template.elements() {
                        if let TemplateElement::Expr(part) = element {
                            self.value(part);
                        }
                    }
                }
                Expression::New(new) => {
                    match self.global(new.constructor()) {
                        Some(name) => {
                            let at = self.see(&name);
                            if !self.collecting && !CONSTRUCTORS.contains(&name.as_str()) {
                                let message = if CALLABLE_GLOBALS.contains(&name.as_str()) {
                                    format!("`new {name}` isn't available in a Function node. Call it without `new`: `{name}(x)`.")
                                } else if self.realm.globals.contains(&name) && !NAMESPACES.contains(&name.as_str()) {
                                    global_message(&name, self.realm)
                                } else if NAMESPACES.contains(&name.as_str()) {
                                    format!("`new {name}` isn't available in a Function node.")
                                } else {
                                    format!("`{name}` isn't declared. Declare it first, like `class {name} {{ … }}`, or check the spelling.")
                                };
                                self.refuse(message, at);
                            }
                        }
                        // A class or a function of the code: a fresh object.
                        None => self.value(new.constructor()),
                    }
                    for argument in new.arguments() {
                        self.value(argument);
                    }
                }
                Expression::Call(call) => self.call(call),
                Expression::Assign(assign) => {
                    let logical = matches!(assign.op(), AssignOp::BoolAnd | AssignOp::BoolOr | AssignOp::Coalesce);
                    match assign.lhs() {
                        AssignTarget::Identifier(name) => {
                            // A name assigned to counts as escaped, which covers
                            // the value a logical assignment gives (`f ||= 0` is
                            // `f`).
                            self.assigned(*name);
                            let typed = matches!(assign.op(), AssignOp::Assign | AssignOp::Add) || logical;
                            if self.collecting && typed {
                                self.sources.push((name.sym(), assign.rhs()));
                            }
                        }
                        // `a.b ||= c`, `super.b ??= c` and `this.#b &&= c` have
                        // the value the property had: a read under the read
                        // rule of that kind of access, whatever the kind.
                        AssignTarget::Access(access @ PropertyAccess::Super(_)) => self.write(access),
                        AssignTarget::Access(access) if logical => self.read_access(access),
                        AssignTarget::Access(access) => self.write(access),
                        AssignTarget::Pattern(pattern) => self.pattern(pattern, true),
                    }
                    self.value(assign.rhs());
                }
                Expression::Unary(unary) => match (unary.op(), unary.target()) {
                    (UnaryOp::Delete, Expression::PropertyAccess(access)) => self.write(access),
                    (UnaryOp::Delete, _) => {
                        let at = self.see("delete");
                        self.refuse("`delete` works on a property here, like `delete obj.name`.".to_string(), at);
                    }
                    // `typeof name` gives a string, whatever the name is.
                    (UnaryOp::TypeOf, Expression::Identifier(name)) => {
                        self.see_sym(name.sym());
                        if let Some(slot) = self.slot(*name) {
                            if !self.collecting {
                                self.reads[slot] += 1;
                            }
                        }
                    }
                    (_, target) => self.value(target),
                },
                Expression::Update(update) => match update.target() {
                    UpdateTarget::Identifier(name) => self.assigned(*name),
                    UpdateTarget::PropertyAccess(access) => self.write(access),
                },
                Expression::Binary(binary) => {
                    self.value(binary.lhs());
                    self.value(binary.rhs());
                }
                Expression::Conditional(conditional) => {
                    self.value(conditional.condition());
                    self.value(conditional.if_true());
                    self.value(conditional.if_false());
                }
                Expression::Parenthesized(inner) => self.value(inner.expression()),
                Expression::TaggedTemplate(_) => self.refuse(
                    "Tagged templates (tag`…`) aren't available in a Function node. Call the function instead: `tag('…')`.".to_string(),
                    None,
                ),
                Expression::GeneratorExpression(_) | Expression::Yield(_) => {
                    let at = self.see("function");
                    self.refuse(GENERATOR.to_string(), at);
                }
                Expression::AsyncArrowFunction(_)
                | Expression::AsyncFunctionExpression(_)
                | Expression::AsyncGeneratorExpression(_)
                | Expression::Await(_) => {
                    let at = self.see("async");
                    self.refuse(ASYNC.to_string(), at);
                }
                Expression::ImportCall(_) | Expression::ImportMeta => {
                    let at = self.see("import");
                    self.refuse("`import` isn't available: a Function node can't load modules.".to_string(), at);
                }
                Expression::NewTarget => {
                    let at = self.see("new");
                    self.refuse("`new.target` isn't available in a Function node.".to_string(), at);
                }
                _ => self.refuse(UNKNOWN.to_string(), None),
            }
        }
    }

    const COMPUTED_KEY: &str = "A key in `[…]` must be a number here, like an array index: a key that could be text could reach a built-in. Use `obj.name` for a fixed name, or a `Map` (`map.get(key)`).";
    const GENERATOR: &str = "Generator functions (`function*`) aren't available in a Function node. Build an array and return it instead.";
    const ASYNC: &str = "`async` and `await` aren't available in a Function node: it returns its result right away. Use a Delay node to wait.";
    const UNKNOWN: &str = "This syntax isn't available in a Function node.";
    const SUPER_TARGET: &str = "`super.name` can be read or called here, not assigned to. Assign to `this.name` instead.";
}

mod template {
    //! A Function's code and its `{{var}}` slots, checked once.
    //!
    //! Every `{{name}}` the code mentions outside a comment is a slot: an input
    //! of the node ([`variables`], the same names the editor makes handles for).
    //! A slot reads as the value that last arrived on its input, as if it were a
    //! `const` holding that value. The code is compiled once, as a function of
    //! the slots that returns the function of `input`, and a trigger passes the
    //! values as arguments.
    //!
    //! A slot must stand where a value goes. One inside text, a regular
    //! expression or a name is refused; one inside a comment does nothing.

    use super::police::{police, same_script, Realm, Refusal, Verdict};
    use super::FunctionCodeProblem;
    use crate::runtime::ComponentValue;
    use boa_engine::parser::Error as ParseError;
    use std::collections::HashMap;

    /// What every slot's name starts with in the compiled code.
    const SLOT_PREFIX: &str = "__mf_slot_";

    /// What the compiled code has before the code's first line.
    const HEADER: &str = "return function(input) { 'use strict';\n";

    enum Part {
        Text(String),
        Slot(usize),
    }

    /// A Function's code, split at its slots, and checked.
    pub(super) struct Template {
        /// The variable each slot reads.
        variables: Vec<String>,
        /// The code as a function of the slot names that returns the function of
        /// `input`, or why the code is refused.
        checked: Result<String, FunctionCodeProblem>,
    }

    impl Template {
        pub(super) fn new(code: &str, realm: &Realm) -> Self {
            let variables = variables(code);
            let (parts, occurrences) = split(code, &variables);
            let checked = check(code, &parts, &occurrences, variables.len(), realm);
            Self { variables, checked }
        }

        /// The code to compile, or why it is refused.
        pub(super) fn factory(&self) -> Result<&str, &FunctionCodeProblem> {
            self.checked.as_deref()
        }

        /// The slot values, in slot order, when every slot has one.
        pub(super) fn values<'a>(&self, variables: &'a HashMap<String, ComponentValue>) -> Option<Vec<&'a ComponentValue>> {
            self.variables.iter().map(|name| variables.get(name)).collect()
        }
    }

    /// The `{{name}}` names `code` mentions, in order of first use: a run of word
    /// characters (`[A-Za-z0-9_]`) between `{{` and `}}`, outside `//` and
    /// `/* */` comments, `trigger` aside. The same rule as the editor's
    /// `templateVariables` (`apps/web/src/nodes/function/function.handles.ts`),
    /// which makes one input per name.
    pub(super) fn variables(code: &str) -> Vec<String> {
        let text = without_block_comments(&without_line_comments(code));
        let bytes = text.as_bytes();
        let mut names: Vec<String> = Vec::new();
        let mut from = 0;
        while let Some(found) = text[from..].find("{{") {
            let open = from + found;
            let mut end = open + 2;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            if end > open + 2 && text[end..].starts_with("}}") {
                let name = &text[open + 2..end];
                if name != "trigger" && !names.iter().any(|known| known == name) {
                    names.push(name.to_string());
                }
                from = end + 2;
            } else {
                from = open + 1;
            }
        }
        names
    }

    /// `code` without its `//` comments, each to the end of its line.
    fn without_line_comments(code: &str) -> String {
        let mut kept = String::new();
        let mut rest = code;
        while let Some(start) = rest.find("//") {
            kept.push_str(&rest[..start]);
            let after = &rest[start..];
            let end = after.find(['\n', '\r', '\u{2028}', '\u{2029}']).unwrap_or(after.len());
            rest = &after[end..];
        }
        kept.push_str(rest);
        kept
    }

    /// `code` without its block comments. One never closed is not a comment.
    fn without_block_comments(code: &str) -> String {
        let mut kept = String::new();
        let mut rest = code;
        while let Some(open) = rest.find("/*") {
            let Some(close) = rest[open + 2..].find("*/") else { break };
            kept.push_str(&rest[..open]);
            rest = &rest[open + 2 + close + 2..];
        }
        kept.push_str(rest);
        kept
    }

    /// One `{{name}}` in the code: its slot, and where it stands in the code.
    struct Occurrence {
        slot: usize,
        start: usize,
        end: usize,
    }

    /// `code` split at every `{{name}}` of `variables`.
    fn split(code: &str, variables: &[String]) -> (Vec<Part>, Vec<Occurrence>) {
        let mut order: Vec<usize> = (0..variables.len()).collect();
        // The longest first, so that no name's pattern hides another's.
        order.sort_by(|a, b| variables[*b].len().cmp(&variables[*a].len()).then_with(|| variables[*a].cmp(&variables[*b])));
        let patterns: Vec<(usize, String)> = order.into_iter().map(|slot| (slot, format!("{{{{{}}}}}", variables[slot]))).collect();
        let mut parts = Vec::new();
        let mut occurrences = Vec::new();
        let mut text = String::new();
        let mut at = 0;
        while let Some(first) = code[at..].chars().next() {
            let found = if first == '{' { patterns.iter().find(|(_, pattern)| code[at..].starts_with(pattern.as_str())) } else { None };
            let Some((slot, pattern)) = found else {
                text.push(first);
                at += first.len_utf8();
                continue;
            };
            parts.push(Part::Text(std::mem::take(&mut text)));
            parts.push(Part::Slot(*slot));
            occurrences.push(Occurrence { slot: *slot, start: at, end: at + pattern.len() });
            at += pattern.len();
        }
        parts.push(Part::Text(text));
        (parts, occurrences)
    }

    fn slot_name(slot: usize) -> String {
        format!("{SLOT_PREFIX}{slot}__")
    }

    /// The code with each slot's name in it; the occurrence `alternative` (an
    /// index into the slots as they appear) with another name.
    fn render(parts: &[Part], alternative: Option<usize>) -> String {
        let mut body = String::new();
        let mut occurrence = 0;
        for part in parts {
            match part {
                Part::Text(text) => body.push_str(text),
                Part::Slot(slot) => {
                    if alternative == Some(occurrence) {
                        body.push_str(&format!("{SLOT_PREFIX}alternative__"));
                    } else {
                        body.push_str(&slot_name(*slot));
                    }
                    occurrence += 1;
                }
            }
        }
        body
    }

    fn factory_of(body: &str, slots: &[String]) -> String {
        format!("(function({}) {{ {HEADER}{body}\n}}; }})", slots.join(", "))
    }

    /// Check the code: the compiled text, or why the code is refused.
    fn check(
        code: &str,
        parts: &[Part],
        occurrences: &[Occurrence],
        slot_count: usize,
        realm: &Realm,
    ) -> Result<String, FunctionCodeProblem> {
        let map = Map { code, parts };
        if let Some(start) = code.find(SLOT_PREFIX) {
            let message = format!("Names that start with `{SLOT_PREFIX}` are kept for the node's inputs. Rename it.");
            return Err(map.problem_in_code(message, start, start + SLOT_PREFIX.len()));
        }
        let names: Vec<String> = (0..slot_count).map(slot_name).collect();
        let body = render(parts, None);
        let factory = factory_of(&body, &names);
        let (reads, refusal) = match police(&factory, &names, realm) {
            Verdict::Unparsed(error) => return Err(map.parse_problem(&body, &error)),
            Verdict::NotOneFunction => {
                let message = "The code closes its function early. Write only what goes inside the function, without an extra `}`.";
                return Err(map.problem_in_code(message.to_string(), 0, 0));
            }
            Verdict::Checked { reads, refusal } => (reads, refusal),
        };
        // A refusal about a slot itself (`{{k}} = 1`) says the most.
        if let Some(refusal) = refusal.as_ref().filter(|refusal| {
            refusal.at.as_ref().is_some_and(|(word, _)| names.contains(word))
        }) {
            return Err(map.refusal_problem(&body, refusal));
        }
        // A slot read less often than it is written stands somewhere a value
        // does not: in a comment (which does nothing), or in text or a name.
        for (index, occurrence) in occurrences.iter().enumerate() {
            if reads[occurrence.slot] == occurrences.iter().filter(|other| other.slot == occurrence.slot).count() {
                continue;
            }
            let variant = factory_of(&render(parts, Some(index)), &names);
            if !same_script(&factory, &variant) && !reads_alternative(&variant, &names, realm) {
                let name = &code[occurrence.start + 2..occurrence.end - 2];
                let message = format!(
                    "`{{{{{name}}}}}` can only stand where a value goes, not inside text, a regular expression or a name. To put it in text, join it: `'… ' + {{{{{name}}}}}`."
                );
                return Err(map.problem_in_code(message, occurrence.start, occurrence.end));
            }
        }
        match refusal {
            Some(refusal) => Err(map.refusal_problem(&body, &refusal)),
            None => Ok(factory),
        }
    }

    /// Whether the occurrence given another name (in `variant`) is read as a
    /// value.
    fn reads_alternative(variant: &str, names: &[String], realm: &Realm) -> bool {
        let mut with_alternative = names.to_vec();
        with_alternative.push(format!("{SLOT_PREFIX}alternative__"));
        let variant = variant.replacen(&format!("(function({})", names.join(", ")), &format!("(function({})", with_alternative.join(", ")), 1);
        matches!(police(&variant, &with_alternative, realm), Verdict::Checked { reads, .. } if reads.last() == Some(&1))
    }

    /// How a place in the compiled body maps back to the code.
    struct Map<'a> {
        code: &'a str,
        parts: &'a [Part],
    }

    impl Map<'_> {
        /// The offset in the code of the offset `at` in the body. A place inside a
        /// slot's name is the start of its `{{name}}`.
        fn to_code(&self, at: usize) -> usize {
            let (mut body, mut code) = (0, 0);
            for part in self.parts {
                let (in_body, in_code) = match part {
                    Part::Text(text) => (text.len(), text.len()),
                    Part::Slot(slot) => {
                        let rest = &self.code[code..];
                        let length = rest.find("}}").map_or(0, |end| end + 2);
                        let name = slot_name(*slot).len();
                        if at < body + name {
                            return code;
                        }
                        (name, length)
                    }
                };
                if at < body + in_body {
                    return code + (at - body);
                }
                body += in_body;
                code += in_code;
            }
            code.min(self.code.len())
        }

        /// The offset in the code of the end offset `at` in the body. An end
        /// inside or at the end of a slot's name is the end of its `{{name}}`.
        fn to_code_end(&self, at: usize) -> usize {
            let (mut body, mut code) = (0, 0);
            for part in self.parts {
                let (in_body, in_code) = match part {
                    Part::Text(text) => (text.len(), text.len()),
                    Part::Slot(slot) => {
                        let length = self.code[code..].find("}}").map_or(0, |end| end + 2);
                        let name = slot_name(*slot).len();
                        if at > body && at <= body + name {
                            return code + length;
                        }
                        (name, length)
                    }
                };
                if at <= body + in_body {
                    return code + (at - body);
                }
                body += in_body;
                code += in_code;
            }
            code.min(self.code.len())
        }

        fn problem_in_code(&self, message: String, start: usize, end: usize) -> FunctionCodeProblem {
            let (start_line, start_column) = line_and_column(self.code, start);
            let end = if end > start { end } else { line_end(self.code, start) };
            let (end_line, end_column) = line_and_column(self.code, end);
            let message = slot_names_as_written(&message, self.code, self.parts);
            FunctionCodeProblem { message, start_line, start_column, end_line, end_column }
        }

        fn refusal_problem(&self, body: &str, refusal: &Refusal) -> FunctionCodeProblem {
            let found = refusal.at.as_ref().and_then(|(word, nth)| {
                let all: Vec<(usize, usize)> = words(body).into_iter().filter(|(start, end)| &body[*start..*end] == word).collect();
                all.get(*nth).or(all.first()).copied()
            });
            let (start, end) = found.map_or((0, 0), |(start, end)| (self.to_code(start), self.to_code_end(end)));
            let end = if found.is_some() && end <= start { start + 1 } else { end };
            self.problem_in_code(refusal.message.clone(), start, if found.is_some() { end.min(self.code.len()) } else { 0 })
        }

        fn parse_problem(&self, body: &str, error: &ParseError) -> FunctionCodeProblem {
            let (message, position) = parse_message(error);
            // The body starts on the compiled text's second line.
            let at = position.map_or(body.len(), |(line, column)| offset_of(body, line.saturating_sub(1), column));
            if at >= body.trim_end().len() {
                // Past the code's end: what the parser found is the node's own
                // closing text.
                let end = self.code.trim_end().len();
                let start = self.code[..end].char_indices().next_back().map_or(0, |(at, _)| at);
                let message = "The code ends too early: a bracket, a brace or a quote is left open.".to_string();
                return self.problem_in_code(message, start, end.max(start + usize::from(end > start)));
            }
            let at = self.to_code(at);
            let end = self.code[at..].chars().next().map_or(at, |next| at + next.len_utf8());
            self.problem_in_code(message, at, end)
        }
    }

    /// What to say about a syntax error, and the line and column it names.
    fn parse_message(error: &ParseError) -> (String, Option<(u32, u32)>) {
        let at = |position: boa_engine::ast::Position| Some((position.line_number(), position.column_number()));
        match error {
            ParseError::Expected { expected, found, span, .. } => (
                format!("Syntax error: expected {} but found `{found}`.", expected.iter().map(|token| format!("`{token}`")).collect::<Vec<_>>().join(" or ")),
                at(span.start()),
            ),
            ParseError::Unexpected { found, span, message } => {
                let detail = if message.is_empty() { String::new() } else { format!(" ({message})") };
                (format!("Syntax error: unexpected `{found}`{detail}."), at(span.start()))
            }
            ParseError::General { message, position } => (format!("Syntax error: {message}."), at(*position)),
            ParseError::Lex { err } => match err {
                boa_engine::parser::lexer::Error::Syntax(message, position) => (format!("Syntax error: {message}."), at(*position)),
                boa_engine::parser::lexer::Error::IO(_) => ("Syntax error.".to_string(), None),
            },
            ParseError::AbruptEnd => ("The code ends too early: a bracket, a brace or a quote is left open.".to_string(), None),
        }
    }

    /// Each slot's compiled name in `message` as the code writes it.
    fn slot_names_as_written(message: &str, code: &str, parts: &[Part]) -> String {
        let mut message = message.to_string();
        let mut at = 0;
        for part in parts {
            match part {
                Part::Text(text) => at += text.len(),
                Part::Slot(slot) => {
                    let length = code[at..].find("}}").map_or(0, |end| end + 2);
                    message = message.replace(&slot_name(*slot), &code[at..at + length]);
                    at += length;
                }
            }
        }
        message
    }

    /// The byte offset of the 1-based `line` and `column` in `text`.
    fn offset_of(text: &str, line: u32, column: u32) -> usize {
        let mut offset = 0;
        for _ in 1..line {
            match text[offset..].find('\n') {
                Some(end) => offset += end + 1,
                None => return text.len(),
            }
        }
        let line_text = &text[offset..];
        let line_text = &line_text[..line_text.find('\n').unwrap_or(line_text.len())];
        offset + line_text.char_indices().nth(column.saturating_sub(1) as usize).map_or(line_text.len(), |(at, _)| at)
    }

    /// The 1-based line and column of the byte offset `at` in `text`.
    fn line_and_column(text: &str, at: usize) -> (u32, u32) {
        let at = at.min(text.len());
        let before = &text[..at];
        let line = before.matches('\n').count() + 1;
        let column = before[before.rfind('\n').map_or(0, |end| end + 1)..].chars().count() + 1;
        (u32::try_from(line).unwrap_or(u32::MAX), u32::try_from(column).unwrap_or(u32::MAX))
    }

    /// The offset of the end of the line `at` is on.
    fn line_end(text: &str, at: usize) -> usize {
        let at = at.min(text.len());
        at + text[at..].find('\n').unwrap_or(text.len() - at)
    }

    /// The words of `code` — names and keywords — outside comments, strings,
    /// template text and regular expressions, as byte ranges. A heuristic, good
    /// enough to point at a word: `/` starts a regular expression unless it
    /// follows a value.
    pub(super) fn words(code: &str) -> Vec<(usize, usize)> {
        let bytes = code.as_bytes();
        let mut found = Vec::new();
        // Open template literals: the depth of `{` within each `${`.
        let mut templates: Vec<usize> = Vec::new();
        let mut after_value = false;
        let mut at = 0;
        let word_byte = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'$' || byte >= 0x80;
        while at < bytes.len() {
            let byte = bytes[at];
            match byte {
                b'/' if bytes.get(at + 1) == Some(&b'/') => {
                    at += code[at..].find('\n').unwrap_or(code.len() - at);
                }
                b'/' if bytes.get(at + 1) == Some(&b'*') => {
                    at = code[at + 2..].find("*/").map_or(code.len(), |end| at + 2 + end + 2);
                }
                b'/' if !after_value => {
                    at += 1;
                    let mut class = false;
                    while at < bytes.len() && bytes[at] != b'\n' {
                        match bytes[at] {
                            b'\\' => at += 1,
                            b'[' => class = true,
                            b']' => class = false,
                            b'/' if !class => break,
                            _ => {}
                        }
                        at += 1;
                    }
                    at += 1;
                    while at < bytes.len() && word_byte(bytes[at]) {
                        at += 1;
                    }
                    after_value = true;
                }
                b'\'' | b'"' => {
                    at += 1;
                    while at < bytes.len() && bytes[at] != byte && bytes[at] != b'\n' {
                        at += if bytes[at] == b'\\' { 2 } else { 1 };
                    }
                    at += 1;
                    after_value = true;
                }
                b'`' => {
                    let open = templates.len();
                    at = template_text(bytes, at + 1, &mut templates);
                    after_value = templates.len() == open;
                }
                b'}' if templates.last() == Some(&0) => {
                    templates.pop();
                    let open = templates.len();
                    at = template_text(bytes, at + 1, &mut templates);
                    after_value = templates.len() == open;
                }
                b'{' => {
                    if let Some(depth) = templates.last_mut() {
                        *depth += 1;
                    }
                    at += 1;
                    after_value = false;
                }
                b'}' => {
                    if let Some(depth) = templates.last_mut() {
                        *depth -= 1;
                    }
                    at += 1;
                    after_value = true;
                }
                byte if word_byte(byte) => {
                    let start = at;
                    while at < bytes.len() && word_byte(bytes[at]) {
                        at += 1;
                    }
                    let word = &code[start..at];
                    if !byte.is_ascii_digit() {
                        found.push((start, at));
                    }
                    after_value = !matches!(
                        word,
                        "return" | "typeof" | "case" | "do" | "else" | "in" | "of" | "new" | "delete" | "void" | "throw" | "instanceof" | "yield" | "await"
                    );
                }
                b')' | b']' => {
                    at += 1;
                    after_value = true;
                }
                byte if byte.is_ascii_whitespace() => at += 1,
                _ => {
                    at += 1;
                    after_value = false;
                }
            }
        }
        found
    }

    /// Skip template text from `at` to its end (a closing `` ` ``) or to a `${`,
    /// which opens an expression. Gives the offset after what it skipped.
    fn template_text(bytes: &[u8], mut at: usize, templates: &mut Vec<usize>) -> usize {
        while at < bytes.len() {
            match bytes[at] {
                b'\\' => at += 2,
                b'`' => return at + 1,
                b'$' if bytes.get(at + 1) == Some(&b'{') => {
                    templates.push(0);
                    return at + 2;
                }
                _ => at += 1,
            }
        }
        at
    }
}

#[cfg(test)]
mod tests {
    use super::police::{built_ins, DATE_METHODS, RECEIVERS};
    use super::*;
    use boa_engine::property::PropertyDescriptor;

    fn node(code: &str) -> Script {
        Script::new(code)
    }

    /// What `run` says when the code does not run at all.
    const DID_NOT_RUN: &str = "did not run";

    /// What one trigger of `function` on `input` leaves as the node's value, or
    /// the error it logs.
    fn trigger(function: &mut Script, input: impl Into<ComponentValue>) -> Result<ComponentValue, String> {
        match function.run_js(&input.into()) {
            Some(result) => result.map(|value| js_value_to_component_value(&value)).map_err(|e| e.to_string()),
            None => Err(DID_NOT_RUN.to_string()),
        }
    }

    /// What each of `inputs` gives, in turn, on one node.
    fn triggers<const N: usize>(code: &str, inputs: [f64; N]) -> [Result<ComponentValue, String>; N] {
        let mut function = node(code);
        inputs.map(|input| trigger(&mut function, input))
    }

    fn number(n: f64) -> Result<ComponentValue, String> {
        Ok(ComponentValue::Number(n))
    }

    fn text(s: &str) -> Result<ComponentValue, String> {
        Ok(ComponentValue::String(s.to_string()))
    }

    fn is_policed(code: &str) -> bool {
        check_function_code(code).is_none()
    }

    /// Why `code` is refused; panics when it is not.
    fn refusal(code: &str) -> FunctionCodeProblem {
        check_function_code(code).unwrap_or_else(|| panic!("should be refused: {code}"))
    }

    /// The engine as it was before a trigger: every built-in's prototype,
    /// extensibility and properties.
    struct Snapshot(Vec<BuiltIn>);

    /// A built-in, with its prototype, whether it can be extended, and its
    /// properties.
    type BuiltIn = (JsObject, Option<JsObject>, bool, Vec<(PropertyKey, PropertyDescriptor)>);

    impl Snapshot {
        fn take(context: &mut Context) -> Self {
            let objects = built_ins(context).expect("the built-ins");
            Self(
                objects
                    .into_iter()
                    .map(|object| {
                        let properties = Self::properties(&object, context);
                        let extensible = object.is_extensible(context).expect("extensible");
                        (object.clone(), object.prototype(), extensible, properties)
                    })
                    .collect(),
            )
        }

        fn properties(object: &JsObject, context: &mut Context) -> Vec<(PropertyKey, PropertyDescriptor)> {
            let keys = object.own_property_keys(context).expect("keys");
            keys.into_iter()
                .map(|key| {
                    let property = object.borrow().properties().get(&key).expect("an own key");
                    (key, property)
                })
                .collect()
        }

        /// What is not as it was, one line per built-in.
        fn changes(&self, context: &mut Context) -> Vec<String> {
            let same = |a: Option<&JsValue>, b: Option<&JsValue>| match (a, b) {
                (None, None) => true,
                (Some(a), Some(b)) => JsValue::same_value(a, b),
                _ => false,
            };
            let mut changes = Vec::new();
            for (index, (object, prototype, extensible, properties)) in self.0.iter().enumerate() {
                let now = Self::properties(object, context);
                let same_properties = now.len() == properties.len()
                    && now.iter().zip(properties).all(|((key, now), (was_key, was))| {
                        key == was_key
                            && same(now.value(), was.value())
                            && same(now.get(), was.get())
                            && same(now.set(), was.set())
                            && now.writable() == was.writable()
                            && now.enumerable() == was.enumerable()
                            && now.configurable() == was.configurable()
                    });
                if !same_properties
                    || object.prototype() != *prototype
                    || object.is_extensible(context).expect("extensible") != *extensible
                {
                    let keys: Vec<String> = now.iter().map(|(key, _)| key.to_string()).collect();
                    changes.push(format!("built-in {index} changed; its keys are now {keys:?}"));
                }
            }
            changes
        }
    }

    // ---------------------------------------------------------------------------
    // Code that could reach what the engine had is refused, and never runs.
    // ---------------------------------------------------------------------------

    /// Code that, run, would leave something of one trigger for the next.
    const LEAKY: &[&str] = &[
        "var seen = typeof leaked; leaked = input; return seen;",
        "globalThis.other = 1; return typeof other;",
        "if (input === 1) { JSON = null; return 1; } return { a: input };",
        "if (input === 1) { Number = isNaN = String = null; return 1; } return toNumber('5');",
        "Math.n = (Math.n || 0) + 1; return Math.n;",
        "Math.h = (Math.h || '') + 'x'.repeat(1000000); return Math.h.length;",
        "var f = [].map; f.n = (f.n || 0) + 1; return f.n;",
        "Array.prototype.twice = function() { return this.length * 2; }; return [1, 2].twice();",
        "Object.freeze(Math); return 1;",
        "Object.setPrototypeOf(JSON, null); return 1;",
        "delete Math.max; return 1;",
        "if (input === 1) { toNumber = function() { return 99; }; } return toNumber('5');",
        "Object.defineProperty(globalThis, 'keep', { value: 7, configurable: false }); return typeof keep;",
        "var s = Symbol.for('s'); globalThis[s] = (globalThis[s] || 0) + 1; return globalThis[s];",
        "Promise.resolve().then(function() { Array.prototype.late = 1; }); return typeof [].late;",
    ];

    #[test]
    fn refused_code_never_runs() {
        for code in LEAKY {
            let problem = refusal(code);
            assert!(!problem.message.is_empty(), "{code}");
            let mut function = node(code);
            for input in [1.0, 2.0] {
                assert_eq!(trigger(&mut function, input), Err(DID_NOT_RUN.to_string()), "{code}");
            }
            assert!(function.engine.is_none(), "no engine: {code}");
        }
    }

    #[test]
    fn code_that_closes_its_function_is_refused() {
        for code in [
            "return 0;\n}); let leak = 0; (function(input) {\nleak += 1; return leak + {{k}};",
            "return 1;\n}, function(input) {\nreturn 2;",
            "return 1;\n}; }); (function() { return function(input) {\nreturn 2;",
        ] {
            let problem = check_function_code(code).unwrap_or_else(|| panic!("{code}"));
            assert!(problem.message.contains("closes its function") || problem.message.contains("Syntax"), "{code}: {problem}");
            let mut function = node(code);
            function.set_variable("k", ComponentValue::Number(0.0));
            assert_eq!(trigger(&mut function, 0.0), Err(DID_NOT_RUN.to_string()));
        }
        assert!(check_function_code("return 1;\n}\nfunction other(input) {").is_some());
    }

    /// A refusal names the construct, the line, and what to use instead.
    #[test]
    fn a_refusal_says_what_and_where() {
        type Range = (u32, u32, u32, u32);
        let cases: &[(&str, &str, Range)] = &[
            ("const a = 1;\nreturn globalThis;", "`globalThis` isn't available", (2, 8, 2, 18)),
            ("return new WeakMap();", "Use a `Map` instead", (1, 12, 1, 19)),
            ("const x = {};\nx.y = 1;\nreturn Symbol('k');", "Use a string as the key", (3, 8, 3, 14)),
            ("return foo + 1;", "`foo` isn't declared", (1, 8, 1, 11)),
            ("let k = 'a';\nreturn input[k];", "must be a number", (2, 14, 2, 15)),
            ("return input.constructor;", "`.constructor` reaches a built-in", (1, 14, 1, 25)),
            ("return Object.freeze({});", "`Object.freeze` isn't available", (1, 8, 1, 14)),
            ("{{k}} = 1; return 0;", "`{{k}}` is an input", (1, 1, 1, 6)),
            ("return 'k is {{k}}';", "can only stand where a value goes", (1, 14, 1, 19)),
            ("return { {{k}} };", "doesn't name the property", (1, 10, 1, 15)),
            ("const s = String;\nreturn s(1);", "`String` can only be called", (1, 11, 1, 17)),
            ("return Date();", "needs `new`", (1, 8, 1, 12)),
            ("const Math = 1; return Math;", "`Math` is a built-in name", (1, 7, 1, 11)),
            ("async function f() {} return 1;", "`async` and `await`", (1, 1, 1, 6)),
            ("return (1 + ;", "Syntax error", (1, 13, 1, 14)),
            ("return [1, 2", "ends too early", (1, 12, 1, 13)),
            ("return 'open;", "ends too early", (1, 13, 1, 14)),
            ("// {{gone}} in a comment\nreturn 1 + 'globalThis' + /* globalThis */ globalThis;", "`globalThis`", (2, 44, 2, 54)),
            ("const t = `${input}`;\nconst r = /globalThis/;\nreturn t + r + eval('1');", "`eval` isn't available", (3, 16, 3, 20)),
        ];
        for (code, says, (start_line, start_column, end_line, end_column)) in cases {
            let problem = refusal(code);
            assert!(problem.message.contains(says), "{code}: {problem}");
            assert_eq!(
                (problem.start_line, problem.start_column, problem.end_line, problem.end_column),
                (*start_line, *start_column, *end_line, *end_column),
                "{code}: {problem}"
            );
            assert!(!problem.message.contains("__mf_slot_"), "{code}: {problem}");
        }
    }

    /// A refused node says why on its badge; a node that runs clears it.
    #[test]
    fn a_refused_node_reports_why() {
        let problem = refusal("return globalThis;");
        assert_eq!(problem.to_string(), format!("Line 1: {}", problem.message));
    }

    // ---------------------------------------------------------------------------
    // Which code runs.
    // ---------------------------------------------------------------------------

    /// Code that runs: it cannot change what the engine had.
    const POLICED: &[&str] = &[
        "return input * 2;",
        "// Transform the input value and return the result\nconst value = input;\nreturn value;",
        "return toNumber(input) > 5 ? 1 : 0;",
        "return Math.round(input / 10) * 10;",
        "var s = toString(input); return s.toUpperCase() + '!';",
        "var sum = 0; for (var i = 0; i < 3; i++) { sum += [1, 2, input][i]; } return sum;",
        "return [1, 2, input].map(function(x) { return x * 2; });",
        "return [1, 2, input].filter(x => x > 1).reduce((a, b) => a + b, 0);",
        "return { r: 255, g: input, b: 0, a: 1 };",
        "var o = { count: 0 }; o.count += input; o['k' + input] = 1; delete o.count; return JSON.stringify(o);",
        "try { return JSON.parse('{\"a\":' + input + '}').a; } catch (e) { return e.message; }",
        "if (!isValid(input)) { throw new Error('bad'); } return ensureRange(input, 0, 10, 5);",
        "return `v=${input}`;",
        "return oneOf(input, [1, 2, 3], 0);",
        "let out = []; for (const v of [input, 2]) { out.push(v + 1); } return out;",
        "return input % 2 === 0 ? 'even' : 'odd';",
        "switch (input) { case 1: return 'a'; default: return 'b'; }",
        "var f = arguments.callee; f.n = (f.n || 0) + 1; return f.n;",
        "var a = [3, 1, 2]; a.sort(); return a[a.length - 1] + Math.max(input, 1);",
        "return String(input).split('').reverse().join('');",
        "return { toJSON: function() { return input + 1; } };",
        "return /1+/.test(String(input)) ? 1 : 0;",
        "return typeof input === 'number' && !isNaN(input) ? input.toFixed(2) : 'x';",
        "return Number.isInteger(input) ? Number.MAX_SAFE_INTEGER : Math.PI;",
        "return Object.keys({ a: 1, b: input }).length;",
        "var c = 0; while (c < 10) { c++; } return c + (typeof nothing === 'undefined' ? 1 : 0);",
        "function double(x) { return x * 2; } var i; i = 1; return double([input, 4][i]);",
        // Changes that stay on what the call made.
        "var a = []; a.constructor = function() { return a; }; return a.map(function(x) { return x; }).length;",
        "var o = {}; o.__proto__ = [input]; o.toString = function() { return 'x'; }; return '' + o + o.length;",
        "var e = new Error('m'); e.name = 'N'; e.message = 'x' + input; return String(e);",
        "var a = [1, 2, 3]; a.length = 0; a[5] = input; delete a[5]; return a.length;",
        "function F() {} F.prototype = {}; F.x = 1; F.toString = null; return typeof F;",
        "var o = { valueOf: function() { return 3; } }; return o * 2 + [1, 2].indexOf(2);",
        "var re = /1/g; re.lastIndex = 1; return ('11' + input).replace(re, function(m) { return m + '!'; });",
        "var args = arguments; args[0] = 5; args.length = 0; return input;",
        "var s = 'abc'; s.foo = 1; var n = 5; n.constructor = 2; return s.length + n;",
        // `this`: the call's own object, or what a function is called on, or
        // `undefined` — never the global object, for all code is strict.
        "return (function() { return this; })();",
        "return ({ get x() { return this; } }).x;",
        "function f() { return this; } return f() === undefined;",
        "return this;",
        "this.n = (this.n || 0) + input; return this.n;",
        "const f = () => this; return f() === this;",
        "'use strict'; function f() { return this; } return f() === undefined;",
        "return [1, 2].map(function(x) { 'use strict'; return this === undefined ? x : 0; });",
        // Destructuring.
        "var { a } = input; return a;",
        "var [a] = [input]; return a;",
        "[input.x] = [1]; return 1;",
        "const { r = 0, g: green = 0, ...rest } = { r: input, g: 2, b: 3 }; return r + green + rest.b;",
        "const [x, , z = 5, ...more] = [input, 0]; return x + z + more.length;",
        "let a = 1, b = 2; [a, b] = [b, a]; ({ a, b } = { a: a * 10, b }); return a + b;",
        "const o = {}; [o.x, o['y']] = [input, 2]; ({ z: o.z } = { z: 3 }); return o.x + o.y + o.z;",
        "for (const [k, v] of Object.entries({ a: input })) { return k + v; } return '';",
        "for (const { length } of ['ab', 'c']) { return length; } return 0;",
        "let k; for ([k] of [['x']]) {} return k;",
        "function f({ a, b: [c] = [2] } = {}) { return a + c; } return f({ a: input });",
        "const g = ({ x }, [y]) => x + y; return g({ x: 1 }, [input]);",
        "try { throw new Error('m'); } catch ({ message }) { return message; }",
        "const { 0: first, [1]: second } = [input, 2]; return first + second;",
        "const { length } = 'abc'; return length;",
        // Optional chaining.
        "return input?.x;",
        "return input?.toFixed?.(1) ?? 'none';",
        "const o = { f: () => input }; return o?.f?.() + (o.g?.() ?? 0) + (o?.['a'] ?? 1);",
        "return [input]?.map(x => x + 1)?.[0];",
        // Classes the code declares.
        "class A {} return 1;",
        "class A { constructor(x) { this.x = x; } get twice() { return this.x * 2; } set twice(v) { this.x = v / 2; } m() { return this.x; } } const a = new A(input); a.twice = 8; return a.m() + a.twice;",
        "class C { static n = 0; static { C.n += 1; } #p = 1; static #q = 2; #m() { return this.#p; } get p() { return this.#m() + C.#q; } has(o) { return #p in o; } } return new C().p + C.n + new C().has({});",
        "class C { f = () => this; static s = this; static of(x) { return x; } } const c = new C(); return (c.f() === c) + (C.s === C) + C.of(1);",
        "const K = class Named { who() { return typeof Named; } }; return new K().who();",
        "class P { [`k${1}`]() { return 1; } } return new P().k1();",
        "function F(x) { return { x }; } return new F(input).x;",
        // Only a constructor holds a built-in under `prototype`, and no value is one.
        "class A { static m() { return this.prototype; } } A.prototype.x = 1; return A.m().x + typeof (() => 0).prototype;",
        "function F() {} F.prototype.y = input; return new F().y;",
        "return new input();",
        // Dates.
        "return new Date();",
        "const d = new Date(2020, 1, 2); d.setHours(3); return d.getFullYear() + d.getHours() + d.toISOString().length;",
        "return Date.UTC(2020, 0, 1) - Date.parse('2020-01-01T00:00:00Z') + new Date(0).getTime();",
        "const d = new Date(0); d.getTime = () => 5; return d.getTime() + JSON.stringify({ d: new Date(0) }).length;",
        // A `const` arrow function called only by name, with numbers.
        "const u16 = (lo, hi) => [1, 2, 3, 4][lo] + [1, 2, 3, 4][hi] * 256; return u16(0, 1) + u16(2, 3);",
        "const at = (i) => input[i]; return at(0) + at(1 + 1) + at();",
        // The `function/trigger_modern` bench.
        "class Scale { constructor(k) { this.k = k; } scale(v) { return v * this.k; } } \
         const { k = 2 } = { k: new Date(0).getTime() + 2 }; \
         const [value] = [input]; return new Scale(k).scale(value ?? 0);",
    ];

    /// Code that reaches for what an engine had before the call, or that the
    /// checker cannot follow: each is refused, with a reason.
    const NOT_POLICED: &[&str] = &[
        "JSON = null; return 1;",
        "x = 1; return 1;",
        "undefined = 1; return 1;",
        "NaN++; return 1;",
        "Math.h = 1; return 1;",
        "Math.max.n = 1; return 1;",
        "delete Math.max; return 1;",
        "delete Math; return 1;",
        "globalThis.x = 1; return 1;",
        "Object.defineProperty(Math, 'x', { value: 1 }); return 1;",
        "Object.freeze(Math); return 1;",
        "Object.assign(Math, { h: 1 }); return 1;",
        "Object.assign([].constructor, { h: 1 }); return 1;",
        "Object.entries(Math); return 1;",
        "var M = Math; M.h = 1; return 1;",
        "var M = [Math][0]; M.h = 1; return 1;",
        "[].constructor.prototype.x = 1; return 1;",
        "({}).__proto__.x = 1; return 1;",
        "(1).__proto__.x = 1; return 1;",
        "[]['__proto__'].x = 1; return 1;",
        "[]['con' + 'structor'].x = 1; return 1;",
        "var p = 'constructor'; [][p].x = 1; return 1;",
        "return input[input];",
        "for (var k in input) { return input[k]; } return 0;",
        "var i = 0; i = 'constructor'; return [][i];",
        "var i = 0; i += 'x'; return [][i];",
        "var i; i ||= 'constructor'; return [][i];",
        "var i = 0; function f(i) { return [][i]; } return f('constructor');",
        "var i = 0; for (i in { constructor: 1 }) {} return [][i];",
        "var i = 0; var j = i; j = 'constructor'; i = j; return [][i];",
        "(0, eval)('1'); return 1;",
        "eval('1'); return 1;",
        "return Function('return this')();",
        "return new Function('return 1')();",
        "return input.constructor('return this')();",
        "return input.toString.constructor('return this')();",
        "var Math = 1; return 1;",
        "{ let constructor = 1; } constructor.x = 1; return 1;",
        "function toString() {} return 1;",
        "try {} catch (hasOwnProperty) {} return 1;",
        "[].map.n = 1; return 1;",
        "var f = [].push; f.n = 1; return 1;",
        "var f = ([].map ||= 0); f.n = 1; return 1;",
        "var f = ([].map ??= 0); f.n = 1; return 1;",
        "toNumber.n = 1; return 1;",
        "JSON.stringify.n = 1; return 1;",
        "return Math.max;",
        "return isNaN;",
        "return [1].map(String);",
        "String.prototype.x = 1; return 1;",
        "Array.prototype.push.call(Math, 1); return 1;",
        "return input.valueOf.call(1);",
        "try { null.x; } catch (e) { e.constructor.prototype.x = 1; } return 1;",
        "return Symbol.iterator;",
        "with ({}) {} return 1;",
        "function* g() {} return 1;",
        "async function f() {} return 1;",
        "return (async () => 1)();",
        "function tag() {} return tag`x`;",
        "return typeof Reflect.ownKeys;",
        "return Math['max'].name;",
        "return Object['keys'];",
        "return Math[0, 'max'];",
        "label: for (;;) { break label; } return super.x;",
        "return import('x');",
        "return new.target;",
        "return __mf_slot_0__;",
        // `this` where it is the global object: a sloppy function called on
        // nothing, and an arrow function in one.
        // `this` (the call's object) reaching a built-in.
        "return this.constructor;",
        "return this.__proto__;",
        "this.constructor.prototype.x = 1; return 1;",
        "const { constructor: C } = this; return C;",
        // Destructuring that reads what a read may not.
        "const { constructor } = []; return 1;",
        "const { constructor: F } = () => 0; return F('return this')();",
        "const { __proto__: p } = {}; p.x = 1; return 1;",
        "const { map } = []; map.n = 1; return 1;",
        "const { toFixed } = 5; return toFixed;",
        "const { ['con' + 'structor']: C } = []; return C;",
        "const k = 'constructor'; const { [k]: C } = []; return C;",
        "var i = 0; [i] = ['constructor']; return [][i];",
        "var i = 0; ({ i } = { i: 'constructor' }); return [][i];",
        "var i = 0; for ([i] of [['constructor']]) {} return [][i];",
        "var i = 0; for ({ i } of [{ i: 'constructor' }]) {} return [][i];",
        "const { a = Math } = {}; a.h = 1; return 1;",
        "const { a = [].constructor } = {}; return a;",
        "const [a = ({}).__proto__] = []; a.x = 1; return 1;",
        "function f({ a } = Math) { return a; } return f();",
        "[Math.h] = [1]; return 1;",
        "({ x: Math.h } = { x: 1 }); return 1;",
        "[[].constructor.prototype.x] = [1]; return 1;",
        "({ a: ({}).__proto__.x } = { a: 1 }); return 1;",
        "const [{ constructor: C }] = [[]]; return C;",
        "const { a: { constructor: C } } = { a: {} }; return C;",
        // Optional chains that read what a read may not.
        "return input?.constructor;",
        "return []?.constructor?.('x');",
        "return ({})?.__proto__;",
        "return Math?.max(1);",
        "return [].map?.(x => x);",
        "return [input]?.map;",
        "return input?.toString.constructor('return this')();",
        // Classes that reach a built-in.
        "class A extends Array {} return 1;",
        "class A { m() { return super.constructor; } } return 1;",
        "class A { static m() { return this.constructor; } } return A.m();",
        "class A { static s = Math; } return 1;",
        "class A { static { Math.h = 1; } } return 1;",
        "class A { *g() {} } return 1;",
        "class A { async m() {} } return 1;",
        "class A { [Symbol.iterator]() {} } return 1;",
        "class A { m() { return eval('1'); } } return new A().m();",
        "class Math {} return 1;",
        // `new` of what is not the code's own.
        "return new Function('return this')();",
        "return new ([].constructor)();",
        "return new (Math.max)();",
        "return new globalThis.Date();",
        // Dates reaching a built-in.
        "Date.now = () => 0; return 1;",
        "Date.prototype.getTime = () => 0; return 1;",
        "new Date().__proto__.getTime = null; return 1;",
        "new Date().constructor.now = null; return 1;",
        "return new Date().getTime;",
        "const { getTime } = new Date(); return getTime;",
        "return Date['now'];",
        // A `const` arrow function whose parameter can be text.
        "const at = (i) => [][i]; return at('constructor');",
        "const at = (i) => [][i]; return ['constructor'].map(at);",
        "const at = (i) => [][i]; const f = at; return f('constructor');",
        "const at = (i) => [][i]; return at(...['constructor']);",
        "const at = (i) => [][i]; return at(input);",
        "const at = (i = 'constructor') => [][i]; return at();",
        "const at = (i) => { i = 'constructor'; return [][i]; }; return at(0);",
        "const at = (i) => { for (i in { constructor: 1 }) {} return [][i]; }; return at(0);",
        "const at = (i) => { [i] = ['constructor']; return [][i]; }; return at(0);",
        "const at = (i) => [][i]; { const at = 0; } return at('constructor');",
        "var at = (i) => [][i]; return at('constructor');",
        "const at = (i) => [][i]; const i = 'constructor'; return at(0) + i;",
        "const at = function(i) { return [][i]; }; return at(0);",
        "const at = (i) => [][i]; return at({ toString() { return 'constructor'; } });",
        // ... or that an assignment's value hands on under another name.
        "const f = (k) => ({})[k]; const g = (f ??= 0); return g('constructor');",
        "const f = (k) => ({})[k]; const g = (f ||= 0); return g('__proto__');",
        "const f = (k) => ({})[k]; const g = (f &&= f); return g('constructor');",
        "const f = (k) => ({})[k]; const h = () => (f ||= 0); return h()('constructor');",
        "const f = (k) => ({})[k]; return [f ??= 0][0]('constructor');",
        "const f = (k) => ({})[k]; let g; g ||= (f ||= 0); return g('constructor');",
        "const f = (k) => ({})[k]; return (0, f ??= 0)('constructor');",
        "const f = (k) => ({})[k]; return (input ? (f ??= 0) : f)('constructor');",
        "const f = (k) => ({})[k]; return [...[f ??= 0]][0]('constructor');",
        "const f = (k) => ({})[k]; return `${(f ??= 0)('constructor')}`;",
        "const f = (k) => ({})[k]; const o = { g: f ??= 0 }; return o.g('constructor');",
        "const f = (k) => ({})[k]; function h(g = (f ??= 0)) { return g('constructor'); } return h();",
        "const f = (k) => ({})[k]; class C { g = (f ??= 0); } return new C().g('constructor');",
        "const f = (k) => ({})[k]; let g; g = f; return g('constructor');",
        "const f = (k) => ({})[k]; let g = 0; [g = f] = []; return g('constructor');",
        "const f = (k) => ({})[k]; f++; return f('constructor');",
        "const f = (k) => ({})[k]; f += ''; return 1;",
        // A method named as a function's own method is read as that method.
        "class S { apply(v) { return v; } } return new S().apply(1);",
        // Still out of reach.
        "return Object.getPrototypeOf(new Date());",
        "return new WeakMap();",
        "return new Map().constructor;",
        "const m = new Map(); return m.get;",
        "class A extends Array {} return new A();",
        "class A extends Object {} return new A();",
        "class A extends Map {} return new A();",
        "class A {} class B extends A { m() { return super.constructor; } } return new B().m();",
        "class A {} class B extends A { static m() { return super.constructor; } } return B.m();",
        "class A {} class B extends A { m() { return super['constructor']; } } return new B().m();",
    ];

    /// Maps, sets, `this` in any function, and classes that extend the code's
    /// own: each one made anew by every trigger.
    const WIDENED: &[&str] = &[
        "const m = new Map([[1, 'a']]); m.set('k', input); return m.get('k') + m.size + (m.has(1) ? 1 : 0);",
        "const s = new Set([1, 2, 2]); s.add(input); s.delete(1); return s.size + [...s].length;",
        "const m = new Map(); m.set('a', 1); let t = 0; m.forEach((v, k) => { t += v; }); for (const [k, v] of m) { t += v; } return t + [...m.keys()].length;",
        "const s = new Set(); s.add(1); s.clear(); return s.size;",
        "const counts = new Map(); for (const w of 'a b a'.split(' ')) { counts.set(w, (counts.get(w) ?? 0) + 1); } return Object.fromEntries(counts);",
        "class A { constructor(x) { this.x = x; } get double() { return this.x * 2; } } \
         class B extends A { constructor(x) { super(x + 1); this.y = super.double; } m() { return super.double + this.y; } } \
         return new B(input).m();",
        "function Base() { this.k = 1; } class C extends Base { } return new C().k;",
        "class A { static make() { return new this(); } } class B extends A {} return B.make() instanceof B;",
        "const o = { n: 1, get() { return this.n; } }; return o.get();",
        "function f() { return this; } return typeof f();",
        // `this` in a function called on nothing is `undefined`.
        "function f() { return this; } return f();",
        "var o = { m() { return this; } }; var m = o.m; return m();",
        "return [1].map(function() { return this; });",
        "function f() { return () => this; } return f()();",
        "return { toJSON: function() { return this; } };",
        "function f() { return class { [this.x]() {} }; } return f();",
        "return arguments.callee;",
    ];

    /// Every Function script the project ships or documents — the node's
    /// default code, the flow fixtures, the examples of `docs/FUNCTION_NODE.md`
    /// and the docs site — with the `{{var}}` names it has values for.
    const DOCUMENTED: &[(&str, &[&str])] = &[
        ("// Transform the input value and return the result\n// Use {{varName}} to reference connected handle values\nconst value = input;\nreturn value;", &[]),
        ("return {{count}} * {{gain}};", &["count", "gain"]),
        ("if (typeof input !== \"number\") return 0;\nreturn Math.min(Math.max(input, {{min}}), {{max}});", &["min", "max"]),
        ("const n = toNumber(input, -1);\nreturn n;", &[]),
        ("const s = toString(input);\nreturn s;", &[]),
        ("const b = toBool(input);\nreturn b;", &[]),
        ("const safe = ensureRange(input, 0, 255, 128);\nreturn safe;", &[]),
        ("const mode = oneOf(input, [\"on\", \"off\", \"blink\"], \"off\");\nreturn mode;", &[]),
        ("if (!isValid(input)) return {{fallback}};\nreturn ensureRange(input, {{min}}, {{max}});", &["fallback", "min", "max"]),
        ("return `Light: ${Math.round(toNumber(input))}`;", &[]),
        ("return toBool(input) ? 255 : 0;", &[]),
        ("return toString(input) === \"on\" ? 255 : 0;", &[]),
        ("if (typeof input !== \"number\") return 0;\nconst raw = input & ~0x0003;\nreturn -46.85 + (175.72 * raw) / 65536;", &[]),
        ("if (!Array.isArray(input)) return 0;\nreturn input[0] + input[1] * 256;", &[]),
        ("if (typeof input !== \"number\") return 0;\nconst raw = input & ~0x0003;\nreturn -6 + (125 * raw) / 65536;", &[]),
        ("if (!Array.isArray(input) || input.length < 8) return 0;\nconst u16 = (lo, hi) => input[lo] + input[hi] * 256;\nreturn { c: u16(0, 1), r: u16(2, 3), g: u16(4, 5), b: u16(6, 7) };", &[]),
        ("if (!Array.isArray(input) || input.length < 8) return 0;\nconst c = input[0] + input[1] * 256;\nconst r = input[2] + input[3] * 256;\nreturn c === 0 ? 0 : Math.round((r / c) * 255);", &[]),
        ("if (typeof input !== \"number\") return 0;\nreturn input / 1.2;", &[]),
        ("if (typeof input !== \"number\") return 0;\nreturn input / 10;", &[]),
        ("if (!Array.isArray(input) || input.length < 6) return 0;\nconst s16 = (hi, lo) => {\n  const v = (input[hi] << 8) | input[lo];\n  return v >= 0x8000 ? v - 0x10000 : v;\n};\nconst scale = 16384;\nreturn { x: s16(0, 1) / scale, y: s16(2, 3) / scale, z: s16(4, 5) / scale };", &[]),
        ("if (typeof input !== \"number\") return 0;\nreturn input >> 4;", &[]),
        ("return input;", &[]),
        ("var min = {{min}};\nvar max = {{max}};\nreturn Math.max(min, Math.min(max, input));", &["min", "max"]),
        ("return !input;", &[]),
        ("return (input / {{maxReading}}) * 100;", &["maxReading"]),
        ("return \"Value: \" + input.toFixed(2);", &[]),
        ("return (input - {{offset}}) > {{threshold}};", &["offset", "threshold"]),
        ("var clamped = Math.min(input, 1023);\nvar scaled = (clamped / {{range}}) * 100;\nreturn Math.round(scaled);", &["range"]),
    ];

    /// Scripts in the shape users write beyond the documented examples: modern
    /// syntax, a class, the clock.
    const IDIOMS: &[&str] = &[
        "const { r, g, b } = input; return (r + g + b) / 3;",
        "const [x = 0, y = 0, ...rest] = input; return { x, y, n: rest.length };",
        "const { a: { b = 1 } = {} } = input ?? {}; return b;",
        "let lo, hi; [lo, hi] = [input, 100]; return lo < hi;",
        "for (const [key, value] of Object.entries({ a: input, b: 2 })) { if (value > 1) return key; } return '';",
        "return input?.length ?? 0;",
        "return input?.map?.(v => v * 2) ?? [];",
        "const d = new Date(); return d.getHours() * 60 + d.getMinutes();",
        "return new Date(Date.now()).toISOString().slice(0, 10);",
        "class Avg { constructor(n) { this.n = n; } of(values) { return values.reduce((a, b) => a + b, 0) / this.n; } } return new Avg(2).of([input, 4]);",
        "class Counter { static made = 0; #count = 0; constructor() { Counter.made++; } add() { return ++this.#count; } } const c = new Counter(); c.add(); return c.add() + Counter.made;",
        "class P { x = input; get double() { return this.x * 2; } static of(x) { return new P(); } } return P.of().double;",
        "const seen = new Set(input); return seen.size;",
        "this.count = (this.count || 0) + 1; return this.count;",
        "const self = this; const f = () => self === this; return f();",
        "function scale({ value = 0, factor = 1 } = {}) { return value * factor; } return scale({ value: input, factor: 2 });",
        "const out = { ...{ a: 1 }, b: input }; return `${out.a}-${out.b}`;",
    ];

    /// Every documented script and idiom runs, and its slots are the names the
    /// editor makes inputs for.
    #[test]
    fn documented_and_idiomatic_scripts_run() {
        let documented: Vec<&str> =
            DOCUMENTED.iter().filter(|(code, _)| !is_policed(code)).map(|(code, _)| *code).collect();
        let idioms: Vec<&str> = IDIOMS.iter().copied().filter(|code| !is_policed(code)).collect();
        println!(
            "documented: {}/{} run; idioms: {}/{} run",
            DOCUMENTED.len() - documented.len(),
            DOCUMENTED.len(),
            IDIOMS.len() - idioms.len(),
            IDIOMS.len()
        );
        assert!(documented.is_empty(), "refused: {:#?}", documented.iter().map(|code| (code, refusal(code))).collect::<Vec<_>>());
        assert!(idioms.is_empty(), "refused: {:#?}", idioms.iter().map(|code| (code, refusal(code))).collect::<Vec<_>>());
        for (code, names) in DOCUMENTED {
            assert_eq!(super::template::variables(code), *names, "{code}");
        }
    }

    #[test]
    fn the_engine_the_checker_knows_is_the_engine_as_made() {
        assert!(realm().is_sound());
    }

    #[test]
    fn ordinary_code_keeps_its_engine() {
        for code in POLICED.iter().chain(WIDENED) {
            assert!(is_policed(code), "should be policed: {code}");
            let mut function = node(code);
            for input in [1.0, 2.0, 3.0] {
                let _ = trigger(&mut function, input);
            }
            assert_eq!(function.engine.as_ref().map(|engine| engine.calls), Some(3), "one engine: {code}");
        }
    }

    #[test]
    fn code_that_reaches_a_built_in_is_refused_with_a_reason() {
        let allowed: Vec<&&str> = NOT_POLICED.iter().filter(|code| is_policed(code)).collect();
        assert!(allowed.is_empty(), "not refused: {allowed:#?}");
        for code in NOT_POLICED {
            let problem = refusal(code);
            assert!(problem.message.len() > 10, "{code}: {problem}");
            assert!(!problem.message.contains("__mf_slot_") || code.contains("__mf_slot_"), "{code}: {problem}");
            let lines = u32::try_from(code.lines().count()).expect("lines");
            assert!(problem.start_line >= 1 && problem.end_line <= lines.max(1), "{code}: {problem:?}");
            let mut function = node(code);
            assert_eq!(trigger(&mut function, 1.0), Err(DID_NOT_RUN.to_string()), "{code}");
            assert!(function.engine.is_none(), "no engine: {code}");
        }
    }

    /// The proof's claim, checked on the engine itself: after policed code ran,
    /// every built-in — its properties, their values and attributes, its
    /// prototype, whether it can be extended — is as it was.
    #[test]
    fn policed_code_leaves_every_built_in_as_it_was() {
        for code in POLICED.iter().chain(WIDENED) {
            let template = Template::new(code, realm());
            let factory = template.factory().unwrap_or_else(|problem| panic!("{code}: {problem}"));
            let slots: Vec<&ComponentValue> = Vec::new();
            let mut engine = Engine::new();
            let before = Snapshot::take(&mut engine.context);
            for input in [0.0, 1.0, -3.5] {
                let _ = engine.call(factory, &slots, &ComponentValue::Number(input));
                let _ = engine.call(factory, &slots, &ComponentValue::String("12".to_string()));
            }
            assert!(!engine.is_spent(), "{code}");
            assert_eq!(before.changes(&mut engine.context), Vec::<String>::new(), "{code}");
        }
    }

    /// The proof reads "a name no built-in holds an object under gives a fresh
    /// object or a primitive". That also needs the objects the engine makes for
    /// the code to hold no built-in under such a name.
    #[test]
    fn nothing_the_engine_makes_hands_out_a_built_in_under_a_readable_name() {
        let made = r"(function() {
            class C { static s = 1; #p = 1; f = 2; get g() { return 1; } m() {} static n() {} }
            var args = function() { return arguments; };
            var strict = function() { 'use strict'; return arguments; };
            var caught = function(f) { try { f(); } catch (e) { return e; } };
            return [
                {}, [], function(){}, () => 0, /x/g, args(1), strict(1), new Error('e'), new Array(2),
                caught(function() { null.x; }), caught(function() { nope; }), caught(function() { JSON.parse('{'); }),
                caught(function() { 'x'.repeat(-1); }),
                [1][Symbol.iterator](), [1].entries(), 'a'[Symbol.iterator](), 'a'.matchAll(/a/g), [1].entries().next(),
                /x/.exec('x'), /(?<a>x)/d.exec('x'), 'a'.match(/a/g), 'a,b'.split(','), JSON.parse('{\x22a\x22:[1]}'),
                Object.entries({ a: 1 }), Object.fromEntries([['a', 1]]), Object.assign({}, { a: 1 }), Array.from('ab'),
                Array.of(1), [1].map(function(x) { return x; }), [[1]].flat(), { get a() { return 1; }, b() {} },
                C, new C(), C.prototype, new Date(0), (function() { var { ...r } = [1]; return r; })(),
                (function() { var [...r] = 'ab'; return r; })(),
                new Map([[1, {}]]), new Set([{}]), new Map([[1, 2]]).entries(), new Set([1]).values(),
                new Map([[1, 2]]).entries().next(), (function() { class D extends C {} return D; })(),
                (function() { class D extends C {} return new D(); })()
            ];
        })()";
        let mut engine = Engine::new();
        let standing = built_ins(&mut engine.context).expect("the built-ins");
        let made = engine.context.eval(Source::from_bytes(made.as_bytes())).expect("the values");
        let made = made.as_object().expect("an array").clone();
        let mut index = 0u32;
        while let Ok(JsValue::Object(object)) = made.get(index, &mut engine.context) {
            for (key, property) in Snapshot::properties(&object, &mut engine.context) {
                let name = match &key {
                    PropertyKey::String(name) => name.to_std_string_lossy(),
                    PropertyKey::Index(index) => index.get().to_string(),
                    PropertyKey::Symbol(_) => continue,
                };
                if !realm().may_read(&name) {
                    continue;
                }
                // What a read gives: the value, or what the getter returns (the
                // `callee` of a strict function's `arguments` throws).
                let read = match property.value() {
                    Some(value) => Ok(value.clone()),
                    None => object.get(key.clone(), &mut engine.context),
                };
                if let Ok(JsValue::Object(held)) = read {
                    let is_standing = standing.iter().any(|built_in| JsObject::equals(built_in, &held));
                    assert!(!is_standing, "value {index} holds a built-in under `{name}`");
                }
            }
            index += 1;
        }
        assert_eq!(index, 44);
    }

    /// What the code's own syntax makes is made anew by every trigger, in a kept
    /// engine too: a mark one trigger leaves on it is not there for the next.
    #[test]
    fn what_a_trigger_makes_is_made_anew_by_the_next() {
        let code = "function declared() {}                 var made = [/x/g, [], {}, function() {}, () => 0, declared, arguments,                             new Map(), new Set(), new Error('e'), 'ab'.split(''), JSON.parse('{}'), /x/g.exec('x'), [1].entries()];                 var marked = 0;                 for (var i = 0; i < made.length; i++) { if (made[i].mark) { marked++; } made[i].mark = 1; }                 var re = /x/g; var last = re.lastIndex; re.test('xx');                 return marked + last;";
        assert!(is_policed(code));
        assert_eq!(triggers(code, [0.0, 0.0, 0.0]), [number(0.0), number(0.0), number(0.0)]);
        // boa keeps no record of the last match on `RegExp` itself.
        let mut engine = Engine::new();
        let statics = "/x/.test('x'); [typeof RegExp.$1, typeof RegExp.lastMatch, typeof RegExp.input].join()";
        let statics = engine.context.eval(Source::from_bytes(statics)).expect("the statics");
        assert_eq!(statics.as_string().map(JsString::to_std_string_lossy).as_deref(), Some("undefined,undefined,undefined"));
    }

    // ---------------------------------------------------------------------------
    // `this`, destructuring, optional chains, classes and dates keep nothing.
    // ---------------------------------------------------------------------------

    /// Whether `code` keeps its engine, and what it gives on each of `inputs`.
    fn kept_and_triggered<const N: usize>(code: &str, inputs: [f64; N]) -> (bool, [Result<ComponentValue, String>; N]) {
        let mut function = node(code);
        let results = inputs.map(|input| trigger(&mut function, input));
        (function.engine.is_some(), results)
    }

    #[test]
    fn this_is_an_object_of_the_trigger_alone() {
        // What one trigger puts on `this` the next does not see, and `this` is
        // never the global object.
        let counted = "this.n = (this.n || 0) + 1; return this.n;";
        assert_eq!(kept_and_triggered(counted, [0.0, 0.0, 0.0]), (true, [number(1.0), number(1.0), number(1.0)]));
        let global = "this.leak = 1; return [typeof this.Math, typeof this.toNumber].join();";
        let each = text("undefined,undefined");
        assert_eq!(triggers(global, [0.0, 0.0]), [each.clone(), each]);
        // In a function called on nothing, `this` is `undefined`: there is no
        // global object to mark.
        let plain = "function f() { return this; } const g = function() { return this; }; \
                     return [f(), g(), [1].map(function() { return this; })[0]].map(v => typeof v).join();";
        assert_eq!(kept_and_triggered(plain, [0.0]), (true, [text("undefined,undefined,undefined")]));
        let marks = "function f() { this.leak = 1; } try { f(); } catch (e) { return 'thrown'; } return 'marked';";
        assert_eq!(kept_and_triggered(marks, [0.0, 0.0]), (true, [text("thrown"), text("thrown")]));
        // Held by a closure, or by an arrow function's `this`, it is still the
        // object of that one trigger.
        let held = "const self = this; const f = () => this; self.n = (f().n || 0) + 1; return self.n + (f() === self ? 10 : 0);";
        assert_eq!(kept_and_triggered(held, [0.0, 0.0]), (true, [number(11.0), number(11.0)]));
        // A class's `this` is what it is called on, or `undefined`.
        let detached = "class A { m() { return this; } } const m = new A().m; return m() === undefined;";
        assert_eq!(kept_and_triggered(detached, [0.0]), (true, [Ok(ComponentValue::Bool(true))]));
    }

    #[test]
    fn a_class_is_made_anew_by_every_trigger() {
        let statics = "class C { static n = 0; static #m = 0; static made = []; static { C.n += 1; } \
                       static bump() { C.#m += 1; C.made.push(input); return C.#m; } } \
                       C.n += 1; return C.n * 100 + C.bump() * 10 + C.made.length;";
        assert_eq!(kept_and_triggered(statics, [0.0, 1.0, 2.0]), (true, [number(211.0), number(211.0), number(211.0)]));
        // A mark put on the class, its prototype or an instance is gone.
        let marked = "class C { m() { return 1; } } const was = [C.mark, C.prototype.mark, new C().mark].join(); \
                      C.mark = 1; C.prototype.mark = 2; C.prototype.m = null; return was + new C().mark;";
        assert_eq!(kept_and_triggered(marked, [0.0, 0.0]), (true, [text(",,2"), text(",,2")]));
        // A getter hands out the instance, nothing older.
        let getter = "class A { get self() { return this; } } const a = new A(); a.n = (a.self.n || 0) + 1; return a.self.n;";
        assert_eq!(kept_and_triggered(getter, [0.0, 0.0]), (true, [number(1.0), number(1.0)]));
    }

    #[test]
    fn a_date_a_trigger_changes_is_not_the_next_triggers() {
        let patched = "const d = new Date(0); const was = d.getTime(); \
                       d.getTime = () => 5; d.setTime(1000); return was + new Date(0).getTime() + d.valueOf();";
        assert_eq!(kept_and_triggered(patched, [0.0, 0.0]), (true, [number(1000.0), number(1000.0)]));
        // Patching `Date` itself is refused.
        for patch in [
            "Date.now = () => 5;",
            "Date.prototype.getTime = () => 5;",
            "new Date().__proto__.getTime = () => 5;",
            "Object.getPrototypeOf(new Date()).getTime = () => 5;",
        ] {
            let code = format!("if (input === 1) {{ {patch} }} return Date.now() === 5 || new Date(0).getTime() === 5;");
            let (kept, results) = kept_and_triggered(&code, [1.0, 2.0]);
            assert!(!kept, "{code}");
            assert_eq!(results, [Err(DID_NOT_RUN.to_string()), Err(DID_NOT_RUN.to_string())], "{code}");
        }
    }

    #[test]
    fn what_destructuring_or_a_chain_reaches_is_not_the_next_triggers() {
        // Each is refused and never runs.
        let probe = "return [typeof ({}).x, typeof [].x, typeof leak, typeof Function.prototype.x].join();";
        for attack in [
            "const { a = Object.prototype } = {}; a.x = 1;",
            "const { __proto__: p } = {}; p.x = 1;",
            "const [a = [].__proto__] = []; a.x = 1;",
            "const { constructor: F } = () => 0; F('leak = 1')(); F.prototype.x = 1;",
            "({ a: ({}).__proto__.x } = { a: 1 });",
            "[[].constructor.prototype.x] = [1];",
            "const i = ['constructor'][0]; const at = (k) => [][k]; at(i).prototype.x = 1;",
            "class A { static m() { return Function('leak = 1')(); } } A.m();",
            "class A { m() { return super.constructor; } } new A().m().prototype.x = 1;",
            "input?.constructor?.('leak = 1')?.();",
            "this.constructor.prototype.x = 1;",
            "const s = Symbol.for('x'); Object.prototype[s] = 1; Object.prototype.x = 1;",
            "class A extends Object { m() { return super.constructor; } } new A().m().prototype.x = 1;",
            "const m = new Map(); m.constructor.prototype.x = 1;",
            "const m = new Map(); Object.getPrototypeOf(m).x = 1;",
            "const s = new Set(); const it = s.values(); it.__proto__.x = 1;",
        ] {
            let code = format!("if (input === 1) {{ {attack} }} {probe}");
            let (kept, results) = kept_and_triggered(&code, [1.0, 2.0]);
            assert!(!kept, "{code}");
            assert_eq!(results, [Err(DID_NOT_RUN.to_string()), Err(DID_NOT_RUN.to_string())], "{code}");
        }
        // `this` in a plain function is `undefined` in strict code: marking it
        // throws, and the next trigger sees nothing.
        let code = "if (input === 1) { try { (function() { this.leak = 1; })(); } catch (e) { return 'thrown'; } } \
                    return [typeof ({}).leak, typeof [].leak, typeof this.leak].join();";
        assert_eq!(kept_and_triggered(code, [1.0, 2.0]), (true, [text("thrown"), text("undefined,undefined,undefined")]));
    }

    /// An arrow function handed on by an assignment's value is not one whose
    /// parameter is a number: what it reaches stays out of the next trigger.
    #[test]
    fn an_assignment_does_not_hand_on_a_typed_arrow_function() {
        let code = "const f = (k) => ({})[k]; const g = (f ??= 0); const O = g('constructor'); \
                    var was = O.pwn; O.pwn = (O.pwn || 0) + 1; g('__proto__').pwn2 = 1; return String(was);";
        let (kept, results) = kept_and_triggered(code, [0.0]);
        assert!(!kept, "{code}");
        assert_eq!(results, [Err(DID_NOT_RUN.to_string())]);
        assert!(refusal(code).message.contains("must be a number"), "{}", refusal(code));
    }

    /// A logical assignment gives the value the property had, so it is a read
    /// under the read rule of its kind of access: `super.constructor ??= 0`
    /// would hand on `Function` or `Object`, `super.__proto__ ||= 0`
    /// `Object.prototype`.
    #[test]
    fn a_logical_assignment_to_any_access_is_a_read() {
        let escapes = [
            "class A { static m() { return super.constructor ??= 0; } } const F = A.m(); F('Array.prototype.x = 1')(); return 1;",
            "const o = { m() { return (super.__proto__ ??= 0); } }; const P = o.m(); P.pwn = (P.pwn || 0) + 1; return String(P.pwn);",
            "const o = { m() { return (super.constructor ||= 0); } }; const O = o.m(); O.pwn = 1; return 1;",
            "class A { static { this.z = super.constructor ??= 0; } } return 1;",
            "class A { m() { return (super.constructor &&= super.constructor); } } return 1;",
            "class A { m() { return (super['constructor'] ??= 0); } } return 1;",
            "class A { m(k) { return (super[k] ??= 0); } } return 1;",
            "const o = { a: {} }; return String(o.a.constructor ??= 0);",
            "const o = {}; return String(o['__proto__'] ||= 0);",
        ];
        for code in escapes {
            assert!(!is_policed(code), "{code}");
            let (kept, results) = kept_and_triggered(code, [0.0, 0.0]);
            assert!(!kept, "{code}");
            assert_eq!(results, [Err(DID_NOT_RUN.to_string()), Err(DID_NOT_RUN.to_string())], "{code}");
        }
        // A logical assignment to a field the read rule allows still runs.
        for code in [
            "const o = { n: 0 }; o.n ||= 5; return o.n;",
            "class A { #n; m() { return this.#n ??= 5; } } return new A().m();",
        ] {
            assert!(is_policed(code), "{code}");
            assert_eq!(triggers(code, [0.0, 0.0]), [number(5.0), number(5.0)], "{code}");
        }
    }

    /// boa evaluates an update of `super.x`, a loop into it and a pattern into
    /// it to the home object, a built-in prototype: `super` is never a target.
    #[test]
    fn super_is_never_an_assignment_target() {
        for code in [
            "const o = { m() { const P = super.x++; P.pwn = input; return 1; } }; return o.m();",
            "class A { static m() { return super.x--; } } const FP = A.m(); FP.pwn = input; return 1;",
            "const o = { m() { return ++super.x; } }; return o.m();",
            "const o = { m() { for (super.x of [1]) {} const P = this.x; P.pwn = input; return 1; } }; return o.m();",
            "const o = { m() { for (super.x in { a: 1 }) {} return 1; } }; return o.m();",
            "const o = { m() { ({ a: super.x } = { a: 1 }); return 1; } }; return o.m();",
            "const o = { m() { [super.x] = [1]; return 1; } }; return o.m();",
            "const o = { m() { super.x = 1; return 1; } }; return o.m();",
            "const o = { m() { super.x += 1; return 1; } }; return o.m();",
            "class A { m() { super.n ??= 5; return this.n; } } return new A().m();",
            "class A { m() { return (super.constructor ??= 0); } } return 1;",
            "const o = { m() { delete super.x; return 1; } }; return o.m();",
        ] {
            assert!(!is_policed(code), "{code}");
            assert!(refusal(code).message.contains("super"), "{code}: {}", refusal(code));
        }
        // Reading and calling through `super` still run.
        let code = "class A { m() { return 2; } } class B extends A { m() { return super.m() + 1; } } return new B().m();";
        assert!(is_policed(code), "{code}");
        assert_eq!(triggers(code, [0.0]), [number(3.0)]);
    }

    /// Every method [`DATE_METHODS`] lists runs on a date in boa.
    #[test]
    fn every_date_method_runs() {
        for method in DATE_METHODS {
            let arguments = if method.starts_with("set") { "1" } else { "" };
            let code = format!("const d = new Date(0); d.{method}({arguments}); return 1;");
            assert!(is_policed(&code), "{code}");
            assert_eq!(triggers(&code, [0.0]), [number(1.0)], "{method}");
        }
        // (boa does not implement `toLocaleString` for a date: it throws.)
        for method in ["toString", "valueOf"] {
            let code = format!("return typeof new Date(0).{method}();");
            assert!(triggers(&code, [0.0])[0].is_ok(), "{method}");
        }
    }

    /// Maps and sets made by one trigger are not the next trigger's, and
    /// neither is a class that extends another.
    #[test]
    fn maps_sets_and_subclasses_are_made_anew_by_every_trigger() {
        let map = "const m = new Map(); const was = m.size; m.set(input, 1); return was + m.size;";
        assert_eq!(kept_and_triggered(map, [1.0, 2.0, 3.0]), (true, [number(1.0), number(1.0), number(1.0)]));
        let marked = "const m = new Map(); const s = new Set(); const was = [m.mark, s.mark, m.entries().mark].join(); \
                      m.mark = 1; s.mark = 1; m.entries().mark = 1; return was;";
        assert_eq!(kept_and_triggered(marked, [0.0, 0.0]), (true, [text(",,"), text(",,")]));
        let subclass = "class A { static n = 0; m() { return 1; } } class B extends A { m() { return super.m() + 1; } } \
                        A.n += 1; A.prototype.mark = (A.prototype.mark || 0) + 1; return new B().m() + B.n * 10 + new B().mark * 100;";
        assert_eq!(kept_and_triggered(subclass, [0.0, 0.0]), (true, [number(112.0), number(112.0)]));
        // A subclass's `super` reaches its own base, never a built-in.
        let own = "class A {} class B extends A { static base() { return super.prototype === undefined; } } return B.base();";
        assert!(is_policed(own));
        // `size` is a number, on a map and a set alone.
        let size = format!(
            "(function() {{ var receivers = {RECEIVERS}; return receivers.filter(function(o) {{ \
               var d = o && Object.getOwnPropertyDescriptor(o, 'size'); return d !== undefined; }}).length; }})()"
        );
        let mut engine = Engine::new();
        let holders = engine.context.eval(Source::from_bytes(size.as_bytes())).expect("the receivers");
        assert_eq!(holders.as_number(), Some(2.0));
        assert_eq!(triggers("return typeof new Map().size + typeof new Set().size;", [0.0]), [text("numbernumber")]);
    }

    /// The names [`DATE_METHODS`] lets code call are methods of
    /// `Date.prototype`, and of no other built-in a read can reach.
    #[test]
    fn the_date_methods_are_dates_alone() {
        let names: Vec<String> = DATE_METHODS.iter().map(|name| format!("'{name}'")).collect();
        let check = format!(
            "(function() {{ var receivers = {RECEIVERS}; var wrong = []; \
               [{}].forEach(function(name) {{ \
                 if (typeof Date.prototype[name] !== 'function') wrong.push(name + ' is not a method of a date'); \
                 receivers.forEach(function(object) {{ \
                   if (object !== Date.prototype && object !== null && name in Object(object)) wrong.push(name); \
                 }}); \
               }}); return wrong.join(); }})()",
            names.join(",")
        );
        let mut engine = Engine::new();
        let wrong = engine.context.eval(Source::from_bytes(check.as_bytes())).expect("the check");
        assert_eq!(wrong.as_string().map(JsString::to_std_string_lossy), Some(String::new()));
    }

    /// The snapshot does see what it is there to see.
    #[test]
    fn the_snapshot_sees_a_change_to_a_built_in() {
        for change in [
            "Math.h = 1",
            "Math.max.n = 1",
            "Math.max = null",
            "delete Array.prototype.map",
            "Object.freeze(JSON)",
            "Object.setPrototypeOf(Math, null)",
            "Object.defineProperty(Object.prototype, 'toString', { enumerable: true })",
            "Object.getPrototypeOf(function*(){}).x = 1",
            "Object.getPrototypeOf([][Symbol.iterator]()).x = 1",
            "globalThis.x = 1",
        ] {
            let mut engine = Engine::new();
            let before = Snapshot::take(&mut engine.context);
            engine.context.eval(Source::from_bytes(change.as_bytes())).expect(change);
            assert_eq!(before.changes(&mut engine.context).len(), 1, "{change}");
        }
    }

    #[test]
    fn an_assignment_to_a_name_out_of_its_block_throws() {
        // Strict code: the assignment throws instead of making a global.
        let code = "{ let stray = 1; } var was = typeof stray; stray = 2; return was;";
        assert!(is_policed(code));
        let mut function = node(code);
        assert!(trigger(&mut function, 0.0).unwrap_err().contains("stray"));
        assert!(function.engine.as_mut().is_some_and(Engine::globals_as_made));
    }

    #[test]
    fn a_kept_engine_is_replaced_after_its_calls() {
        let mut function = node("return input + 1;");
        for call in 1..ENGINE_CALLS {
            assert_eq!(trigger(&mut function, 1.0), number(2.0));
            assert_eq!(function.engine.as_ref().map(|engine| engine.calls), Some(call));
        }
        assert_eq!(trigger(&mut function, 1.0), number(2.0));
        assert!(function.engine.is_none());
        assert_eq!(trigger(&mut function, 1.0), number(2.0));
        assert_eq!(function.engine.as_ref().map(|engine| engine.calls), Some(1));
    }

    // ---------------------------------------------------------------------------
    // `{{var}}` slots.
    // ---------------------------------------------------------------------------

    #[test]
    fn a_new_slot_value_compiles_nothing() {
        // Each distinct text compiled into one engine stays in boa's interner:
        // 200k distinct strings were 86 MB.
        let mut function = node("return {{msg}}.length + {{n}} + input;");
        function.set_variable("n", ComponentValue::Number(0.0));
        for i in 0..300u32 {
            function.set_variable("msg", ComponentValue::String(format!("payload-{i}")));
            function.set_variable("n", ComponentValue::Number(f64::from(i)));
            let length = format!("payload-{i}").len();
            #[allow(clippy::cast_precision_loss)]
            let expected = length as f64 + f64::from(i) + 1.0;
            assert_eq!(trigger(&mut function, 1.0), number(expected));
        }
        let engine = function.engine.as_ref().expect("a kept engine");
        assert_eq!((engine.compiles, engine.calls), (1, 300));
    }

    #[test]
    fn a_slot_with_no_value_yet_runs_nothing() {
        let mut function = node("return input + {{k}};");
        assert_eq!(trigger(&mut function, 1.0), Err(DID_NOT_RUN.to_string()));
        function.set_variable("k", ComponentValue::Number(2.0));
        assert_eq!(trigger(&mut function, 1.0), number(3.0));
    }

    #[test]
    fn a_slot_is_a_fresh_copy_for_every_trigger() {
        let mut function = node("{{k}}.push(input); return {{k}}.length;");
        function.set_variable("k", ComponentValue::Array(vec![ComponentValue::Number(0.0)]));
        assert_eq!(trigger(&mut function, 1.0), number(2.0));
        assert_eq!(trigger(&mut function, 1.0), number(2.0));
    }

    #[test]
    fn a_slot_value_is_never_read_as_code() {
        // One value naming another slot stays the text it is.
        let mut function = node("return {{a}} + '|' + {{b}};");
        function.set_variable("a", ComponentValue::String("{{b}}".to_string()));
        function.set_variable("b", ComponentValue::String("\" + input + \"".to_string()));
        assert_eq!(trigger(&mut function, 7.0), text("{{b}}|\" + input + \""));
    }

    /// What `code` gives in a new engine, with `variables` in its slots; `None`
    /// when it does not run.
    fn in_a_new_engine(code: &str, variables: &[(&str, ComponentValue)], input: &ComponentValue) -> Result<ComponentValue, ()> {
        let template = Template::new(code, realm());
        let variables: HashMap<String, ComponentValue> =
            variables.iter().map(|(name, value)| ((*name).to_string(), value.clone())).collect();
        let (Ok(factory), Some(slots)) = (template.factory(), template.values(&variables)) else { return Err(()) };
        Engine::new().call(factory, &slots, input).map(|value| js_value_to_component_value(&value)).map_err(|_| ())
    }

    /// Equal, with `NaN` equal to itself.
    fn same(a: &Result<ComponentValue, ()>, b: &Result<ComponentValue, ()>) -> bool {
        match (a, b) {
            (Ok(ComponentValue::Number(a)), Ok(ComponentValue::Number(b))) => {
                a.to_bits() == b.to_bits() || (a.is_nan() && b.is_nan())
            }
            _ => a == b,
        }
    }

    fn values() -> Vec<ComponentValue> {
        vec![
            ComponentValue::Number(3.0),
            ComponentValue::Number(-3.0),
            ComponentValue::Number(2.5),
            ComponentValue::Number(-0.0),
            ComponentValue::Number(f64::NAN),
            ComponentValue::Number(f64::INFINITY),
            ComponentValue::Number(f64::NEG_INFINITY),
            ComponentValue::Bool(true),
            ComponentValue::String("abc".to_string()),
            ComponentValue::String("a\n\"b\"\\ {{k}} `${1}` */ // '".to_string()),
            ComponentValue::String("use strict".to_string()),
            ComponentValue::String(String::new()),
            ComponentValue::Array(vec![ComponentValue::Number(1.0), ComponentValue::String("x".to_string())]),
            ComponentValue::Rgba { r: 1, g: 2, b: 3, a: 0.5 },
        ]
    }

    /// A trigger in a kept engine gives what the code gives in a new engine,
    /// for a slot wherever it may stand; a slot where no value goes is refused.
    #[test]
    fn a_trigger_gives_what_a_new_engine_gives() {
        let with_a_slot = [
            "return input + {{k}};",
            "return input -{{k}};",
            "return {{k}};",
            "return typeof {{k}};",
            "return [{{k}}, {{k}}].length + ({{k}} === {{k}} ? 1 : 0);",
            "var a = {{k}}; a.x = 1; return typeof {{k}}.x;",
            "return {{k}}.length;",
            "return {{k}}.toFixed(1);",
            "return {{k}}[0];",
            "return 'k is {{k}}';",
            "return input; // {{k}}",
            "return x{{k}};",
            "var x3 = 9; return x{{k}};",
            "return 1{{k}};",
            "var f = function(v) { return v === undefined ? 'none' : v; }; return f\n{{k}};",
            "var f = function(v) { return 'called'; }; var g = f\n{{k}}\nreturn typeof g;",
            "{{k}};\nreturn (function() { return this === undefined; })();",
            "{{k}};\nfunction f(a) { arguments[0] = 2; return a; } return f(1);",
            "'x';\n{{k}}\nfunction f(a) { arguments[0] = 2; return a; } return f(1);",
            "var x = 1;\n{{k}};\nfunction f(a) { arguments[0] = 2; return a; } return f(1);",
            "/* note */ {{k}};\nfunction f(a) { arguments[0] = 2; return a; } return f(1);",
            "var f = function(v) { return 'called'; }; var g = f /* note */\n /* note */ {{k}}\nreturn typeof g;",
            "{{k}} = 1; return 1;",
            "{{k}}++; return 1;",
            "return { {{k}}: 1 };",
            "return { {{k}} };",
            "var o = { a: {{k}} }; return JSON.stringify(o);",
            "return `${ {{k}} }`;",
            "return /{{k}}/.test('3');",
            "return {{k}}(1);",
            "return input > {{k}} ? 1 : 0;",
            "return [1, 2, 3].indexOf({{k}});",
            "return delete {{k}};",
            "{{k}}: for (;;) { break; } return 1;",
            "return (function({{k}}) { return 1; })();",
            "return {{k}}{{k}};",
            "return - {{k}};",
            "return -{{k}} ** 2;",
            "return {{unset}} + {{k}};",
        ];
        let refused = [
            "return 'k is {{k}}';",
            "return x{{k}};",
            "var x3 = 9; return x{{k}};",
            "return 1{{k}};",
            "{{k}} = 1; return 1;",
            "{{k}}++; return 1;",
            "return { {{k}}: 1 };",
            "return { {{k}} };",
            "return /{{k}}/.test('3');",
            "return delete {{k}};",
            "{{k}}: for (;;) { break; } return 1;",
            "return (function({{k}}) { return 1; })();",
            "return {{k}}{{k}};",
            "return -{{k}} ** 2;",
        ];
        for code in with_a_slot {
            assert_eq!(!is_policed(code), refused.contains(&code), "{code}: {:?}", check_function_code(code));
            for value in values() {
                let mut function = node(code);
                function.set_variable("k", value.clone());
                for input in [ComponentValue::Number(1.0), ComponentValue::Number(5.0)] {
                    let expected = in_a_new_engine(code, &[("k", value.clone())], &input);
                    let got = trigger(&mut function, input.clone()).map_err(|_| ());
                    assert!(same(&got, &expected), "`{code}` with k = {value:?}: {got:?}, new engine {expected:?}");
                }
            }
        }
        // (`new Date()` is a new value each time.)
        for code in POLICED.iter().chain(WIDENED).filter(|code| !code.contains("Date")) {
            let mut function = node(code);
            for input in values() {
                let expected = in_a_new_engine(code, &[], &input);
                let got = trigger(&mut function, input.clone()).map_err(|_| ());
                assert!(same(&got, &expected), "`{code}` on {input:?}: {got:?}, new engine {expected:?}");
            }
        }
    }

    #[test]
    fn an_input_arrives_as_the_value_its_literal_reads_back_as() {
        let cases = [
            (ComponentValue::Number(-0.0), "1 / input === -Infinity"),
            (ComponentValue::Number(f64::NAN), "typeof input === 'number' && isNaN(input)"),
            (ComponentValue::Bool(true), "input === true"),
            (ComponentValue::String("a\n\"b\"".to_string()), "input === 'a\\n\"b\"'"),
            (
                ComponentValue::Array(vec![ComponentValue::Number(1.0), ComponentValue::String("x".to_string())]),
                "Array.isArray(input) && input.length === 2 && input[0] === 1 && input[1] === 'x'",
            ),
            (
                ComponentValue::Rgba { r: 1, g: 2, b: 3, a: 0.5 },
                "JSON.stringify(input) === '{\"r\":1,\"g\":2,\"b\":3,\"a\":0.5}'",
            ),
        ];
        for (input, check) in cases {
            let as_input = trigger(&mut node(&format!("return {check};")), input.clone());
            assert_eq!(as_input, Ok(ComponentValue::Bool(true)), "{input:?} as input");
            // As a slot value.
            let mut function = node(&format!("var input = {{{{k}}}}; return {check};"));
            function.set_variable("k", input.clone());
            assert_eq!(trigger(&mut function, 0.0), Ok(ComponentValue::Bool(true)), "{input:?} in a slot");
        }
    }

    // ---------------------------------------------------------------------------
    // Errors and limits.
    // ---------------------------------------------------------------------------

    #[test]
    fn an_error_in_one_trigger_does_not_poison_the_next() {
        let broken = [
            "throw new Error('no');",
            "return null.nope;",
            "while (true) {} return 1;",
            "function f() { return f(); } return f();",
            "return { toJSON: function() { while (true) {} } };",
            "return { toJSON: function f() { return f(); } };",
        ];
        for fault in broken {
            let code = format!("if (input === 1) {{ {fault} }} return input * 2;");
            let [before, failed, after, again] = triggers(&code, [21.0, 1.0, 21.0, 4.0]);
            assert!(failed.is_err(), "{code}");
            assert_eq!([before, after, again], [number(42.0), number(42.0), number(8.0)], "{code}");
        }
        // Code that does not parse is refused.
        assert_eq!(triggers("return (;", [1.0, 2.0]), [Err(DID_NOT_RUN.to_string()), Err(DID_NOT_RUN.to_string())]);
    }

    #[test]
    fn a_kept_engine_boa_stopped_is_replaced() {
        let mut function = node("if (input === 1) { while (true) {} } return input;");
        assert_eq!(trigger(&mut function, 2.0), number(2.0));
        assert!(function.engine.is_some());
        assert!(trigger(&mut function, 1.0).unwrap_err().contains("loop iteration limit"));
        assert!(function.engine.is_none());
        // A thrown error is the code's own doing, and leaves the engine as it was.
        let mut function = node("if (input === 1) { throw new Error('no'); } return input;");
        assert!(trigger(&mut function, 1.0).is_err());
        assert!(function.engine.is_some());
    }

    #[test]
    fn the_loop_limit_is_each_triggers_own() {
        // Two triggers of 6000 iterations each are within the limit; one of 12000
        // is not.
        let code = "var s = 0; for (var i = 0; i < 6000 * input; i++) s++; return s;";
        let [first, second, third] = triggers(code, [1.0, 1.0, 2.0]);
        assert_eq!([first, second], [number(6000.0), number(6000.0)]);
        assert!(third.unwrap_err().contains("loop iteration limit"));
    }

    #[test]
    fn a_loop_within_the_limit_runs() {
        let n = LOOP_ITERATION_LIMIT;
        let code = format!("var s = 0; for (var i = 0; i < {n}; i++) s++; return s;");
        assert_eq!(triggers(&code, [0.0]), [number(10_000.0)]);
    }

    #[test]
    fn the_limit_counts_every_loop_in_one_call_together() {
        let code = "var s = 0; for (var i = 0; i < 6000; i++) s++; for (var j = 0; j < 6000; j++) s++; return s;";
        let [result] = triggers(code, [0.0]);
        assert!(result.unwrap_err().contains("loop iteration limit"));
    }

    #[test]
    fn each_function_call_has_its_own_count() {
        let code = "function count() { var s = 0; for (var i = 0; i < 6000; i++) s++; return s; } return count() + count();";
        assert_eq!(triggers(code, [0.0]), [number(12_000.0)]);
    }

    #[test]
    fn the_limits_hold_in_a_results_to_json() {
        let spin = "function() { var s = 0; for (var i = 0; i < 9000 * input; i++) s++; return s; }";
        // A `toJSON` is a call of its own, with its own count.
        let code = format!("var s = 0; for (var i = 0; i < 9000; i++) s++; return {{ toJSON: {spin} }};");
        let [within, beyond, after] = triggers(&code, [1.0, 2.0, 1.0]);
        assert_eq!([within, after], [text("9000"), text("9000")], "{code}");
        assert!(beyond.unwrap_err().contains("loop iteration limit"), "{code}");
        let code = "return { toJSON: function f() { return f(); } };";
        assert!(triggers(code, [0.0])[0].is_err(), "{code}");
    }

    #[test]
    fn endless_recursion_throws() {
        assert!(triggers("function f() { return f(); } return f();", [0.0])[0].is_err());
    }
}
