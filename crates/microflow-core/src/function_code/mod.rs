//! The Function node's code and the JS engine that runs it (ADR-0059): the
//! seam between the node (`nodes/function/runtime.rs`) and its engine, the
//! [`wire`] a script's values cross a module boundary as, and — with `js` —
//! boa itself ([`Script`]) and the check the editor shows
//! ([`check_function_code`]).
//!
//! The node holds a [`FunctionScript`]: one node's code, checked, with its
//! `{{var}}` slot values. Where the script runs is the host's choice:
//!
//! - **In process** — boa, with core's `js` feature ([`Script`]). The
//!   desktop, and every test with `js`.
//! - **In another module** — a host installs a [`FunctionEngine`]
//!   ([`install_function_engine`]). The browser does: boa is a wasm module of
//!   its own (`microflow-js-wasm`), loaded only when a flow has a Function
//!   node, so the runtime wasm carries no JS engine. Its scripts cross the
//!   module boundary through [`wire`], which keeps every value bit for bit.
//!
//! An installed engine is used before the in-process one. With neither, the
//! node keeps its code and makes its script once an engine is there.

#[cfg(feature = "js")]
mod engine;
#[cfg(feature = "js")]
pub use engine::{check_function_code, Script};

use crate::runtime::ComponentValue;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::fmt;
use std::rc::Rc;
use ts_rs::TS;

/// Why a Function's code does not run, and where in the code: 1-based lines
/// and columns, the end exclusive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, rename_all = "camelCase")]
pub struct FunctionCodeProblem {
    /// What is wrong, and what to write instead.
    pub message: String,
    pub start_line: u32,
    pub start_column: u32,
    pub end_line: u32,
    pub end_column: u32,
}

impl fmt::Display for FunctionCodeProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Line {}: {}", self.start_line, self.message)
    }
}

/// One Function node's code, checked, with its `{{var}}` slot values.
pub trait FunctionScript {
    /// Why the code does not run, or `None` when it does. Refused code never
    /// runs.
    fn problem(&self) -> Option<FunctionCodeProblem>;
    /// Give the `{{name}}` slot a value.
    fn set_variable(&mut self, name: &str, value: ComponentValue);
    /// Run the code on `input`: the value it returns, or the error it threw.
    /// `None` when the code is refused, or a slot has no value yet.
    fn run(&mut self, input: &ComponentValue) -> Option<Result<ComponentValue, String>>;
}

/// What makes a Function node's script from its code, for a host whose JS
/// engine lives outside this crate.
pub trait FunctionEngine {
    fn script(&self, code: &str) -> Box<dyn FunctionScript>;
}

thread_local! {
    static ENGINE: RefCell<Option<Rc<dyn FunctionEngine>>> = const { RefCell::new(None) };
}

/// Make every Function node built on this thread from now on run its code in
/// `engine`. A node built before keeps the script it has; a node that had no
/// engine makes its script at its next message.
pub fn install_function_engine(engine: Rc<dyn FunctionEngine>) {
    ENGINE.with(|slot| *slot.borrow_mut() = Some(engine));
}

/// Remove the engine [`install_function_engine`] installed on this thread.
pub fn uninstall_function_engine() {
    ENGINE.with(|slot| *slot.borrow_mut() = None);
}

/// The script for `code`: from the installed engine, else from boa in
/// process, else `None` — no engine yet.
pub(crate) fn make_script(code: &str) -> Option<Box<dyn FunctionScript>> {
    if let Some(engine) = ENGINE.with(|slot| slot.borrow().clone()) {
        return Some(engine.script(code));
    }
    #[cfg(feature = "js")]
    {
        Some(Box::new(Script::new(code)))
    }
    #[cfg(not(feature = "js"))]
    {
        None
    }
}

/// The bytes a script's values cross a module boundary as. Lossless: a
/// number keeps its bits (`NaN`, infinities and `-0` included), text its
/// every character. Both ends are this code.
pub mod wire {
    use crate::runtime::ComponentValue;

