//! Oscillator emitter — mirrors `nodes/oscillator/runtime.rs`.
//!
//! The live Oscillator samples a waveform against the elapsed time since its
//! start every [`SAMPLE_MS`] and emits each sample, whether or not it moved.
//! The generated sketch samples the same waveform against `millis()` since
//! its start on the same ticks, writing the result into a module-level
//! `double`, and `value` is an event that fires on each sample. The waveform
//! math (sine, square, sawtooth, triangle, random) is the exact port of the
//! runtime's `calculate_waveform`, so the on-device signal matches live mode.
//! It is self-driving and fully non-blocking — it only reads the scheduler's
//! clock, never waits.

use super::config::{OscillatorConfig, Waveform, SAMPLE_MS};
use crate::codegen::emit::{cpp_double, NodeEmission, NodeToken};
use crate::codegen::wire::{CppExpr, NodeInputs, SourceExpr};
use crate::config::{resolve, UnreadableConfig};
use crate::flow::FlowNode;

/// Default period matches `super::config::default_period` (1000ms). Reused
/// here as the zero-period guard fallback.
const DEFAULT_PERIOD: f64 = 1000.0;

/// The C++ `double` variable holding this Oscillator's current output sample.
#[must_use]
pub(crate) fn value_var(node: &FlowNode) -> String {
    format!("oscillator_{}_value", node.id_token())
}

/// True on the ticks the Oscillator took a sample.
fn sampled_var(node: &FlowNode) -> String {
    format!("oscillator_{}_sampled", node.id_token())
}

/// What the Oscillator emits on `value`: each sample, on the tick it is taken.
#[must_use]
pub(crate) fn output(node: &FlowNode) -> SourceExpr {
    SourceExpr::event(CppExpr::number(value_var(node)), sampled_var(node))
}

