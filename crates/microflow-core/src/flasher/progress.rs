//! What a flash shows the user while it runs: a phase and a percentage,
//! derived from the [`FlashStep`]s an executor carries out and throttled to
//! what a progress line can show. Both executors feed every step through a
//! [`ProgressReporter`], so the desktop and the browser report the same
//! progress at the same moments.

use super::FlashStep;
use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Where a flash is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, rename_all = "camelCase")]
pub enum FlashPhase {
    /// Resetting the board into its bootloader and getting in sync with it
    /// (every baud it is tried at included).
    Syncing,
    /// Programming pages.
    Writing,
    /// The image is on the board.
    Done,
    /// The flash failed.
    Error,
}

/// One progress report: the phase and how much of the image is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, rename_all = "camelCase")]
pub struct FlashProgress {
    pub phase: FlashPhase,
    /// 0–100: the share of the image's pages programmed.
    pub percent: u8,
}

/// The least time between two reports within one phase: at most ten a
/// second. A new phase, the end and a failure are reported at once.
pub const PROGRESS_INTERVAL_MS: f64 = 100.0;

/// Turns the steps of one flash into throttled [`FlashProgress`] reports.
#[derive(Debug, Default)]
pub struct ProgressReporter {
    last: Option<FlashProgress>,
    last_at_ms: f64,
}

impl ProgressReporter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The step the executor is about to carry out, at `now_ms` (any
    /// monotonic clock). Returns the report to show now, if one is due.
    pub fn observe(&mut self, step: &FlashStep, now_ms: f64) -> Option<FlashProgress> {
        let percent = self.last.map_or(0, |last| last.percent);
        let next = match step {
            FlashStep::Progress { done, total } => {
                FlashProgress { phase: FlashPhase::Writing, percent: percent_of(*done, *total) }
            }
            FlashStep::Done => FlashProgress { phase: FlashPhase::Done, percent: 100 },
            FlashStep::Error { .. } => FlashProgress { phase: FlashPhase::Error, percent },
            // Everything before the first page is getting the bootloader's
            // attention; everything after a page belongs to that page.
            _ => match self.last {
                None => FlashProgress { phase: FlashPhase::Syncing, percent: 0 },
                Some(_) => return None,
            },
        };
        let due = match self.last {
            None => true,
            Some(last) if last == next => false,
            Some(last) => last.phase != next.phase || now_ms - self.last_at_ms >= PROGRESS_INTERVAL_MS,
        };
        if !due {
            return None;
        }
        self.last = Some(next);
        self.last_at_ms = now_ms;
        Some(next)
    }
}

/// `done` of `total`, as a rounded percentage.
#[must_use]
pub fn percent_of(done: u32, total: u32) -> u8 {
    if total == 0 {
        return 0;
    }
    let percent = (u64::from(done) * 100 + u64::from(total) / 2) / u64::from(total);
    u8::try_from(percent.min(100)).unwrap_or(100)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flasher::FlashError;

    fn progress(done: u32, total: u32) -> FlashStep {
        FlashStep::Progress { done, total }
    }

    #[test]
    fn a_flash_reports_syncing_then_writing_then_done() {
        let mut reporter = ProgressReporter::new();
        let reset = FlashStep::Reset { dtr: false, rts: false, delay_ms: 250 };
        assert_eq!(
            reporter.observe(&reset, 0.0),
            Some(FlashProgress { phase: FlashPhase::Syncing, percent: 0 })
        );
        assert_eq!(reporter.observe(&FlashStep::Delay { ms: 50 }, 10.0), None, "nothing new");
        assert_eq!(
            reporter.observe(&progress(1, 4), 20.0),
            Some(FlashProgress { phase: FlashPhase::Writing, percent: 25 }),
            "a new phase is reported at once"
        );
        assert_eq!(reporter.observe(&progress(2, 4), 60.0), None, "within 100 ms of the last");
        assert_eq!(
            reporter.observe(&progress(3, 4), 120.0),
            Some(FlashProgress { phase: FlashPhase::Writing, percent: 75 })
        );
        assert_eq!(
            reporter.observe(&FlashStep::Done, 121.0),
            Some(FlashProgress { phase: FlashPhase::Done, percent: 100 }),
            "the end is reported at once"
        );
    }

    #[test]
    fn a_failure_is_reported_at_once_with_how_far_the_flash_got() {
        let mut reporter = ProgressReporter::new();
        reporter.observe(&progress(1, 2), 0.0);
        assert_eq!(
            reporter.observe(&FlashStep::Error { error: FlashError::SyncFailed }, 1.0),
            Some(FlashProgress { phase: FlashPhase::Error, percent: 50 })
        );
    }
}