    const BOOL: u8 = 0;
    const NUMBER: u8 = 1;
    const STRING: u8 = 2;
    const RGBA: u8 = 3;
    const ARRAY: u8 = 4;

    const DID_NOT_RUN: u8 = 0;
    const RETURNED: u8 = 1;
    const THREW: u8 = 2;

    /// `value` as bytes.
    #[must_use]
    pub fn encode_value(value: &ComponentValue) -> Vec<u8> {
        let mut out = Vec::new();
        put_value(&mut out, value);
        out
    }

    /// The value `bytes` encode, or `None` when they encode none.
    #[must_use]
    pub fn decode_value(bytes: &[u8]) -> Option<ComponentValue> {
        let mut at = 0;
        let value = take_value(bytes, &mut at)?;
        (at == bytes.len()).then_some(value)
    }

    /// What one run gave ([`FunctionScript::run`](super::FunctionScript::run)) as bytes.
    #[must_use]
    pub fn encode_outcome(outcome: Option<&Result<ComponentValue, String>>) -> Vec<u8> {
        match outcome {
            None => vec![DID_NOT_RUN],
            Some(Ok(value)) => {
                let mut out = vec![RETURNED];
                put_value(&mut out, value);
                out
            }
            Some(Err(error)) => {
                let mut out = vec![THREW];
                out.extend_from_slice(error.as_bytes());
                out
            }
        }
    }

    /// The outcome `bytes` encode. Bytes that encode none read as an error.
    #[must_use]
    pub fn decode_outcome(bytes: &[u8]) -> Option<Result<ComponentValue, String>> {
        match bytes.split_first() {
            Some((&DID_NOT_RUN, [])) => None,
            Some((&RETURNED, rest)) => {
                Some(decode_value(rest).ok_or_else(|| "the JavaScript engine sent a value it cannot read".to_string()))
            }
            Some((&THREW, rest)) => Some(Err(String::from_utf8_lossy(rest).into_owned())),
            _ => Some(Err("the JavaScript engine sent an answer it cannot read".to_string())),
        }
    }

    fn put_len(out: &mut Vec<u8>, len: usize) {
        // A value past 4 GiB does not reach a Function node.
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        out.extend_from_slice(&len.to_le_bytes());
    }

    fn put_value(out: &mut Vec<u8>, value: &ComponentValue) {
        match value {
            ComponentValue::Bool(b) => out.extend_from_slice(&[BOOL, u8::from(*b)]),
            ComponentValue::Number(n) => {
                out.push(NUMBER);
                out.extend_from_slice(&n.to_bits().to_le_bytes());
            }
            ComponentValue::String(s) => {
                out.push(STRING);
                put_len(out, s.len());
                out.extend_from_slice(s.as_bytes());
            }
            ComponentValue::Rgba { r, g, b, a } => {
                out.extend_from_slice(&[RGBA, *r, *g, *b]);
                out.extend_from_slice(&a.to_bits().to_le_bytes());
            }
            ComponentValue::Array(items) => {
                out.push(ARRAY);
                put_len(out, items.len());
                for item in items {
                    put_value(out, item);
                }
            }
        }
    }

