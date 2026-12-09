//! Function Component — Transformation. Runs user JS via `boa_engine` inline.
//!
//! Gated behind the `js` feature (a full JS VM), which both the desktop app
//! and the browser wasm runtime enable. Handles: `trigger` (input → JS
//! `input`), `{{var}}` template inputs, `value` (output).
//!
//! A `trigger` sees nothing of the trigger before it: no global, no change to
//! a built-in, no compiled text. How that is kept depends on the code
//! ([`template`]):
//!
//! - Code that cannot change what an engine had before the call — **policed**
//!   code, [`police`] — runs in an engine the node keeps
//!   ([`Engine::call`]). It is compiled once, and a trigger passes `input` and
//!   the `{{var}}` values as arguments.
//! - Any other code runs in an engine made for that one trigger
//!   ([`Engine::run_once`]), its `{{var}}` values spliced into the text.
//!
//! A kept engine is replaced after [`ENGINE_CALLS`] calls, after a call boa
//! stopped (the loop or recursion limit), and when its global object is not as
//! it was ([`Engine::is_spent`]).

use super::config::FunctionConfig;
use crate::runtime::{
    Component, ComponentBase, ComponentBuilder, ComponentValue, RuntimeContext, RuntimeError,
};
use boa_engine::job::{FutureJob, JobQueue, NativeJob};
use boa_engine::object::builtins::JsArray;
use boa_engine::property::PropertyKey;
use boa_engine::{js_string, Context, JsError, JsNativeError, JsObject, JsString, JsValue, Source};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::OnceLock;

use police::{one_function, Realm};
use template::Template;

/// Loop iterations one function call may run before boa throws.
const LOOP_ITERATION_LIMIT: u64 = 10_000;

/// Calls a kept engine serves before the node makes a new one. Policed code
/// leaves nothing behind that code can see; this bounds what the engine itself
/// may hold on to.
const ENGINE_CALLS: u32 = 1024;

/// Texts a kept engine compiles before the node makes a new one: boa never
/// frees what a compiled text interned.
const ENGINE_COMPILES: u32 = 8;

pub(crate) struct Function {
    base: ComponentBase,
    config: FunctionConfig,
    variables: HashMap<String, ComponentValue>,
    /// The code split at the slots of `variables`. Made on the first trigger,
    /// and again when a variable arrives that had no value before.
    template: Option<Template>,
    /// The engine policed code runs in, made when first needed.
    engine: Option<Engine>,
}

impl Function {
    #[must_use]
    pub(crate) fn new(id: String, config: FunctionConfig) -> Self {
        Self {
            base: ComponentBase::new(id, ComponentValue::Number(0.0)),
            config,
            variables: HashMap::new(),
            template: None,
            engine: None,
        }
    }

    /// Give the `{{name}}` slot a value.
    fn set_variable(&mut self, name: &str, value: ComponentValue) {
        if self.variables.insert(name.to_string(), value).is_none() {
            // A slot that was text until now takes a value.
            self.template = None;
        }
    }

    /// Run the code on `input`, with the `{{var}}` values the node holds.
    fn run(&mut self, input: &ComponentValue) -> Result<JsValue, JsError> {
        let template = self
            .template
            .get_or_insert_with(|| Template::new(&self.config.code, self.variables.keys(), realm()));
        let Some((factory, slots)) = template.by_argument(&self.variables) else {
            return Engine::new().run_once(&template.text(&self.variables), input);
        };
        let engine = self.engine.get_or_insert_with(Engine::new);
        let result = engine.call(factory, &slots, input);
        if engine.is_spent() {
            self.engine = None;
        }
        result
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
    /// Policed code as compiled — a function of the slot values that returns
    /// the function of `input` — with the text it was compiled from.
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

    /// Run `code` — a function body, its `{{var}}` slots filled — on `input`,
    /// and drop the engine: the one way to run code that is not policed.
    ///
    /// The code must be one function body: text that closes the function to
    /// put statements after it is a syntax error.
    fn run_once(mut self, code: &str, input: &ComponentValue) -> Result<JsValue, JsError> {
        let wrapped = format!("(function(input) {{\n{code}\n}})");
        one_function(&wrapped).map_err(|message| JsNativeError::syntax().with_message(message))?;
        let function = self.context.eval(Source::from_bytes(wrapped.as_bytes()))?;
        self.apply(&function, input)
    }

    /// Call policed code — `factory`, a function of the slot values that
    /// returns the function of `input` — with `slots` and `input`. Compiles
    /// `factory` when it is not the text last compiled.
    fn call(&mut self, factory: &str, slots: &[&ComponentValue], input: &ComponentValue) -> Result<JsValue, JsError> {
        let result = self.call_compiled(factory, slots, input);
        self.calls += 1;
        // boa stopped the call where it stood; what it left is not known.
        let stopped = result.as_ref().is_err_and(|error| error.as_native().is_some_and(JsNativeError::is_runtime_limit));
        self.spent |= stopped
            || self.calls >= ENGINE_CALLS
            || self.compiles >= ENGINE_COMPILES
            || !self.globals_as_made();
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
    fn apply(&mut self, function: &JsValue, input: &ComponentValue) -> Result<JsValue, JsError> {
        let function = function
            .as_callable()
            .ok_or_else(|| JsNativeError::syntax().with_message("the code is not one function body"))?;
        let input = component_value_to_js(input, &mut self.context);
        let result = function.call(&JsValue::undefined(), &[input], &mut self.context)?;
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
    /// utilities under their names. Policed code cannot change either, except
    /// by assigning to a name where its declaration does not reach, which
    /// makes a global.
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

impl Component for Function {
    fn ports() -> &'static [&'static str] {
        &["trigger"]
    }

    fn emits() -> &'static [&'static str] {
        &[ComponentBase::VALUE_HANDLE]
    }

    fn base(&self) -> &ComponentBase {
        &self.base
    }
    fn base_mut(&mut self) -> &mut ComponentBase {
        &mut self.base
    }
    fn component_type(&self) -> &'static str {
        "Function"
    }

    fn dispatch(
        &mut self,
        method: &str,
        args: ComponentValue,
        _ctx: &mut RuntimeContext,
    ) -> Result<(), RuntimeError> {
        match method {
            "trigger" => {
                match self.run(&args) {
                    Ok(js_result) => {
                        self.base.set_value(js_value_to_component_value(&js_result));
                    }
                    // The value stays as it is and nothing is sent: a call
                    // that throws emits nothing (a held `NaN` included).
                    Err(e) => log::warn!("[Function] {} JS error: {e}", self.base.id),
                }
            }
            var_name => self.set_variable(var_name, args),
        }
        Ok(())
    }
}

impl ComponentBuilder for Function {
    type Config = FunctionConfig;
    fn build(id: String, config: Self::Config) -> Result<Self, RuntimeError> {
        Ok(Self::new(id, config))
    }
}

mod police {
    //! Which Function code may share a JS engine between triggers.
    //!
    //! A trigger must see nothing of the trigger before it. An engine that is made
    //! new for every trigger gives that for any code; an engine that is kept gives
    //! it only for code that cannot change anything the engine had before the call
    //! — its global object and its built-ins. This module decides, from the parsed
    //! code alone, whether a piece of code is such **policed** code. Code it cannot
    //! prove that for is not policed, and runs in an engine of its own.
    //!
    //! # The proof
    //!
    //! Call an object *standing* when it existed before the call (the global
    //! object, every built-in, the utilities) and *fresh* when the call made it.
    //! Policed code keeps one invariant: **no standing object is ever a value** —
    //! not in a variable, not in a property of a fresh object, not as the result of
    //! an expression. Everything a standing object could be changed through needs
    //! it as a value (the target of an assignment or `delete`, `this` or an
    //! argument of a built-in), so standing objects stay as they were.
    //!
    //! The rules below are what keeps the invariant. Anything the checker does not
    //! know is refused: every `match` ends in a refusal.
    //!
    //! - **Names.** A name the code declares (`var`, `let`, `const`, a function, a
    //!   parameter, a `catch` parameter) must not be a name the global object or
    //!   its prototypes have ([`Realm::globals`]). So a declared name read where
    //!   its declaration does not reach finds no standing object. A name the code
    //!   does not declare is refused, except `undefined`, `NaN`, `Infinity` and
    //!   `arguments` as values, the conversion functions and utilities as the
    //!   function of a call ([`CALLABLE_GLOBALS`]), and the namespaces
    //!   ([`namespace_call`]) directly before `.name`.
    //! - **Reads.** `value.name` is allowed for a name that no built-in the read
    //!   can reach — the prototypes of the kinds of value policed code can have
    //!   ([`RECEIVERS`]) — holds an object or an accessor under
    //!   ([`Realm::unsafe_reads`]): the read then gives a fresh object or a
    //!   primitive. `value[key]` is allowed for a key that is
    //!   numeric by its syntax ([`Checker::numeric`]): none of those built-ins
    //!   holds an object under such a key ([`Realm::sound`]).
    //! - **Method calls.** `value.name(…)` is allowed for a name that is safe to
    //!   read, and for the built-in methods of [`METHODS`], which change nothing
    //!   but `this` and what they make, and return no standing object.
    //! - **Writes.** `value.name = …`, `value[key] = …`, `delete value.name` change
    //!   `value`, which is fresh. Assigning to a name needs the name declared.
    //! - **No way around.** `this`, `with`, `eval`, `Function`, classes,
    //!   generators, async functions, tagged templates, destructuring, optional
    //!   chains and `new` of anything but an error or an array are refused: so
    //!   the kinds of value policed code can have are the ones [`RECEIVERS`]
    //!   lists, with no typed array, `Map`, `Date`, promise or symbol among them.

