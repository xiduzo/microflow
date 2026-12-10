//! Function Component — Transformation. Runs user JS: `trigger` (input → JS
//! `input`), `{{var}}` template inputs, `value` (output).
//!
//! The node holds its code as a [`FunctionScript`]; the JS engine behind it is
//! the host's ([`function_code`](crate::function_code), ADR-0059): boa in
//! process on the desktop, boa in a wasm module of its own in the browser.
//! Either way the script is the same code (`function_code::Script`), so the
//! node behaves the same.
//!
//! Refused code never runs, and the node says why on its badge. A node built
//! before its host had an engine keeps its code and its slot values, says so on
//! its badge, and makes its script at its next message.

use super::config::FunctionConfig;
use crate::function_code::{make_script, FunctionScript};
use crate::runtime::{
    Component, ComponentBase, ComponentBuilder, ComponentValue, DiagnosticLevel, RuntimeContext, RuntimeError,
};
use std::collections::HashMap;

/// What the badge says while the node waits for a JS engine.
pub(crate) const NO_ENGINE_YET: &str = "The JavaScript engine is still loading; this code runs once it is there.";

pub(crate) struct Function {
    base: ComponentBase,
    code: String,
    /// The code as the engine holds it; `None` until there is an engine.
    script: Option<Box<dyn FunctionScript>>,
    /// Slot values that came before the script, handed to it when it is made.
    waiting: HashMap<String, ComponentValue>,
}

impl Function {
    #[must_use]
    pub(crate) fn new(id: String, config: &FunctionConfig) -> Self {
        Self {
            base: ComponentBase::new(id, ComponentValue::Number(0.0)),
            script: make_script(&config.code),
            code: config.code.clone(),
            waiting: HashMap::new(),
        }
    }

    /// Say on the badge why the code does not run, that it waits for an
    /// engine, or nothing.
    fn report(&self, ctx: &mut RuntimeContext) {
        match self.script.as_ref().map(|script| script.problem()) {
            Some(None) => ctx.clear_diagnostic(),
            Some(Some(problem)) => ctx.report_diagnostic(DiagnosticLevel::Error, problem.to_string()),
            None => ctx.report_diagnostic(DiagnosticLevel::Warning, NO_ENGINE_YET),
        }
    }

    /// The script, made now if the host has an engine since the node was
    /// built.
    fn script(&mut self, ctx: &mut RuntimeContext) -> Option<&mut Box<dyn FunctionScript>> {
        if self.script.is_none() {
            let mut script = make_script(&self.code)?;
            for (name, value) in self.waiting.drain() {
                script.set_variable(&name, value);
            }
            self.script = Some(script);
            self.report(ctx);
        }
        self.script.as_mut()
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

    /// Say on the node's badge why its code does not run, or clear what an
    /// earlier build of the node said.
    fn on_start(&mut self, ctx: &mut RuntimeContext) -> Result<(), RuntimeError> {
        self.report(ctx);
        Ok(())
    }

    fn dispatch(&mut self, method: &str, args: ComponentValue, ctx: &mut RuntimeContext) -> Result<(), RuntimeError> {
        match method {
            "trigger" => {
                let outcome = self.script(ctx).and_then(|script| script.run(&args));
                match outcome {
                    Some(Ok(value)) => self.base.set_value(value),
                    // The value stays as it is and nothing is sent: a call
                    // that throws emits nothing (a held `NaN` included).
                    Some(Err(e)) => log::warn!("[Function] {} JS error: {e}", self.base.id),
                    // Refused code, a slot still without a value, or no engine yet.
                    None => {}
                }
            }
            var_name => match self.script(ctx) {
                Some(script) => script.set_variable(var_name, args),
                None => {
                    self.waiting.insert(var_name.to_string(), args);
                }
            },
        }
        Ok(())
    }
}

impl ComponentBuilder for Function {
    type Config = FunctionConfig;
    fn build(id: String, config: Self::Config) -> Result<Self, RuntimeError> {
        Ok(Self::new(id, &config))
    }
}

#[cfg(all(test, feature = "js"))]
mod sim_tests {
    //! Each test runs twice: on boa in process, and on boa behind an
    //! installed [`FunctionEngine`] whose every value crosses as the browser's
    //! do — through [`wire`] and the problem's JSON — so the two paths cannot
    //! part.
    use crate::function_code::{
        install_function_engine, uninstall_function_engine, wire, FunctionCodeProblem, FunctionEngine, FunctionScript,
        Script,
    };
    use crate::firmata::sim::rig::{edge, node, SimRig};
    use crate::firmata::sim::{BoardLayout, SimBoard};
    use crate::runtime::ComponentValue;
    use serde_json::json;
    use std::rc::Rc;

    /// boa, reached as the browser reaches it in its own module.
    struct AcrossModules;

    struct AcrossScript(Script);

    impl FunctionEngine for AcrossModules {
        fn script(&self, code: &str) -> Box<dyn FunctionScript> {
            Box::new(AcrossScript(Script::new(code)))
        }
    }

    fn across(value: &ComponentValue) -> ComponentValue {
        wire::decode_value(&wire::encode_value(value)).expect("a value")
    }