    fn take<'a>(bytes: &'a [u8], at: &mut usize, n: usize) -> Option<&'a [u8]> {
        let slice = bytes.get(*at..at.checked_add(n)?)?;
        *at += n;
        Some(slice)
    }

    fn take_f64(bytes: &[u8], at: &mut usize) -> Option<f64> {
        Some(f64::from_bits(u64::from_le_bytes(take(bytes, at, 8)?.try_into().ok()?)))
    }

    fn take_len(bytes: &[u8], at: &mut usize) -> Option<usize> {
        usize::try_from(u32::from_le_bytes(take(bytes, at, 4)?.try_into().ok()?)).ok()
    }

    fn take_value(bytes: &[u8], at: &mut usize) -> Option<ComponentValue> {
        let tag = *take(bytes, at, 1)?.first()?;
        match tag {
            BOOL => Some(ComponentValue::Bool(*take(bytes, at, 1)?.first()? != 0)),
            NUMBER => Some(ComponentValue::Number(take_f64(bytes, at)?)),
            STRING => {
                let len = take_len(bytes, at)?;
                Some(ComponentValue::String(String::from_utf8(take(bytes, at, len)?.to_vec()).ok()?))
            }
            RGBA => {
                let [r, g, b] = <[u8; 3]>::try_from(take(bytes, at, 3)?).ok()?;
                Some(ComponentValue::Rgba { r, g, b, a: take_f64(bytes, at)? })
            }
            ARRAY => {
                let len = take_len(bytes, at)?;
                // Each item is at least two bytes: a count past that is not a value.
                if len > bytes.len().saturating_sub(*at) {
                    return None;
                }
                (0..len).map(|_| take_value(bytes, at)).collect::<Option<Vec<_>>>().map(ComponentValue::Array)
            }
            _ => None,
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn values() -> Vec<ComponentValue> {
            vec![
                ComponentValue::Bool(true),
                ComponentValue::Bool(false),
                ComponentValue::Number(0.1 + 0.2),
                ComponentValue::Number(-0.0),
                ComponentValue::Number(f64::NAN),
                ComponentValue::Number(f64::INFINITY),
                ComponentValue::Number(f64::MIN_POSITIVE / 3.0),
                ComponentValue::String(String::new()),
                ComponentValue::String("a\n\"b\"\\ é 🎛".to_string()),
                ComponentValue::Rgba { r: 1, g: 2, b: 255, a: 0.5 },
                ComponentValue::Array(vec![]),
                ComponentValue::Array(vec![
                    ComponentValue::Number(1.0),
                    ComponentValue::Array(vec![ComponentValue::String("x".to_string())]),
                ]),
            ]
        }

        fn same_bits(a: &ComponentValue, b: &ComponentValue) -> bool {
            match (a, b) {
                (ComponentValue::Number(a), ComponentValue::Number(b)) => a.to_bits() == b.to_bits(),
                (ComponentValue::Rgba { a: x, .. }, ComponentValue::Rgba { a: y, .. }) => {
                    x.to_bits() == y.to_bits() && a == b
                }
                (ComponentValue::Array(a), ComponentValue::Array(b)) => {
                    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_bits(a, b))
                }
                _ => a == b,
            }
        }

        #[test]
        fn every_value_crosses_bit_for_bit() {
            for value in values() {
                let back = decode_value(&encode_value(&value)).expect("decodes");
                assert!(same_bits(&value, &back), "{value:?} came back as {back:?}");
            }
        }

        #[test]
        fn every_outcome_crosses() {
            assert_eq!(decode_outcome(&encode_outcome(None)), None);
            let threw = Err("TypeError: no".to_string());
            assert_eq!(decode_outcome(&encode_outcome(Some(&threw))), Some(threw));
            for value in values() {
                let back = decode_outcome(&encode_outcome(Some(&Ok(value.clone()))));
                assert!(matches!(&back, Some(Ok(back)) if same_bits(&value, back)), "{value:?}: {back:?}");
            }
        }

        #[test]
        fn bytes_that_encode_nothing_are_refused() {
            for bytes in [&[][..], &[9], &[NUMBER, 1, 2], &[STRING, 9, 0, 0, 0, b'a'], &[ARRAY, 255, 255, 255, 255], &[BOOL, 1, 0]] {
                assert_eq!(decode_value(bytes), None, "{bytes:?}");
            }
            assert!(matches!(decode_outcome(&[7]), Some(Err(_))));
            assert!(matches!(decode_outcome(&[DID_NOT_RUN, 0]), Some(Err(_))));
        }
    }
}
