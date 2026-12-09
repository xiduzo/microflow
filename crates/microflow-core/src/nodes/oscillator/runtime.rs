//! Oscillator Component — Generator. Emits a periodic waveform.
//!
//! The desktop drove this from a 60 FPS `std::thread` + `Instant`. Here it is a
//! wakeup chain on the host clock: `start` arms `_tick`, each tick computes the
//! waveform from `now_ms() - start_ms`, emits, and re-arms. The ticks are
//! counted from the start (`RuntimeContext::schedule_periodic`), so a wakeup
//! that arrives late does not push the later samples back.

use crate::runtime::{
    Component, ComponentBase, ComponentBuilder, ComponentValue, RuntimeContext, RuntimeError,
};
use std::borrow::Cow;
// `OscillatorConfig` + `Waveform` live in the ungated sibling `config` module
// so the codegen emitter shares the exact same fields + defaults (single
// source of truth — see `crate::nodes`).
use super::config::{OscillatorConfig, Waveform, SAMPLE_MS};

pub(crate) struct Oscillator {
    base: ComponentBase,
    config: OscillatorConfig,
    running: bool,
    start_ms: f64,
}

impl Oscillator {
    #[must_use]
    pub(crate) fn new(id: String, config: OscillatorConfig) -> Self {
        Self {
            base: ComponentBase::new(id, ComponentValue::Number(0.0)),
            config,
            running: false,
            start_ms: 0.0,
        }
    }

    fn start(&mut self, ctx: &mut RuntimeContext) {
        self.running = true;
        self.start_ms = ctx.now_ms();
        ctx.schedule_periodic("_tick", self.start_ms, SAMPLE_MS);
    }

    fn stop(&mut self, ctx: &mut RuntimeContext) {
        self.running = false;
        ctx.cancel_wakeup("_tick");
    }

    fn reset(&mut self, ctx: &mut RuntimeContext) {
        let was_running = self.running;
        self.stop(ctx);
        if was_running {
            self.start(ctx);
        }
    }

    fn tick(&mut self, ctx: &mut RuntimeContext) {
        if !self.running {
            return;
        }
        let elapsed = ctx.now_ms() - self.start_ms;
        let value = calculate_waveform(&self.config, elapsed);
        self.base.emit_with_value(ComponentBase::VALUE_HANDLE, Cow::Owned(ComponentValue::Number(value)));
        ctx.schedule_periodic("_tick", self.start_ms, SAMPLE_MS);
    }
}

fn calculate_waveform(config: &OscillatorConfig, timestamp: f64) -> f64 {
    match config.waveform {
        Waveform::Sinus => sinus(config, timestamp),
        Waveform::Square => square(config, timestamp),
        Waveform::Sawtooth => sawtooth(config, timestamp),
        Waveform::Triangle => triangle(config, timestamp),
        Waveform::Random => random(config, timestamp),
        Waveform::RandomWalk => random_walk(config, timestamp),
        Waveform::Perlin => perlin(config, timestamp),
    }
}

fn sinus(config: &OscillatorConfig, timestamp: f64) -> f64 {
    let t = timestamp + config.phase;
    let freq0 = 2.0 * std::f64::consts::PI / config.period;
    config.amplitude * (t * freq0).sin() + config.shift
}

fn square(config: &OscillatorConfig, timestamp: f64) -> f64 {
    let mut t = timestamp + config.phase;
    let value = if t >= 0.0 {
        if t >= config.period {
            t %= config.period;
        }
        if t * 2.0 < config.period { config.amplitude } else { -config.amplitude }
    } else {
        t = -t;
        if t >= config.period {
            t %= config.period;
        }
        if t * 2.0 < config.period { -config.amplitude } else { config.amplitude }
    };
    value + config.shift
}

fn sawtooth(config: &OscillatorConfig, timestamp: f64) -> f64 {
    let mut t = timestamp + config.phase;
    let freq2 = 2.0 / config.period;
    let value = if t >= 0.0 {
        if t >= config.period {
            t %= config.period;
        }
        config.amplitude * (-1.0 + t * freq2)
    } else {
        t = -t;
        if t >= config.period {
            t %= config.period;
        }
        config.amplitude * (1.0 - t * freq2)
    };
    value + config.shift
}