    use boa_engine::ast::declaration::{Binding, Declaration, LexicalDeclaration, VariableList};
    use boa_engine::ast::expression::access::{PropertyAccess, PropertyAccessField, SimplePropertyAccess};
    use boa_engine::ast::expression::literal::{Literal, PropertyDefinition, TemplateElement};
    use boa_engine::ast::expression::operator::assign::{AssignOp, AssignTarget};
    use boa_engine::ast::expression::operator::binary::{ArithmeticOp, BinaryOp};
    use boa_engine::ast::expression::operator::unary::UnaryOp;
    use boa_engine::ast::expression::operator::update::UpdateTarget;
    use boa_engine::ast::expression::{Call, Expression, Identifier};
    use boa_engine::ast::function::{FormalParameterList, FunctionBody, FunctionExpression};
    use boa_engine::ast::property::{MethodDefinitionKind, PropertyName};
    use boa_engine::ast::scope::Scope;
    use boa_engine::ast::statement::iteration::{ForLoopInitializer, IterableLoopInitializer};
    use boa_engine::ast::statement::{Block, LabelledItem, Statement};
    use boa_engine::ast::{Script, StatementListItem};
    use boa_engine::interner::{Interner, Sym};
    use boa_engine::parser::Parser;
    use boa_engine::property::PropertyKey;
    use boa_engine::{Context, JsObject, JsString, JsValue, Source};
    use std::collections::HashSet;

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

    /// Constructors policed code may use with `new`.
    const CONSTRUCTORS: [&str; 4] = ["Error", "TypeError", "RangeError", "Array"];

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
            "Date" => method == "now",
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

    /// What the checker needs to know about an engine no code has run in.
    pub(super) struct Realm {
        /// Every name an identifier can find on the global object: its own keys
        /// and its prototypes'.
        globals: HashSet<String>,
        /// Every property name one of the [`receivers`] holds an object or an
        /// accessor under. Reading another name from a fresh object, a primitive
        /// or a namespace never gives a standing object.
        unsafe_reads: HashSet<String>,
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
    /// expression, an `arguments` object), what the engine throws, and what the
    /// allowed built-ins return: arrays, plain objects, a match, and the
    /// iterators of an array, a string and `matchAll`.
    const RECEIVERS: &str = r"(function() {
        var args = function() { return arguments; };
        return [
            0, '', true, 1n, {}, [], function(){}, () => 0, /x/, args(),
            new Error(''), new TypeError(''), new RangeError(''), new SyntaxError(''),
            new ReferenceError(''), new EvalError(''), new URIError(''),
            [][Symbol.iterator](), ''[Symbol.iterator](), ''.matchAll(/x/g), /x/.exec('x'), JSON.parse('{}')
        ].map(Object.getPrototypeOf).concat([Math, JSON, Object, Array, Number, String, Date]);
    })()";

    /// How many objects [`RECEIVERS`] lists.
    const RECEIVER_COUNT: usize = 29;

