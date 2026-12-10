//! The Function node's JS engine as a WebAssembly module of its own (ADR-0059).
//!
//! boa is most of what a JS engine weighs, and only a flow with a Function
//! node needs it, so the browser's flow runtime (`microflow-runtime-wasm`)
//! carries none. The browser loads this module once a flow has a Function node
//! (or the code editor opens), and installs it in the runtime as the engine
//! its Function nodes run on; every call into it is synchronous.
//!
//! A [`FunctionScript`] here is core's own `Script` — the code the desktop
//! runs in process — so the node behaves the same on both. Values cross as
//! core's [`wire`] bytes, which keep every bit.

use microflow_core::function_code::{check_function_code, wire, FunctionScript as _, Script};
use wasm_bindgen::prelude::*;

/// Install a panic hook so a Rust panic surfaces as a readable `console.error`.
#[wasm_bindgen(start)]
pub fn init() {
    #[cfg(target_arch = "wasm32")]
    console_error_panic_hook::set_once();
}

/// One Function node's code, checked, with its `{{var}}` slot values and the
/// boa engine it runs in.
#[wasm_bindgen]
pub struct FunctionScript {
    inner: Script,
}

#[wasm_bindgen]
impl FunctionScript {
    #[wasm_bindgen(constructor)]
    #[must_use]
    pub fn new(code: &str) -> Self {
        Self { inner: Script::new(code) }
    }

    /// Why the code does not run, as the JSON of a `FunctionCodeProblem` —
    /// or `""` when it runs.
    #[must_use]
    pub fn problem(&self) -> String {
        problem_json(self.inner.problem())
    }

    /// Give the `{{name}}` slot the value `value` (wire bytes) encodes. Bytes
    /// that encode no value change nothing.
    #[wasm_bindgen(js_name = setVariable)]
    pub fn set_variable(&mut self, name: &str, value: &[u8]) {
        if let Some(value) = wire::decode_value(value) {
            self.inner.set_variable(name, value);
        }
    }

    /// Run the code on the input `input` (wire bytes) encodes: the outcome as
    /// wire bytes.
    #[must_use]
    pub fn run(&mut self, input: &[u8]) -> Vec<u8> {
        let outcome = match wire::decode_value(input) {
            Some(input) => self.inner.run(&input),
            None => Some(Err("the runtime sent an input the JavaScript engine cannot read".to_string())),
        };
        wire::encode_outcome(outcome.as_ref())
    }
}

/// Why a Function node would refuse `code`, as the JSON of a
/// `FunctionCodeProblem` — or `""` when the node would run it. The check the
/// node runs ([`check_function_code`]), so the editor's marker and the node's
/// badge say the same thing.
#[wasm_bindgen(js_name = checkFunctionCode)]
#[must_use]
pub fn check_function_code_js(code: &str) -> String {
    problem_json(check_function_code(code))
}

fn problem_json(problem: Option<microflow_core::function_code::FunctionCodeProblem>) -> String {
    problem.and_then(|problem| serde_json::to_string(&problem).ok()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use microflow_core::runtime::ComponentValue;

    #[test]
    fn a_script_runs_across_the_wire() {
        let mut script = FunctionScript::new("return input + {{k}};");
        assert_eq!(script.problem(), "");
        assert_eq!(wire::decode_outcome(&script.run(&wire::encode_value(&1.0.into()))), None);
        script.set_variable("k", &wire::encode_value(&ComponentValue::Number(2.0)));
        assert_eq!(
            wire::decode_outcome(&script.run(&wire::encode_value(&1.0.into()))),
            Some(Ok(ComponentValue::Number(3.0)))
        );
    }

    #[test]
    fn refused_code_says_why() {
        let script = FunctionScript::new("return globalThis;");
        assert!(script.problem().contains("globalThis"));
        assert_eq!(script.problem(), check_function_code_js("return globalThis;"));
        assert_eq!(check_function_code_js("return input;"), "");
    }
}