fn triangle(config: &OscillatorConfig, timestamp: f64) -> f64 {
    let mut t = timestamp + config.phase;
    if t < 0.0 {
        t = -t;
    }
    if t >= config.period {
        t %= config.period;
    }
    let freq4 = 4.0 / config.period;
    let value = if t * 2.0 < config.period {
        config.amplitude * (-1.0 + t * freq4)
    } else {
        config.amplitude * (3.0 - t * freq4)
    };
    value + config.shift
}

/// Pseudo-random in [0, shift+amplitude). Sin-hash of the timestamp instead of
/// the `rand` crate, so the core stays free of `getrandom` (wasm-clean).
fn random(config: &OscillatorConfig, timestamp: f64) -> f64 {
    let r = hash01(timestamp);
    (config.shift + config.amplitude) * r
}

/// Deterministic hash of `n` into [0, 1). Same sin-hash as `random`, applied to
/// lattice indices so both hosts and the generated sketch share one sequence.
fn hash01(n: f64) -> f64 {
    ((n * 12.9898).sin() * 43758.5453).fract().abs()
}

/// Bounded random walk in [0, shift+amplitude): linear interpolation between a
/// random lattice value per period — the output drifts to a new random target
/// every `period` ms instead of jumping every sample like `Random`.
#[allow(clippy::many_single_char_names)] // t/i/f/a/b are the conventional noise-lattice names
fn random_walk(config: &OscillatorConfig, timestamp: f64) -> f64 {
    let t = (timestamp + config.phase) / config.period;
    let i = t.floor();
    let f = t - i;
    let a = hash01(i);
    let b = hash01(i + 1.0);
    (config.shift + config.amplitude) * (a + (b - a) * f)
}

/// Smoothstep-faded value noise in [0, 1) with `period` as the wavelength.
#[allow(clippy::many_single_char_names)] // t/i/f/u/a/b are the conventional noise-lattice names
fn value_noise(t: f64) -> f64 {
    let i = t.floor();
    let f = t - i;
    let u = f * f * (3.0 - 2.0 * f);
    let a = hash01(i);
    let b = hash01(i + 1.0);
    a + (b - a) * u
}

/// Perlin-style noise in [0, shift+amplitude): two octaves of value noise for
/// an organic drift smoother than `RandomWalk` (no corners at period bounds).
fn perlin(config: &OscillatorConfig, timestamp: f64) -> f64 {
    let t = (timestamp + config.phase) / config.period;
    let n = value_noise(t) * (2.0 / 3.0) + value_noise(t * 2.0 + 57.0) * (1.0 / 3.0);
    (config.shift + config.amplitude) * n
}

impl Component for Oscillator {
    fn ports() -> &'static [&'static str] {
        &["start", "stop", "reset"]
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
        "Oscillator"
    }

    fn dispatch(
        &mut self,
        method: &str,
        _args: ComponentValue,
        ctx: &mut RuntimeContext,
    ) -> Result<(), RuntimeError> {
        match method {
            "start" => {
                self.start(ctx);
                Ok(())
            }
            "stop" => {
                self.stop(ctx);
                Ok(())
            }
            "reset" => {
                self.reset(ctx);
                Ok(())
            }
            _ => Err(RuntimeError::ComponentError(format!("Unknown method: {method}"))),
        }
    }

    fn dispatch_internal(
        &mut self,
        method: &str,
        _value: ComponentValue,
        ctx: &mut RuntimeContext,
    ) -> Result<(), RuntimeError> {
        if method == "tick" {
            self.tick(ctx);
        }
        Ok(())
    }

    fn on_start(&mut self, ctx: &mut RuntimeContext) -> Result<(), RuntimeError> {
        if self.config.auto_start {
            self.start(ctx);
        }
        Ok(())
    }

    /// A changed wave (waveform, period, amplitude, phase, shift) is taken in
    /// place: the Oscillator keeps running, or stays stopped, and keeps
    /// counting time from its start. A changed `autoStart` is not — whether
    /// the node runs from the start is decided by starting it.
    fn reconfigure(&mut self, data: &serde_json::Value) -> bool {
        let Ok(config) = crate::config::resolve::<OscillatorConfig>(data) else { return false };
        if config.auto_start != self.config.auto_start {
            return false;
        }
        self.config = config;
        true
    }
}

impl ComponentBuilder for Oscillator {
    type Config = OscillatorConfig;
    fn build(id: String, config: Self::Config) -> Result<Self, RuntimeError> {
        Ok(Self::new(id, config))
    }
}