    /// The objects of [`RECEIVERS`] and all their prototypes, each once. `None`
    /// when they cannot be listed. Evaluates [`RECEIVERS`] in `context`, which
    /// declares nothing.
    fn receivers(context: &mut Context) -> Option<Vec<JsObject>> {
        let listed = context.eval(Source::from_bytes(RECEIVERS.as_bytes())).ok()?;
        let listed = listed.as_object()?;
        let mut found: Vec<JsObject> = Vec::new();
        let mut count = 0;
        while let Ok(JsValue::Object(object)) = listed.get(count, context) {
            count += 1;
            let mut holder = Some(object);
            while let Some(object) = holder {
                holder = object.prototype();
                if !found.iter().any(|seen| JsObject::equals(seen, &object)) {
                    found.push(object);
                }
            }
        }
        (count == RECEIVER_COUNT).then_some(found)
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
            let receivers = receivers(context);
            let mut sound = receivers.is_some();
            for object in receivers.iter().flatten() {
                for key in object.own_property_keys(context).unwrap_or_default() {
                    let name = match &key {
                        PropertyKey::String(name) => name.to_std_string_lossy(),
                        PropertyKey::Symbol(_) => continue,
                        PropertyKey::Index(index) => index.get().to_string(),
                    };
                    let Some(property) = object.borrow().properties().get(&key) else { continue };
                    let holds_object = property.value().is_some_and(JsValue::is_object);
                    if holds_object || property.get().is_some() || property.set().is_some() {
                        // A key a numeric expression can turn into.
                        sound &= name != "undefined" && name.parse::<f64>().is_err();
                        unsafe_reads.insert(name);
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
            Self { globals, unsafe_reads, math, sound }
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

    /// What [`police`] found about code it allows.
    pub(super) struct Policed {
        /// How often each slot name is read as a value.
        pub(super) reads: Vec<usize>,
        /// Whether each slot name is the object of a property access (`slot.x`).
        pub(super) member_target: Vec<bool>,
    }

    fn parse(text: &str, interner: &mut Interner) -> Result<Script, String> {
        Parser::new(Source::from_bytes(text.as_bytes()))
            .parse_script(&Scope::new_global(), interner)
            .map_err(|error| error.to_string())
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

    /// Check that `wrapped` — code spliced into `(function(input) {\n…\n})` — is
    /// that one function and nothing else: code that closes the function early to
    /// put statements after it is refused.
    pub(super) fn one_function(wrapped: &str) -> Result<(), String> {
        let mut interner = Interner::default();
        let script = parse(wrapped, &mut interner)?;
        match sole_function(script.statements().statements(), &["input"], &interner) {
            Some(_) => Ok(()),
            None => Err("the code is not one function body".to_string()),
        }
    }

    /// Check `factory` — code spliced into
    /// `(function(<slots>) { return function(input) {\n…\n}; })` — and say whether
    /// the code is policed. `None` when the text is not that one function of one
    /// function, does not parse, or is not policed.
    pub(super) fn police(factory: &str, slots: &[String], realm: &Realm) -> Option<Policed> {
        if !realm.sound {
            return None;
        }
        let mut interner = Interner::default();
        let script = parse(factory, &mut interner).ok()?;
        let slot_names: Vec<&str> = slots.iter().map(String::as_str).collect();
        let outer = sole_function(script.statements().statements(), &slot_names, &interner)?;
        let [StatementListItem::Statement(Statement::Return(returned))] = outer.body().statements() else {
            return None;
        };
        let Some(Expression::FunctionExpression(inner)) = returned.target() else { return None };
        if !has_parameters(inner, &["input"], &interner) {
            return None;
        }

        let slot_syms: Vec<Sym> = slots.iter().filter_map(|slot| interner.get(slot.as_str())).collect();
        if slot_syms.len() != slots.len() {
            return None;
        }
        let mut checker = Checker {
            interner: &interner,
            realm,
            slots: &slot_syms,
            collecting: true,
            ok: true,
            declared: HashSet::new(),
            untyped: HashSet::new(),
            sources: Vec::new(),
            numeric: HashSet::new(),
            reads: vec![0; slots.len()],
            member_target: vec![false; slots.len()],
        };
        // Pass one: what the code declares, and what it assigns to each name.
        checker.function(None, outer.parameters(), None);
        checker.function(None, inner.parameters(), Some(inner.body()));
        if !checker.ok || checker.declared.iter().any(|name| realm.globals.contains(&checker.text(*name))) {
            return None;
        }
        checker.settle_numeric();
        // Pass two: the rules.
        checker.collecting = false;
        checker.function(None, inner.parameters(), Some(inner.body()));
        checker.ok.then_some(Policed { reads: checker.reads, member_target: checker.member_target })
    }

    struct Checker<'a> {
        interner: &'a Interner,
        realm: &'a Realm,
        /// The slot names, which are the outer function's parameters.
        slots: &'a [Sym],
        /// Pass one (gather declarations and assignments) or pass two (the rules).
        collecting: bool,
        ok: bool,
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
        member_target: Vec<bool>,
    }

    impl<'a> Checker<'a> {
        fn refuse(&mut self) {
            self.ok = false;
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
            if self.collecting {
                self.declared.insert(name.sym());
                if !typed {
                    self.untyped.insert(name.sym());
                }
            }
        }

        fn declare_binding(&mut self, binding: &Binding, typed: bool) {
            match binding {
                Binding::Identifier(name) => self.declare(*name, typed),
                Binding::Pattern(_) => self.refuse(),
            }
        }

        /// Names are numeric until an assignment says otherwise; an assignment of
        /// a numeric name to another keeps both, so this runs to a fixed point.
        fn settle_numeric(&mut self) {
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

        /// A function: its own name, its parameters, its body.
        fn function(&mut self, name: Option<Identifier>, parameters: &'a FormalParameterList, body: Option<&'a FunctionBody>) {
            if let Some(name) = name {
                self.declare(name, false);
            }
            for parameter in parameters.as_ref() {
                self.declare_binding(parameter.variable().binding(), false);
                if let Some(default) = parameter.variable().init() {
                    self.value(default);
                }
            }
            if let Some(body) = body {
                self.items(body.statements());
            }
        }

        fn items(&mut self, items: &'a [StatementListItem]) {
            for item in items {
                match item {
                    StatementListItem::Statement(statement) => self.statement(statement),
                    StatementListItem::Declaration(Declaration::FunctionDeclaration(function)) => {
                        self.function(Some(function.name()), function.parameters(), Some(function.body()));
                    }
                    StatementListItem::Declaration(Declaration::Lexical(
                        LexicalDeclaration::Const(variables) | LexicalDeclaration::Let(variables),
                    )) => self.variables(variables),
                    StatementListItem::Declaration(_) => self.refuse(),
                }
            }
        }

        fn block(&mut self, block: &'a Block) {
            self.items(block.statement_list().statements());
        }

        fn variables(&mut self, variables: &'a VariableList) {
            for variable in variables.as_ref() {
                self.declare_binding(variable.binding(), true);
                if let (Binding::Identifier(name), Some(init)) = (variable.binding(), variable.init()) {
                    if self.collecting {
                        self.sources.push((name.sym(), init));
                    }
                    self.value(init);
                }
            }
        }

        /// The name a `for…in` or `for…of` assigns to on every turn.
        fn loop_name(&mut self, initializer: &'a IterableLoopInitializer) {
            match initializer {
                IterableLoopInitializer::Identifier(name) => {
                    self.assigned(*name);
                    if self.collecting {
                        self.untyped.insert(name.sym());
                    }
                }
                IterableLoopInitializer::Var(variable) => self.declare_binding(variable.binding(), false),
                IterableLoopInitializer::Let(binding) | IterableLoopInitializer::Const(binding) => {
                    self.declare_binding(binding, false);
                }
                IterableLoopInitializer::Access(_) | IterableLoopInitializer::Pattern(_) => self.refuse(),
            }
        }

        fn statement(&mut self, statement: &'a Statement) {
            match statement {
                Statement::Block(block) => self.block(block),
                Statement::Var(declaration) => self.variables(&declaration.0),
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
                        Some(ForLoopInitializer::Var(declaration)) => self.variables(&declaration.0),
                        Some(ForLoopInitializer::Lexical(lexical)) => {
                            self.variables(lexical.declaration().variable_list());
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
                        self.function(Some(function.name()), function.parameters(), Some(function.body()));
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
                Statement::ForOfLoop(_) | Statement::With(_) => self.refuse(),
            }
        }

        /// A name that is assigned to: it must be the code's own, and not a slot.
        fn assigned(&mut self, name: Identifier) {
            if !self.collecting && (self.slot(name).is_some() || !self.declared.contains(&name.sym())) {
                self.refuse();
            }
        }

        /// A name read as a value.
        fn name_value(&mut self, name: Identifier) {
            if self.collecting {
                return;
            }
            if let Some(slot) = self.slot(name) {
                self.reads[slot] += 1;
            } else if !self.declared.contains(&name.sym())
                && !matches!(self.text(name.sym()).as_str(), "undefined" | "NaN" | "Infinity" | "arguments")
            {
                self.refuse();
            }
        }

        /// Whether reading `name` from a fresh object or a primitive is sure to
        /// give a fresh object or a primitive.
        fn safe_read(&self, name: Sym) -> bool {
            !self.realm.unsafe_reads.contains(&self.text(name))
        }

        /// The object of a property access, as a value. A slot there is noted:
        /// `3.x` does not parse where `slot.x` does.
        fn object(&mut self, target: &'a Expression) {
            if let Expression::Identifier(name) = target {
                if let Some(slot) = self.slot(*name) {
                    self.member_target[slot] = true;
                }
            }
            self.value(target);
        }

        /// A property access whose value is used: `object.name`, `object[key]`.
        fn read(&mut self, access: &'a SimplePropertyAccess) {
            if self.namespace(access.target()).is_none() {
                self.object(access.target());
            }
            self.read_field(access.field(), false);
        }

        /// The field of a read (`method` false) or of a method call.
        fn read_field(&mut self, field: &'a PropertyAccessField, method: bool) {
            let name = match field {
                PropertyAccessField::Const(name) => *name,
                PropertyAccessField::Expr(key) => match key.as_ref() {
                    Expression::Literal(Literal::String(name)) => *name,
                    key => {
                        self.value(key);
                        if !self.collecting && !self.numeric(key) {
                            self.refuse();
                        }
                        return;
                    }
                },
            };
            let allowed = self.safe_read(name) || (method && METHODS.contains(&self.text(name).as_str()));
            if !self.collecting && !allowed {
                self.refuse();
            }
        }

        /// A property access that is written to or deleted: it changes its object,
        /// which is a fresh one.
        fn write(&mut self, access: &'a PropertyAccess) {
            let PropertyAccess::Simple(access) = access else { return self.refuse() };
            self.object(access.target());
            if let PropertyAccessField::Expr(key) = access.field() {
                self.value(key);
            }
        }

        fn call(&mut self, call: &'a Call) {
            match call.function() {
                Expression::Identifier(name) => {
                    let callable = self.slot(*name).is_some()
                        || self.declared.contains(&name.sym())
                        || CALLABLE_GLOBALS.contains(&self.text(name.sym()).as_str());
                    if !self.collecting && !callable {
                        self.refuse();
                    }
                    if let Some(slot) = self.slot(*name) {
                        if !self.collecting {
                            self.reads[slot] += 1;
                        }
                    }
                }
                Expression::PropertyAccess(PropertyAccess::Simple(access)) => {
                    if let Some(namespace) = self.namespace(access.target()) {
                        let allowed = match access.field() {
                            PropertyAccessField::Const(method) => {
                                namespace_call(self.realm, &namespace, &self.text(*method))
                            }
                            PropertyAccessField::Expr(_) => false,
                        };
                        if !self.collecting && !allowed {
                            self.refuse();
                        }
                    } else {
                        self.object(access.target());
                        self.read_field(access.field(), true);
                    }
                }
                function => self.value(function),
            }
            for argument in call.args() {
                self.value(argument);
            }
        }

        fn property_name(&mut self, name: &'a PropertyName) {
            if let PropertyName::Computed(key) = name {
                self.value(key);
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
                                // `{ 3 }` does not parse where `{ slot }` does.
                                if self.slot(*name).is_some() {
                                    self.refuse();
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
                                        self.function(None, method.parameters(), Some(method.body()));
                                    }
                                    _ => self.refuse(),
                                }
                            }
                            PropertyDefinition::SpreadObject(source) => self.value(source),
                            PropertyDefinition::CoverInitializedName(..) => self.refuse(),
                        }
                    }
                }
                Expression::Spread(spread) => self.value(spread.target()),
                Expression::FunctionExpression(function) => {
                    let name = function.name().filter(|_| function.has_binding_identifier());
                    self.function(name, function.parameters(), Some(function.body()));
                }
                Expression::ArrowFunction(function) => {
                    self.function(None, function.parameters(), Some(function.body()));
                }
                Expression::TemplateLiteral(template) => {
                    for element in template.elements() {
                        if let TemplateElement::Expr(part) = element {
                            self.value(part);
                        }
                    }
                }
                Expression::PropertyAccess(PropertyAccess::Simple(access)) => self.read(access),
                Expression::New(new) => {
                    let known = self.global(new.constructor()).is_some_and(|name| CONSTRUCTORS.contains(&name.as_str()));
                    if !self.collecting && !known {
                        self.refuse();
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
                            self.assigned(*name);
                            let typed = matches!(assign.op(), AssignOp::Assign | AssignOp::Add) || logical;
                            if self.collecting && typed {
                                self.sources.push((name.sym(), assign.rhs()));
                            }
                        }
                        // `a.b ||= c` has the value `a.b` had: a read as well.
                        AssignTarget::Access(PropertyAccess::Simple(access)) if logical => self.read(access),
                        AssignTarget::Access(access) => self.write(access),
                        AssignTarget::Pattern(_) => self.refuse(),
                    }
                    self.value(assign.rhs());
                }
                Expression::Unary(unary) => match (unary.op(), unary.target()) {
                    (UnaryOp::Delete, Expression::PropertyAccess(access)) => self.write(access),
                    (UnaryOp::Delete, _) => self.refuse(),
                    // `typeof name` gives a string, whatever the name is.
                    (UnaryOp::TypeOf, Expression::Identifier(name)) => {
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
                _ => self.refuse(),
            }
        }
    }
}

mod template {
    //! A Function's code and its `{{var}}` slots: how a trigger's code is made
    //! from the slot values, and which engine may run it.
    //!
    //! What a slot means is fixed by the text: `{{var}}` reads as the JS literal of
    //! the variable's value ([`literal`]), spliced into the code. Code is run one
    //! of two ways, with the same result:
    //!
    //! - **By text.** Each slot is replaced by its literal, and the text is run in
    //!   an engine made for this one trigger. Any code can run this way.
    //! - **By argument.** Each slot is replaced by a name, the code is compiled
    //!   once into a function of those names, and a trigger passes the values. The
    //!   engine is kept between triggers. Only code that is policed
    //!   ([`super::police`]) and in which a name reads exactly as the literal
    //!   would ([`Slot`]) runs this way.

    use super::police::{police, Realm};
    use crate::runtime::ComponentValue;
    use std::collections::HashMap;

    /// What every slot's name starts with in code run by argument. Code that has
    /// this text itself is run by text.
    const SLOT_PREFIX: &str = "__mf_slot_";

    enum Part {
        Text(String),
        Slot(usize),
    }

    /// One variable the code has a slot for, and where a name in that slot would
    /// not read as the literal does.
    struct Slot {
        variable: String,
        /// The slot is the object of a property access somewhere: `{{x}}.y`. A
        /// number's literal does not parse there (`3.y`).
        member_target: bool,
        /// The slot starts a line somewhere. A literal in parentheses — a negative
        /// number — continues the line before as a call (`a\n(-3)`).
        starts_line: bool,
        /// The slot may be among the code's first statements, where a string
        /// literal is a directive (`"use strict"`).
        may_be_directive: bool,
    }

    /// A Function's code, split at the slots of the variables it has values for.
    pub(super) struct Template {
        parts: Vec<Part>,
        slots: Vec<Slot>,
        /// The code as a function of the slot names that returns the function of
        /// `input`, when the code may run by argument.
        factory: Option<String>,
    }

    impl Template {
        /// Split `code` at the slots of `variables`. A `{{name}}` of another name
        /// stays as text.
        pub(super) fn new<'a>(code: &str, variables: impl Iterator<Item = &'a String>, realm: &Realm) -> Self {
            let mut names: Vec<&String> = variables.collect();
            // The longest first, so that no name's pattern hides another's.
            names.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
            let patterns: Vec<String> = names.iter().map(|name| format!("{{{{{name}}}}}")).collect();

            let mut parts = Vec::new();
            let mut slots: Vec<Slot> = Vec::new();
            let mut text = String::new();
            let mut rest = code;
            while let Some(first) = rest.chars().next() {
                let found = if first == '{' { patterns.iter().position(|pattern| rest.starts_with(pattern.as_str())) } else { None };
                let Some(found) = found else {
                    text.push(first);
                    rest = &rest[first.len_utf8()..];
                    continue;
                };
                let before = &code[..code.len() - rest.len()];
                let starts_line = starts_line(before);
                let may_be_directive = starts_line && may_be_directive(before);
                let index = slots.iter().position(|slot| &slot.variable == names[found]).unwrap_or_else(|| {
                    slots.push(Slot {
                        variable: names[found].clone(),
                        member_target: false,
                        starts_line: false,
                        may_be_directive: false,
                    });
                    slots.len() - 1
                });
                slots[index].starts_line |= starts_line;
                slots[index].may_be_directive |= may_be_directive;
                parts.push(Part::Text(std::mem::take(&mut text)));
                parts.push(Part::Slot(index));
                rest = &rest[patterns[found].len()..];
            }
            parts.push(Part::Text(text));

            let mut template = Self { parts, slots, factory: None };
            template.factory = template.policed_factory(code, realm);
            template
        }

        /// The code as a function of its slot names, when it is policed and every
        /// slot is read as a value: a slot in a string, a comment or a name
        /// (`x{{y}}`) is not, and only its literal can stand there.
        fn policed_factory(&mut self, code: &str, realm: &Realm) -> Option<String> {
            if code.contains(SLOT_PREFIX) {
                return None;
            }
            let names: Vec<String> = (0..self.slots.len()).map(|slot| format!("{SLOT_PREFIX}{slot}__")).collect();
            let body = self.render(|slot| names[slot].clone());
            let factory = format!("(function({}) {{ return function(input) {{\n{body}\n}}; }})", names.join(", "));
            let policed = police(&factory, &names, realm)?;
            for (slot, reads) in policed.reads.iter().enumerate() {
                let written = self.parts.iter().filter(|part| matches!(part, Part::Slot(index) if *index == slot)).count();
                if *reads != written {
                    return None;
                }
            }
            for (slot, member_target) in self.slots.iter_mut().zip(policed.member_target) {
                slot.member_target = member_target;
            }
            Some(factory)
        }

        fn render(&self, slot: impl Fn(usize) -> String) -> String {
            let mut code = String::new();
            for part in &self.parts {
                match part {
                    Part::Text(text) => code.push_str(text),
                    Part::Slot(index) => code.push_str(&slot(*index)),
                }
            }
            code
        }

        /// The code with each slot's literal in it: what runs by text.
        pub(super) fn text(&self, variables: &HashMap<String, ComponentValue>) -> String {
            self.render(|slot| variables.get(&self.slots[slot].variable).map(literal).unwrap_or_default())
        }

        /// The compiled form and its arguments, when this trigger may run by
        /// argument: the code is policed, and with these values every slot's name
        /// reads as its literal would.
        pub(super) fn by_argument<'a>(
            &'a self,
            variables: &'a HashMap<String, ComponentValue>,
        ) -> Option<(&'a str, Vec<&'a ComponentValue>)> {
            let factory = self.factory.as_deref()?;
            let mut values = Vec::with_capacity(self.slots.len());
            for slot in &self.slots {
                let value = variables.get(&slot.variable)?;
                let same = match value {
                    ComponentValue::Bool(_) => true,
                    // `(-3)` where `3` would be: a call of the line before.
                    ComponentValue::Number(n) => !(slot.member_target || slot.starts_line && n.is_sign_negative()),
                    ComponentValue::String(_) => !slot.may_be_directive,
                    // A literal makes a new array or object each time it is
                    // evaluated; a name gives the same one.
                    ComponentValue::Array(_) | ComponentValue::Rgba { .. } => false,
                };
                if !same {
                    return None;
                }
                values.push(value);
            }
            Some((factory, values))
        }
    }

