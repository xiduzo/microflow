//! Interval Component — Generator (software timer).
//!
//! Note vs. the desktop original: the `std::thread` + `std::thread::sleep`
//! self-emit loop and its `Arc<AtomicBool>` "running" flag are dropped. Timing
//! is sans-IO now: `start` arms a wakeup via `ctx.schedule_periodic("_tick", …)`,
//! `dispatch_internal("tick", …)` emits the elapsed-time event and re-arms for
//! the next tick counted from the start (so the cadence does not drift), and
//! `stop` cancels via `ctx.cancel_wakeup("_tick")`. Auto-start moves from
//! `set_event_sender` to `on_start`. Elapsed time is read from `ctx.now_ms()`.

use crate::runtime::{
    Component, ComponentBase, ComponentBuilder, ComponentValue, RuntimeContext, RuntimeError,
};
use std::borrow::Cow;
// `IntervalConfig` lives in the ungated sibling `config` module so the codegen
// emitter shares the exact same fields + defaults (single source of truth — see
// `crate::nodes`).
use super::config::IntervalConfig;

const MIN_INTERVAL_MS: u64 = 16;

pub(crate) struct Interval {
    base: ComponentBase,
    config: IntervalConfig,
    /// `now_ms` captured when the interval (re)started, so each tick can report
    /// elapsed time like the desktop node did.
    started_at_ms: Option<f64>,
}

impl Interval {
    const E_EVENT: &'static str = "event";

    #[must_use]
    pub(crate) fn new(id: String, config: IntervalConfig) -> Self {
        Self {
            base: ComponentBase::new(id, ComponentValue::Number(0.0)),
            config,
            started_at_ms: None,
        }
    }

    /// Period the timer fires at, floored at `MIN_INTERVAL_MS`.
    fn period_ms(&self) -> u64 {
        self.config.interval.max(MIN_INTERVAL_MS)
    }

    fn start(&mut self, ctx: &mut RuntimeContext) {
        // Cancel any outstanding tick before re-arming, mirroring the desktop
        // `self.stop()` at the top of `start`.
        ctx.cancel_wakeup("_tick");
        let now = ctx.now_ms();
        self.started_at_ms = Some(now);
        ctx.schedule_periodic("_tick", now, self.period_ms());
    }

    fn stop(&mut self, ctx: &mut RuntimeContext) {
        ctx.cancel_wakeup("_tick");
        self.started_at_ms = None;
    }

    /// Fired by the runtime when the `_tick` wakeup elapses: emit elapsed-ms on
    /// the `event` handle and re-arm for the next tick, counted from the start.
    fn tick(&mut self, ctx: &mut RuntimeContext) {
        // No active start window (e.g. a stray wakeup after stop): swallow it.
        let Some(start) = self.started_at_ms else { return };
        let elapsed = ctx.now_ms() - start;
        self.base
            .emit_with_value(Self::E_EVENT, Cow::Owned(ComponentValue::Number(elapsed)));
        ctx.schedule_periodic("_tick", start, self.period_ms());
    }
}

impl Component for Interval {
    fn ports() -> &'static [&'static str] {
        &["start", "stop"]
    }

    fn emits() -> &'static [&'static str] {
        // Interval emits elapsed-ms on "event" via emit_with_value (no set_value),
        // so it never emits the implicit "value".
        &[Self::E_EVENT]
    }

    fn base(&self) -> &ComponentBase {
        &self.base
    }
    fn base_mut(&mut self) -> &mut ComponentBase {
        &mut self.base
    }
    fn component_type(&self) -> &'static str {
        "Interval"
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
            _ => Err(RuntimeError::ComponentError(format!("Unknown method: {method}"))),
        }
    }

    fn dispatch_internal(
        &mut self,
        method: &str,
        _value: ComponentValue,
        ctx: &mut RuntimeContext,
    ) -> Result<(), RuntimeError> {
        match method {
            "tick" => {
                self.tick(ctx);
                Ok(())
            }
            _ => Err(RuntimeError::ComponentError(format!("Unknown internal method: {method}"))),
        }
    }

    fn on_start(&mut self, ctx: &mut RuntimeContext) -> Result<(), RuntimeError> {
        if self.config.auto_start {
            self.start(ctx);
        }
        Ok(())
    }
}

impl ComponentBuilder for Interval {
    type Config = IntervalConfig;
    fn build(id: String, config: Self::Config) -> Result<Self, RuntimeError> {
        Ok(Self::new(id, config))
    }
}
