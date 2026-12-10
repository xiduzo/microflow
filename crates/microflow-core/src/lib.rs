//! microflow-core — the platform-independent core shared by the microflow
//! desktop app and (via WebAssembly) the browser.
//!
//! Today this is the Flow read-model ([`flow`]) and the Arduino code generator
//! ([`codegen`]) — pure functions with no Tauri, IO, async, or clock
//! dependencies, so the crate compiles identically for native and `wasm32`
//! targets. The desktop `app_lib` crate re-exports these modules, so it remains
//! the single source of truth with no logic duplicated across platforms.

// Carried over from the desktop crate where codegen previously lived: the
// generator uses intentional casts and simple APIs that don't benefit from
// exhaustive doc sections or `try_from` ceremony.
#![allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::unreadable_literal,
    clippy::too_many_lines,
    clippy::struct_field_names,
    clippy::unnecessary_wraps,
    clippy::needless_pass_by_value,
    clippy::trivially_copy_pass_by_ref,
    clippy::unused_self,
    clippy::match_same_arms,
    clippy::needless_continue,
    clippy::format_push_string,
    clippy::manual_let_else
)]

pub mod bringup;
pub mod codegen;
pub mod config;
/// The design-tool bridge wire protocol shared with the Figma and Penpot
/// plugins. Most of it is only used by the live runtime (`cloud`).
#[cfg_attr(not(feature = "cloud"), allow(dead_code))]
pub(crate) mod design_bridge;
pub mod firmata;
pub mod flasher;
pub mod flow;
pub mod flow_sync;
/// One directory per Node — its config, runtime and codegen layers side by
/// side, each behind its own feature gate (ADR-0026). Crate-private: consumers
/// reach Nodes through `runtime` and `codegen`, never directly.
pub(crate) mod nodes;

/// The live flow runtime (executor, router, registry). Gated behind the
/// `runtime` feature so codegen-only consumers stay lean; the desktop bin and
/// the browser `microflow-runtime-wasm` crate enable it.
#[cfg(feature = "runtime")]
pub mod runtime;

/// The Function node's code and the JS engine that runs it (ADR-0059). The
/// node lives in `nodes/function/`; its engine is shared with the browser's
/// separate JS engine module (`microflow-js-wasm`), so it lives here.
#[cfg(feature = "runtime")]
pub mod function_code;