    /// Whether what follows `before` starts a line: only spaces lie between it and
    /// the line's start, or a comment's end (which may hide a line break).
    fn starts_line(before: &str) -> bool {
        let line = before.trim_end_matches([' ', '\t', '\r']);
        line.is_empty() || line.ends_with(['\n', '\u{2028}', '\u{2029}']) || line.ends_with("*/")
    }

    /// Whether a statement after `before` may still be a directive: every line so
    /// far is empty or starts with a string or a comment.
    fn may_be_directive(before: &str) -> bool {
        before.lines().all(|line| {
            let line = line.trim_start();
            line.is_empty() || line.starts_with(['"', '\'', '/', '*'])
        })
    }

    /// A `ComponentValue` as a JS literal: what a `{{var}}` slot reads as. Every
    /// value reads back as itself: `NaN` and the infinities by their JavaScript
    /// names, a negative number in parentheses (so `a -{{x}}` with `x` = -1 is
    /// `a -(-1)`), and text as a JSON string literal (line breaks and control
    /// characters escaped).
    pub(super) fn literal(value: &ComponentValue) -> String {
        match value {
            ComponentValue::Number(n) if n.is_nan() => "NaN".to_string(),
            ComponentValue::Number(n) if n.is_infinite() => {
                if *n > 0.0 { "Infinity" } else { "(-Infinity)" }.to_string()
            }
            ComponentValue::Number(n) if n.is_sign_negative() => format!("({n})"),
            ComponentValue::Number(n) => n.to_string(),
            ComponentValue::Bool(b) => b.to_string(),
            ComponentValue::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()),
            ComponentValue::Array(arr) => {
                let items: Vec<String> = arr.iter().map(literal).collect();
                format!("[{}]", items.join(","))
            }
            ComponentValue::Rgba { r, g, b, a } => {
                format!("{{\"r\":{r},\"g\":{g},\"b\":{b},\"a\":{a}}}")
            }
        }
    }

    #[cfg(test)]
    impl Template {
        pub(super) fn is_policed(&self) -> bool {
            self.factory.is_some()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::police::built_ins;
    use super::*;
    use boa_engine::property::PropertyDescriptor;

    fn node(code: &str) -> Function {
        Function::new("f".to_string(), FunctionConfig { code: code.to_string() })
    }

    /// What one trigger of `function` on `input` leaves as the node's value, or
    /// the error it logs.
    fn trigger(function: &mut Function, input: impl Into<ComponentValue>) -> Result<ComponentValue, String> {
        function.run(&input.into()).map(|value| js_value_to_component_value(&value)).map_err(|e| e.to_string())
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
        Template::new(code, [].iter(), realm()).is_policed()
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
    // Nothing of one trigger is there for the next.
    // ---------------------------------------------------------------------------

    #[test]
    fn a_global_one_trigger_makes_is_gone_for_the_next() {
        let code = "var seen = [typeof leaked, typeof other, typeof third].join(); \
                    leaked = input; globalThis.other = 1; this.third = 2; return seen + typeof leaked;";
        let each = text("undefined,undefined,undefinednumber");
        assert_eq!(triggers(code, [7.0, 8.0, 9.0]), [each.clone(), each.clone(), each]);
    }

    #[test]
    fn a_global_made_by_a_trigger_that_throws_is_gone_too() {
        let code = "if (input === 1) { leaked = 1; throw new Error('no'); } return typeof leaked;";
        let [first, second] = triggers(code, [1.0, 2.0]);
        assert!(first.is_err());
        assert_eq!(second, text("undefined"));
    }

    #[test]
    fn a_built_in_one_trigger_replaces_is_back_for_the_next() {
        // `JSON = null` broke every later trigger that returned an object.
        let code = "if (input === 1) { JSON = null; return 1; } return { a: input };";
        assert_eq!(triggers(code, [1.0, 2.0]), [number(1.0), text("{\"a\":2}")]);
        let code = "if (input === 1) { Number = isNaN = String = null; return 1; } return toNumber('5') + toString(1);";
        assert_eq!(triggers(code, [1.0, 2.0]), [number(1.0), text("51")]);
    }

    #[test]
    fn a_property_put_on_a_built_in_is_gone_for_the_next_trigger() {
        let counted = "Math.n = (Math.n || 0) + 1; return Math.n;";
        assert_eq!(triggers(counted, [0.0, 0.0, 0.0]), [number(1.0), number(1.0), number(1.0)]);
        // This grew by a megabyte a trigger for as long as the flow ran.
        let hoard = "Math.h = (Math.h || '') + 'x'.repeat(1000000); return Math.h.length;";
        assert_eq!(triggers(hoard, [0.0, 0.0, 0.0]), [number(1e6), number(1e6), number(1e6)]);
        let on_a_method = "var f = [].map; f.n = (f.n || 0) + 1; return f.n;";
        assert_eq!(triggers(on_a_method, [0.0, 0.0]), [number(1.0), number(1.0)]);
    }

    #[test]
    fn a_property_put_on_the_code_itself_is_gone_for_the_next_trigger() {
        let code = "var f = arguments.callee; f.n = (f.n || 0) + 1; return f.n;";
        assert!(is_policed(code), "each call of a kept engine has a function of its own");
        assert_eq!(triggers(code, [0.0, 0.0, 0.0]), [number(1.0), number(1.0), number(1.0)]);
    }

    #[test]
    fn a_prototype_one_trigger_extends_is_as_it_was_for_the_next() {
        // Within the trigger the extension works, as it does in any engine.
        let code = "var had = typeof [].twice; \
                    Array.prototype.twice = function() { return this.length * 2; }; \
                    return had + [1, 2].twice();";
        assert_eq!(triggers(code, [0.0, 0.0]), [text("undefined4"), text("undefined4")]);
    }

    #[test]
    fn a_built_in_one_trigger_locks_or_reparents_is_as_it_was_for_the_next() {
        let code = "var was = [Object.isFrozen(Math), Object.isExtensible(Array.prototype), \
                               Object.getPrototypeOf(JSON) === Object.prototype, typeof Math.max].join(); \
                    Object.freeze(Math); Object.preventExtensions(Array.prototype); \
                    Object.setPrototypeOf(JSON, null); delete Math.max; return was;";
        let each = text("false,true,true,function");
        assert_eq!(triggers(code, [0.0, 0.0]), [each.clone(), each]);
    }

    #[test]
    fn a_utility_one_trigger_replaces_is_back_for_the_next() {
        let assigned = "if (input === 1) { toNumber = function() { return 99; }; } return toNumber('5');";
        assert_eq!(triggers(assigned, [1.0, 2.0]), [number(99.0), number(5.0)]);
        // Defined so that assigning the utility back would fail.
        let locked = "if (input === 1) { Object.defineProperty(globalThis, 'toNumber', \
                      { value: function() { return 99; }, writable: false, configurable: false }); } \
                      return toNumber('5');";
        assert_eq!(triggers(locked, [1.0, 2.0]), [number(99.0), number(5.0)]);
    }

    #[test]
    fn a_global_that_cannot_be_deleted_is_gone_for_the_next_trigger() {
        let code = "if (input === 1) { Object.defineProperty(globalThis, 'keep', { value: 7, configurable: false }); } \
                    return typeof keep;";
        assert_eq!(triggers(code, [1.0, 2.0]), [text("number"), text("undefined")]);
        let symbol = "var s = Symbol.for('s'); globalThis[s] = (globalThis[s] || 0) + 1; return globalThis[s];";
        assert_eq!(triggers(symbol, [0.0, 0.0]), [number(1.0), number(1.0)]);
    }

    #[test]
    fn code_that_closes_its_function_declares_nothing() {
        // The text after the `})` was a script of its own: `let leak` became a
        // global binding no call could delete, and compiling again failed.
        let code = "return 0;\n}); let leak = 0; (function(input) {\nleak += 1; return leak + {{k}};";
        let mut function = node(code);
        function.set_variable("k", ComponentValue::Number(0.0));
        for k in [0.0, 0.0, 100.0] {
            function.set_variable("k", ComponentValue::Number(k));
            let error = trigger(&mut function, 0.0).unwrap_err();
            assert!(error.contains("not one function body"), "{error}");
        }
        assert_eq!(triggers("return typeof leak;", [0.0]), [text("undefined")]);
        let error = trigger(&mut node("return 1;\n}, function(input) {\nreturn 2;"), 0.0).unwrap_err();
        assert!(error.contains("not one function body"), "{error}");
        assert!(trigger(&mut node("return 1;\n}\nfunction other(input) {"), 0.0).is_err());
    }

    #[test]
    fn a_promise_callback_never_runs() {
        let code = "Promise.resolve().then(function() { Array.prototype.late = 1; }); return typeof [].late;";
        assert_eq!(triggers(code, [0.0, 0.0]), [text("undefined"), text("undefined")]);
    }

    // ---------------------------------------------------------------------------
    // Which code keeps its engine.
    // ---------------------------------------------------------------------------

    /// Code a kept engine may run: it cannot change what the engine had.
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
    ];

    /// Code that reaches for what an engine had before the call, or that the
    /// checker cannot follow: each must run in an engine of its own.
    const NOT_POLICED: &[&str] = &[
        "JSON = null; return 1;",
        "x = 1; return 1;",
        "undefined = 1; return 1;",
        "NaN++; return 1;",
        "Math.h = 1; return 1;",
        "Math.max.n = 1; return 1;",
        "delete Math.max; return 1;",
        "delete Math; return 1;",
        "return this;",
        "return (function() { return this; })();",
        "return ({ get x() { return this; } }).x;",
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
        "return new Date();",
        "return new Map();",
        "return new input();",
        "with ({}) {} return 1;",
        "class A {} return 1;",
        "function* g() {} return 1;",
        "async function f() {} return 1;",
        "return (async () => 1)();",
        "function tag() {} return tag`x`;",
        "return input?.x;",
        "var { a } = input; return a;",
        "var [a] = [input]; return a;",
        "[input.x] = [1]; return 1;",
        "return typeof Reflect.ownKeys;",
        "return Math['max'].name;",
        "return Object['keys'];",
        "return Math[0, 'max'];",
        "label: for (;;) { break label; } return super.x;",
        "return import('x');",
        "return new.target;",
        "return __mf_slot_0__;",
    ];

    #[test]
    fn the_engine_the_checker_knows_is_the_engine_as_made() {
        assert!(realm().is_sound());
    }

    #[test]
    fn ordinary_code_keeps_its_engine() {
        for code in POLICED {
            assert!(is_policed(code), "should be policed: {code}");
            let mut function = node(code);
            for input in [1.0, 2.0, 3.0] {
                let _ = trigger(&mut function, input);
            }
            assert_eq!(function.engine.as_ref().map(|engine| engine.calls), Some(3), "one engine: {code}");
        }
    }

    #[test]
    fn code_that_reaches_a_built_in_gets_an_engine_of_its_own() {
        for code in NOT_POLICED {
            assert!(!is_policed(code), "should not be policed: {code}");
            let mut function = node(code);
            let _ = trigger(&mut function, 1.0);
            assert!(function.engine.is_none(), "no kept engine: {code}");
        }
    }

    /// The proof's claim, checked on the engine itself: after policed code ran,
    /// every built-in — its properties, their values and attributes, its
    /// prototype, whether it can be extended — is as it was.
    #[test]
    fn policed_code_leaves_every_built_in_as_it_was() {
        for code in POLICED {
            let template = Template::new(code, [].iter(), realm());
            let no_variables = HashMap::new();
            let (factory, slots) = template.by_argument(&no_variables).expect("policed");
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
                Array.of(1), [1].map(function(x) { return x; }), [[1]].flat(), { get a() { return 1; }, b() {} }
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
        assert_eq!(index, 31);
    }

    /// What the code's own syntax makes is made anew by every trigger, in a kept
    /// engine too: a mark one trigger leaves on it is not there for the next.
    #[test]
    fn what_a_trigger_makes_is_made_anew_by_the_next() {
        let code = "function declared() {}                 var made = [/x/g, [], {}, function() {}, () => 0, declared, arguments, arguments.callee,                             new Error('e'), 'ab'.split(''), JSON.parse('{}'), /x/g.exec('x'), [1].entries()];                 var marked = 0;                 for (var i = 0; i < made.length; i++) { if (made[i].mark) { marked++; } made[i].mark = 1; }                 var re = /x/g; var last = re.lastIndex; re.test('xx');                 return marked + last;";
        assert!(is_policed(code));
        assert_eq!(triggers(code, [0.0, 0.0, 0.0]), [number(0.0), number(0.0), number(0.0)]);
        // boa keeps no record of the last match on `RegExp` itself.
        let statics = "return [typeof RegExp.$1, typeof RegExp.lastMatch, typeof RegExp.input].join();";
        assert_eq!(triggers(statics, [0.0]), [text("undefined,undefined,undefined")]);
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
    fn a_kept_engine_that_gained_a_global_is_replaced() {
        // The one global policed code can make: an assignment to a name outside
        // the block that declares it.
        let code = "{ let stray = 1; } var was = typeof stray; stray = 2; return was;";
        assert!(is_policed(code));
        let mut function = node(code);
        assert_eq!(trigger(&mut function, 0.0), text("undefined"));
        assert!(function.engine.is_none(), "the engine with the global is dropped");
        assert_eq!(trigger(&mut function, 0.0), text("undefined"));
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
    fn code_with_slots_that_is_not_policed_compiles_into_no_kept_engine() {
        let mut function = node("this.x = {{msg}}; return x.length;");
        for i in 0..20u32 {
            function.set_variable("msg", ComponentValue::String(format!("payload-{i}")));
            assert_eq!(trigger(&mut function, 0.0), number(format!("payload-{i}").len() as f64));
            assert!(function.engine.is_none());
        }
    }

    #[test]
    fn a_kept_engine_is_replaced_after_its_compiles() {
        // Each new variable is a new text for the kept engine.
        let mut code = String::from("return input");
        for i in 0..=ENGINE_COMPILES {
            code.push_str(&format!(" + {{{{v{i}}}}}"));
        }
        let mut function = node(&code);
        let mut most = 0;
        for i in 0..=ENGINE_COMPILES {
            function.set_variable(&format!("v{i}"), ComponentValue::Number(1.0));
            let _ = trigger(&mut function, 0.0);
            most = most.max(function.engine.as_ref().map_or(0, |engine| engine.compiles));
        }
        assert!(most < ENGINE_COMPILES, "{most}");
        assert_eq!(trigger(&mut function, 0.0), number(f64::from(ENGINE_COMPILES) + 1.0));
    }

    #[test]
    fn a_slot_value_is_never_read_as_code() {
        // One value naming another slot stays the text it is.
        let mut function = node("return {{a}} + '|' + {{b}};");
        function.set_variable("a", ComponentValue::String("{{b}}".to_string()));
        function.set_variable("b", ComponentValue::String("\" + input + \"".to_string()));
        assert_eq!(trigger(&mut function, 7.0), text("{{b}}|\" + input + \""));
        // And the same when the code runs by text.
        let mut function = node("this.x = 1; return {{a}} + '|' + {{b}};");
        function.set_variable("a", ComponentValue::String("{{b}}".to_string()));
        function.set_variable("b", ComponentValue::String("\" + input + \"".to_string()));
        assert_eq!(trigger(&mut function, 7.0), text("{{b}}|\" + input + \""));
    }

    /// What `code` gives when each slot is replaced by its literal and the text is
    /// run in a new engine — what a `{{var}}` slot means.
    fn by_text(code: &str, variables: &[(&str, ComponentValue)], input: &ComponentValue) -> Result<ComponentValue, ()> {
        let mut code = code.to_string();
        for (name, value) in variables {
            code = code.replace(&format!("{{{{{name}}}}}"), &super::template::literal(value));
        }
        let mut engine = Engine::new();
        let function = engine.context.eval(Source::from_bytes(format!("(function(input) {{\n{code}\n}})").as_bytes()));
        function.and_then(|function| engine.apply(&function, input)).map(|value| js_value_to_component_value(&value)).map_err(|_| ())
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

    /// Whatever engine runs the code, a trigger gives what the code gives by text
    /// in a new engine: for ordinary code, and for a slot wherever it stands.
    #[test]
    fn a_trigger_gives_what_the_text_gives_in_a_new_engine() {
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
        for code in with_a_slot {
            for value in values() {
                let mut function = node(code);
                function.set_variable("k", value.clone());
                for input in [ComponentValue::Number(1.0), ComponentValue::Number(5.0)] {
                    let expected = by_text(code, &[("k", value.clone())], &input);
                    let got = trigger(&mut function, input.clone()).map_err(|_| ());
                    assert!(same(&got, &expected), "`{code}` with k = {value:?}: {got:?}, by text {expected:?}");
                }
            }
        }
        // (`new Date()` is a new value each time.)
        for code in POLICED.iter().chain(NOT_POLICED).filter(|code| !code.contains("Date")) {
            let mut function = node(code);
            for input in values() {
                let expected = by_text(code, &[], &input);
                let got = trigger(&mut function, input.clone()).map_err(|_| ());
                assert!(same(&got, &expected), "`{code}` on {input:?}: {got:?}, by text {expected:?}");
            }
        }
    }

    #[test]
    fn an_input_arrives_as_the_value_its_literal_reads_back_as() {
        let cases = [
            (ComponentValue::Number(-0.0), "Object.is(input, -0)"),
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
            // As a slot value, by argument and (with `this`) by text.
            for prefix in ["", "this;"] {
                let mut function = node(&format!("{prefix} var input = {{{{k}}}}; return {check};"));
                function.set_variable("k", input.clone());
                assert_eq!(trigger(&mut function, 0.0), Ok(ComponentValue::Bool(true)), "{input:?} in a slot");
            }
        }
    }

    // ---------------------------------------------------------------------------
    // Errors and limits.
    // ---------------------------------------------------------------------------

    #[test]
    fn an_error_in_one_trigger_does_not_poison_the_next() {
        let broken = [
            "throw new Error('no');",
            "return nope.nope;",
            "while (true) {} return 1;",
            "function f() { return f(); } return f();",
            "return { toJSON: function() { while (true) {} } };",
            "return { toJSON: function f() { return f(); } };",
        ];
        // In a kept engine, and (with `this`) in an engine per trigger.
        for prefix in ["", "this;"] {
            for fault in broken {
                let code = format!("{prefix} if (input === 1) {{ {fault} }} return input * 2;");
                // (An unknown name is not policed either way.)
                assert_eq!(is_policed(&code), prefix.is_empty() && !fault.contains("nope"), "{code}");
                let [before, failed, after, again] = triggers(&code, [21.0, 1.0, 21.0, 4.0]);
                assert!(failed.is_err(), "{code}");
                assert_eq!([before, after, again], [number(42.0), number(42.0), number(8.0)], "{code}");
            }
        }
        // Code that does not parse fails every time, and takes nothing with it.
        assert!(triggers("return (;", [1.0, 2.0]).iter().all(Result::is_err));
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
        for prefix in ["", "this;"] {
            let [first, second, third] = triggers(&format!("{prefix} {code}"), [1.0, 1.0, 2.0]);
            assert_eq!([first, second], [number(6000.0), number(6000.0)]);
            assert!(third.unwrap_err().contains("loop iteration limit"));
        }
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
        for prefix in ["", "this;"] {
            // A `toJSON` is a call of its own, with its own count.
            let code = format!("{prefix} var s = 0; for (var i = 0; i < 9000; i++) s++; return {{ toJSON: {spin} }};");
            let [within, beyond, after] = triggers(&code, [1.0, 2.0, 1.0]);
            assert_eq!([within, after], [text("9000"), text("9000")], "{code}");
            assert!(beyond.unwrap_err().contains("loop iteration limit"), "{code}");
            let code = format!("{prefix} return {{ toJSON: function f() {{ return f(); }} }};");
            assert!(triggers(&code, [0.0])[0].is_err(), "{code}");
        }
    }

    #[test]
    fn endless_recursion_throws() {
        assert!(triggers("function f() { return f(); } return f();", [0.0])[0].is_err());
    }
}

#[cfg(test)]
mod sim_tests {
    use crate::firmata::sim::rig::{edge, node, SimRig};
    use crate::firmata::sim::{BoardLayout, SimBoard};
    use crate::runtime::ComponentValue;
    use serde_json::json;

    /// A Function running `code`, with a Constant 3 on its `{{k}}` slot.
    fn function(code: &str) -> SimRig {
        let mut rig = SimRig::connect(SimBoard::new(BoardLayout::uno()));
        rig.apply_flow(
            vec![node("f", "Function", json!({ "code": code })), node("k", "Constant", json!({ "value": -3 }))],
            vec![edge("k", "value", "f", "k")],
        );
        rig.take_events();
        rig
    }

    /// What `f` sends on `value` for each of `inputs`, in turn.
    fn sends(rig: &mut SimRig, inputs: Vec<ComponentValue>) -> Vec<ComponentValue> {
        let mut sent = Vec::new();
        for input in inputs {
            rig.dispatch("f", "trigger", input);
            sent.extend(
                rig.take_events()
                    .into_iter()
                    .filter(|e| e.source.as_ref() == "f" && e.source_handle.as_ref() == "value")
                    .map(|e| e.value),
            );
        }
        sent
    }

    /// An infinite or `NaN` input reaches the code as itself, where it was
    /// rendered `inf` (an unknown name, so the call threw).
    #[test]
    fn an_infinite_or_nan_input_is_itself_in_the_code() {
        let mut rig = function("return input === Infinity ? 1 : input === -Infinity ? 2 : isNaN(input) ? 3 : 4;");
        let got = sends(&mut rig, vec![f64::INFINITY.into(), f64::NEG_INFINITY.into(), f64::NAN.into()]);
        assert_eq!(got, [ComponentValue::Number(1.0), ComponentValue::Number(2.0), ComponentValue::Number(3.0)]);
    }

    /// Text with a line break or a quote reaches the code as itself.
    #[test]
    fn a_text_input_with_a_line_break_is_itself_in_the_code() {
        let mut rig = function("return input.length;");
        let got = sends(&mut rig, vec![ComponentValue::String("a\n\"b\"\\".to_string())]);
        assert_eq!(got, [ComponentValue::Number(6.0)]);
    }

    /// A negative template value is a number, whatever precedes the slot.
    #[test]
    fn a_negative_template_value_reads_as_a_number() {
        let mut rig = function("return input -{{k}};");
        assert_eq!(sends(&mut rig, vec![1.0.into()]), [ComponentValue::Number(4.0)]);
    }

    /// A `//` comment on the last line ends at the line's end.
    #[test]
    fn a_comment_on_the_last_line_does_not_swallow_the_call() {
        let mut rig = function("return input + 1; // done");
        assert_eq!(sends(&mut rig, vec![1.0.into()]), [ComponentValue::Number(2.0)]);
    }

    /// An undeclared global one trigger makes is not there for the next.
    #[test]
    fn a_global_does_not_leak_between_triggers() {
        let mut rig = function("if (typeof seen === 'undefined') { seen = 0; } seen += 1; return seen + input;");
        let got = sends(&mut rig, vec![10.0.into(), 20.0.into(), 30.0.into()]);
        assert_eq!(got, [ComponentValue::Number(11.0), ComponentValue::Number(21.0), ComponentValue::Number(31.0)]);
    }

    /// A `{{var}}` slot follows its source: the code runs on the value the
    /// slot holds at each trigger.
    #[test]
    fn a_template_slot_follows_its_variable() {
        let mut rig = function("return input + {{k}};");
        assert_eq!(sends(&mut rig, vec![1.0.into()]), [ComponentValue::Number(-2.0)]);
        rig.dispatch("f", "k", ComponentValue::Number(10.0));
        assert_eq!(sends(&mut rig, vec![1.0.into()]), [ComponentValue::Number(11.0)]);
        rig.dispatch("f", "k", ComponentValue::String("x".to_string()));
        assert_eq!(sends(&mut rig, vec![1.0.into()]), [ComponentValue::String("1x".to_string())]);
        rig.dispatch("f", "k", ComponentValue::Number(-3.0));
        assert_eq!(sends(&mut rig, vec![2.0.into()]), [ComponentValue::Number(-1.0)]);
    }

    /// A trigger that throws — an error, an endless loop — leaves the next
    /// trigger to run as if it had not happened.
    #[test]
    fn an_error_in_one_trigger_does_not_poison_the_next() {
        let mut rig = function(
            "if (input === 1) throw new Error('no'); if (input === 2) { while (true) {} } return input * 2;",
        );
        let got = sends(&mut rig, vec![5.0.into(), 1.0.into(), 6.0.into(), 2.0.into(), 7.0.into()]);
        assert_eq!(got, [ComponentValue::Number(10.0), ComponentValue::Number(12.0), ComponentValue::Number(14.0)]);
    }

    /// A call that throws sends nothing — not even the `NaN` held before,
    /// which never equals itself.
    #[test]
    fn a_call_that_throws_sends_nothing() {
        let mut rig = function("if (input > 5) throw new Error('no'); return 0 / 0;");
        let got = sends(&mut rig, vec![1.0.into(), 9.0.into(), 9.0.into()]);
        assert_eq!(got.len(), 1, "{got:?}");
        assert!(got[0].as_number().is_some_and(f64::is_nan), "{got:?}");
    }
}