/// Emit C++ for an Oscillator Node. It samples its waveform off the loop
/// scheduler's `millis()` clock while running; `autoStart` (mirroring the
/// runtime's `on_start`) decides whether it free-runs from `setup()`, and
/// wired `start` / `stop` / `reset` ports gate and re-base it exactly like
/// the runtime's dispatch (`reset` restarts the phase only while running).
pub(crate) fn emit(node: &FlowNode, inputs: &NodeInputs) -> Result<NodeEmission, UnreadableConfig> {
    let token = node.id_token();
    let value = value_var(node);
    let start = format!("oscillator_{token}_start");
    let running = format!("oscillator_{token}_running");
    let t = format!("oscillator_{token}_t");

    let config = resolve::<OscillatorConfig>(&node.data)?;
    // Guard against a zero period (division by zero) by clamping to the default.
    let period = cpp_double(if config.period.abs() < f64::EPSILON { DEFAULT_PERIOD } else { config.period });
    let amplitude = cpp_double(config.amplitude);
    let phase = cpp_double(config.phase);
    let shift = cpp_double(config.shift);

    // `t` is the elapsed-millis timestamp plus phase, mirroring the runtime which
    // adds `config.phase` to `start.elapsed()`. All branches reduce `t` modulo
    // the period before sampling, exactly as `calculate_waveform` does. The
    // whole sample block is gated on `running`, indented for readability.
    let mut sample_lines = vec![
        format!("double {t} = (double)(millis() - {start}) + {phase};"),
    ];
    // Per-node C++ helper functions (hash01/value-noise) for the noise
    // waveforms. hash01 mirrors the runtime's sin-hash exactly, so the device
    // signal matches live mode sample-for-sample (unlike `Random`, which uses
    // the Arduino `random()` and only matches in distribution).
    let hash = format!("oscillator_{token}_hash01");
    let vnoise = format!("oscillator_{token}_vnoise");
    let hash_fn = format!(
        "double {hash}(double n) {{ double v = sin(n * 12.9898) * 43758.5453; return fabs(v - trunc(v)); }}"
    );
    let vnoise_fn = format!(
        "double {vnoise}(double t) {{ double i = floor(t); double f = t - i; double u = f * f * (3.0 - 2.0 * f); double a = {hash}(i); double b = {hash}(i + 1.0); return a + (b - a) * u; }}"
    );
    let mut helper_decls: Vec<String> = Vec::new();
    let loop_body = &mut sample_lines;
    let sample = match config.waveform {
        Waveform::Square => {
            loop_body.push(format!("{t} = fmod({t}, {period});"));
            loop_body.push(format!("if ({t} < 0.0) {{ {t} += {period}; }}"));
            format!("{value} = (({t} * 2.0 < {period}) ? {amplitude} : -({amplitude})) + {shift};")
        }
        Waveform::Sawtooth => {
            loop_body.push(format!("{t} = fmod({t}, {period});"));
            loop_body.push(format!("if ({t} < 0.0) {{ {t} += {period}; }}"));
            format!("{value} = {amplitude} * (-1.0 + {t} * (2.0 / {period})) + {shift};")
        }
        Waveform::Triangle => {
            loop_body.push(format!("{t} = fmod(fabs({t}), {period});"));
            format!(
                "{value} = (({t} * 2.0 < {period}) ? ({amplitude} * (-1.0 + {t} * (4.0 / {period}))) : ({amplitude} * (3.0 - {t} * (4.0 / {period})))) + {shift};"
            )
        }
        Waveform::Random => {
            // Runtime: (shift + amplitude) * rand in [0,1).
            format!("{value} = ({shift} + {amplitude}) * ((double)random(0, 10000) / 10000.0);")
        }
        Waveform::RandomWalk => {
            // Runtime `random_walk`: lerp between per-period lattice hashes.
            helper_decls.push(hash_fn.clone());
            loop_body.push(format!("double tt = {t} / {period};"));
            loop_body.push("double i0 = floor(tt);".to_string());
            loop_body.push("double f = tt - i0;".to_string());
            loop_body.push(format!("double a = {hash}(i0);"));
            loop_body.push(format!("double b = {hash}(i0 + 1.0);"));
            format!("{value} = ({shift} + {amplitude}) * (a + (b - a) * f);")
        }
        Waveform::Perlin => {
            // Runtime `perlin`: two octaves of smoothstep value noise.
            helper_decls.push(hash_fn.clone());
            helper_decls.push(vnoise_fn.clone());
            loop_body.push(format!("double tt = {t} / {period};"));
            format!(
                "{value} = ({shift} + {amplitude}) * ({vnoise}(tt) * (2.0 / 3.0) + {vnoise}(tt * 2.0 + 57.0) * (1.0 / 3.0));"
            )
        }
        // Sinus is the runtime default.
        Waveform::Sinus => format!(
            "{value} = {amplitude} * sin({t} * (2.0 * PI / {period})) + {shift};"
        ),
    };
    loop_body.push(sample);

    let sampled = sampled_var(node);
    let tick_at = format!("oscillator_{token}_tick_at");
    let mut declarations = vec![
        format!("unsigned long {start} = 0;"),
        format!("unsigned long {tick_at} = 0;"),
        format!("double {value} = 0.0;"),
        format!("bool {running} = {};", config.auto_start),
        format!("bool {sampled} = false;"),
    ];
    // hash01 precedes vnoise (vnoise calls it; no forward declarations emitted).
    declarations.extend(helper_decls);
    let mut e = NodeEmission {
        declarations,
        setup: vec![format!("{start} = millis();"), format!("{tick_at} = {start};")],
        ..NodeEmission::default()
    };

    // start: run and re-base the phase and the sample clock; stop: halt;
    // reset: restart both only while running (the runtime's
    // stop-then-start-if-was-running).
    let start_binding = e.bind_port(&format!("oscillator_{token}_start_port"), inputs.on("start"));
    if let Some(any) = start_binding.any_fired() {
        e.loop_body.push(format!(
            "if ({any}) {{ {running} = true; {start} = millis(); {tick_at} = {start}; }}"
        ));
    }
    let stop_binding = e.bind_port(&format!("oscillator_{token}_stop_port"), inputs.on("stop"));
    if let Some(any) = stop_binding.any_fired() {
        e.loop_body.push(format!("if ({any}) {{ {running} = false; }}"));
    }
    let reset_binding = e.bind_port(&format!("oscillator_{token}_reset_port"), inputs.on("reset"));
    if let Some(any) = reset_binding.any_fired() {
        e.loop_body.push(format!(
            "if ({any} && {running}) {{ {start} = millis(); {tick_at} = {start}; }}"
        ));
    }

    // One sample every SAMPLE_MS while running, on ticks counted from the
    // start, as the runtime re-arms its `_tick` wakeup
    // (`RuntimeContext::schedule_periodic`): a late sample does not push the
    // later ones back, and ticks a slow loop missed are skipped.
    e.loop_body.push(format!("{sampled} = {running} && millis() - {tick_at} >= {SAMPLE_MS}UL;"));
    e.loop_body.push(format!("if ({sampled}) {{"));
    e.loop_body.push(format!("  {tick_at} += {SAMPLE_MS}UL * ((millis() - {tick_at}) / {SAMPLE_MS}UL);"));
    e.loop_body.extend(sample_lines.iter().map(|l| format!("  {l}")));
    e.loop_body.push("}".to_string());
    Ok(e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flow::Position;
    use serde_json::json;

    fn oscillator(id: &str, data: serde_json::Value) -> FlowNode {
        FlowNode {
            id: id.to_string(),
            node_type: Some("Oscillator".to_string()),
            data,
            position: Position { x: 0.0, y: 0.0 },
        }
    }

    #[test]
    fn oscillator_samples_against_millis_non_blocking() {
        let e = emit(&oscillator("osc-1", json!({ "waveform": "sinus", "period": 1000 })), &NodeInputs::default()).unwrap();
        assert!(e.loop_body.iter().any(|l| l.contains("millis() - oscillator_osc_1_start")));
        assert!(e.loop_body.iter().any(|l| l.contains("sin(")), "sinus waveform");
        assert!(!e.loop_body.iter().any(|l| l.contains("delay(")), "must not block");
    }

    #[test]
    fn oscillator_square_waveform() {
        let e = emit(&oscillator("osc-1", json!({ "waveform": "square" })), &NodeInputs::default()).unwrap();
        assert!(e.loop_body.iter().any(|l| l.contains("* 2.0 <")));
    }

    #[test]
    fn oscillator_sawtooth_and_triangle() {
        let saw = emit(&oscillator("osc-1", json!({ "waveform": "sawtooth" })), &NodeInputs::default()).unwrap();
        assert!(saw.loop_body.iter().any(|l| l.contains("2.0 /")));
        let tri = emit(&oscillator("osc-1", json!({ "waveform": "triangle" })), &NodeInputs::default()).unwrap();
        assert!(tri.loop_body.iter().any(|l| l.contains("4.0 /")));
    }

    #[test]
    fn oscillator_random_uses_amplitude_and_shift() {
        let e = emit(
            &oscillator("osc-1", json!({ "waveform": "random", "amplitude": 2.0, "shift": 1.0 })),
            &NodeInputs::default(),
        ).unwrap();
        assert!(e.loop_body.iter().any(|l| l.contains("random(")));
    }

    #[test]
    fn oscillator_clamps_zero_period() {
        let e = emit(&oscillator("osc-1", json!({ "period": 0 })), &NodeInputs::default()).unwrap();
        // Falls back to the default period rather than dividing by zero.
        assert!(e.loop_body.iter().any(|l| l.contains("1000.0")));
    }

    #[test]
    fn oscillator_seeds_start_in_setup() {
        let e = emit(&oscillator("osc-1", json!({})), &NodeInputs::default()).unwrap();
        assert!(e.setup.iter().any(|s| s.contains("= millis()")));
        assert!(e.declarations.iter().any(|d| d.contains("double oscillator_osc_1_value")));
    }

    #[test]
    fn oscillator_gates_sampling_on_running() {
        let e = emit(&oscillator("osc-1", json!({})), &NodeInputs::default()).unwrap();
        assert!(
            e.loop_body.iter().any(|l| l.starts_with("oscillator_osc_1_sampled = oscillator_osc_1_running && ")),
            "sample block is gated on running: {:?}",
            e.loop_body
        );
    }

    #[test]
    fn oscillator_start_stop_reset_ports_gate_the_signal() {
        use crate::codegen::wire::{CppExpr, SourceExpr};
        let mut inputs = NodeInputs::default();
        inputs.add("start", SourceExpr::level(CppExpr::boolean("go")));
        inputs.add("stop", SourceExpr::level(CppExpr::boolean("halt")));
        inputs.add("reset", SourceExpr::level(CppExpr::boolean("again")));
        let e = emit(&oscillator("osc-1", json!({})), &inputs).unwrap();
        let body = e.loop_body.join("\n");
        assert!(body.contains("oscillator_osc_1_running = true"), "start runs: {body}");
        assert!(body.contains("oscillator_osc_1_running = false"), "stop halts: {body}");
        assert!(
            body.contains("&& oscillator_osc_1_running) { oscillator_osc_1_start = millis();"),
            "reset re-bases only while running: {body}"
        );
    }

    #[test]
    fn oscillator_emits_deterministically() {
        let n = oscillator("osc-1", json!({ "waveform": "square", "period": 500 }));
        assert_eq!(emit(&n, &NodeInputs::default()).unwrap(), emit(&n, &NodeInputs::default()).unwrap());
    }
}