    impl FunctionScript for AcrossScript {
        fn problem(&self) -> Option<FunctionCodeProblem> {
            let json = serde_json::to_string(&self.0.problem()?).expect("json");
            Some(serde_json::from_str(&json).expect("a problem"))
        }

        fn set_variable(&mut self, name: &str, value: ComponentValue) {
            self.0.set_variable(name, across(&value));
        }

        fn run(&mut self, input: &ComponentValue) -> Option<Result<ComponentValue, String>> {
            let outcome = self.0.run(&across(input));
            wire::decode_outcome(&wire::encode_outcome(outcome.as_ref()))
        }
    }

    /// `test` in process, then across modules.
    fn on_both_paths(test: impl Fn()) {
        test();
        install_function_engine(Rc::new(AcrossModules));
        test();
        uninstall_function_engine();
    }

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
        on_both_paths(|| {
            let mut rig = function("return input === Infinity ? 1 : input === -Infinity ? 2 : isNaN(input) ? 3 : 4;");
            let got = sends(&mut rig, vec![f64::INFINITY.into(), f64::NEG_INFINITY.into(), f64::NAN.into()]);
            assert_eq!(got, [ComponentValue::Number(1.0), ComponentValue::Number(2.0), ComponentValue::Number(3.0)]);
        });
    }

    /// Text with a line break or a quote reaches the code as itself.
    #[test]
    fn a_text_input_with_a_line_break_is_itself_in_the_code() {
        on_both_paths(|| {
            let mut rig = function("return input.length;");
            let got = sends(&mut rig, vec![ComponentValue::String("a\n\"b\"\\".to_string())]);
            assert_eq!(got, [ComponentValue::Number(6.0)]);
        });
    }

    /// A negative template value is a number, whatever precedes the slot.
    #[test]
    fn a_negative_template_value_reads_as_a_number() {
        on_both_paths(|| {
            let mut rig = function("return input -{{k}};");
            assert_eq!(sends(&mut rig, vec![1.0.into()]), [ComponentValue::Number(4.0)]);
        });
    }

    /// A `//` comment on the last line ends at the line's end.
    #[test]
    fn a_comment_on_the_last_line_does_not_swallow_the_call() {
        on_both_paths(|| {
            let mut rig = function("return input + 1; // done");
            assert_eq!(sends(&mut rig, vec![1.0.into()]), [ComponentValue::Number(2.0)]);
        });
    }

    /// Code that would make a global is refused: it sends nothing, and the
    /// node says why on its badge.
    #[test]
    fn refused_code_sends_nothing_and_says_why() {
        on_both_paths(|| {
            let mut rig = function("if (typeof seen === 'undefined') { seen = 0; } seen += 1; return seen + input;");
            let got = sends(&mut rig, vec![10.0.into(), 20.0.into()]);
            assert!(got.is_empty(), "{got:?}");
            let diagnostics = rig.diagnostics();
            let said = diagnostics.iter().find(|d| d.node == "f").expect("a diagnostic for f");
            let message = said.message.as_deref().unwrap_or_default();
            assert!(message.starts_with("Line 1: `seen` isn't declared"), "{message}");
        });
    }

    /// A `{{var}}` slot follows its source: the code runs on the value the
    /// slot holds at each trigger.
    #[test]
    fn a_template_slot_follows_its_variable() {
        on_both_paths(|| {
            let mut rig = function("return input + {{k}};");
            assert_eq!(sends(&mut rig, vec![1.0.into()]), [ComponentValue::Number(-2.0)]);
            rig.dispatch("f", "k", ComponentValue::Number(10.0));
            assert_eq!(sends(&mut rig, vec![1.0.into()]), [ComponentValue::Number(11.0)]);
            rig.dispatch("f", "k", ComponentValue::String("x".to_string()));
            assert_eq!(sends(&mut rig, vec![1.0.into()]), [ComponentValue::String("1x".to_string())]);
            rig.dispatch("f", "k", ComponentValue::Number(-3.0));
            assert_eq!(sends(&mut rig, vec![2.0.into()]), [ComponentValue::Number(-1.0)]);
        });
    }

    /// A trigger that throws — an error, an endless loop — leaves the next
    /// trigger to run as if it had not happened.
    #[test]
    fn an_error_in_one_trigger_does_not_poison_the_next() {
        on_both_paths(|| {
            let mut rig = function(
                "if (input === 1) throw new Error('no'); if (input === 2) { while (true) {} } return input * 2;",
            );
            let got = sends(&mut rig, vec![5.0.into(), 1.0.into(), 6.0.into(), 2.0.into(), 7.0.into()]);
            assert_eq!(got, [ComponentValue::Number(10.0), ComponentValue::Number(12.0), ComponentValue::Number(14.0)]);
        });
    }

    /// A call that throws sends nothing — not even the `NaN` held before,
    /// which never equals itself.
    #[test]
    fn a_call_that_throws_sends_nothing() {
        on_both_paths(|| {
            let mut rig = function("if (input > 5) throw new Error('no'); return 0 / 0;");
            let got = sends(&mut rig, vec![1.0.into(), 9.0.into(), 9.0.into()]);
            assert_eq!(got.len(), 1, "{got:?}");
            assert!(got[0].as_number().is_some_and(f64::is_nan), "{got:?}");
        });
    }
}
