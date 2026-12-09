//! The actor's outgoing `component-events` batch.
//!
//! A turn's component events are for display: the webview's stores keep the
//! latest value per key and paint it once per animation frame. Sending each
//! turn as a Tauri IPC message of its own costs one serialize, one webview
//! eval and one `JSON.parse` per turn, and a busy flow has hundreds of turns a
//! second. [`EventBatch`] is the throttle between the two: at most one message
//! per [`FLUSH_INTERVAL`], carrying every event of the turns since the last
//! one, in the order the runtime emitted them. Nothing is dropped, merged or
//! reordered — the dev log and the wire animation see every event.
//!
//! - **A quiet flow is not delayed.** A turn that arrives [`FLUSH_INTERVAL`] or
//!   more after the last message goes out at once ([`Offer::Send`]). Only the
//!   turns that follow within the interval wait, for the rest of it.
//! - **The buffer is bounded.** [`MAX_BUFFERED_EVENTS`] forces a flush before
//!   the interval is over ([`Offer::Full`]).
//!
//! The batch holds no timer and reads no clock: the actor tells it the time,
//! and arms the one flush timer when the first turn of a batch is held
//! ([`Offer::Held`] with `due_in`). An empty batch has no deadline, so an idle
//! runtime keeps no timer.

use microflow_core::runtime::ComponentEvent;
use std::time::{Duration, Instant};

/// The shortest time between two `component-events` messages: one frame of a
/// 60 Hz display. The webview paints what it received once per frame, so a
/// shorter interval sends messages no frame shows; a longer one is a frame of
/// lag a person can see on a value that follows a knob.
pub const FLUSH_INTERVAL: Duration = Duration::from_millis(16);

/// The most events a batch holds before it is sent early. A flow that emits
/// this many inside one interval is far past what a person can read (it is
/// 64 000 events a second), so the bound is there for a runaway flow: it caps
/// what the actor holds, and keeps one message near 100 kB of JSON.
pub const MAX_BUFFERED_EVENTS: usize = 1024;

/// What became of a turn's events offered to the batch.
#[derive(Debug, PartialEq, Eq)]
pub enum Offer {
    /// Not held: the caller sends them now, as a message of their own.
    Send,
    /// Held. `due_in` is set when they are the first of a new batch: the
    /// caller arms its flush timer for then.
    Held { due_in: Option<Duration> },
    /// Held, and the batch is at its bound: the caller flushes it now.
    Full,
}

/// The events of the turns since the last message, and when that message went.
pub struct EventBatch {
    interval: Duration,
    max_events: usize,
    pending: Vec<ComponentEvent>,
    /// How many turns `pending` holds.
    turns: usize,
    /// When the last message went out; `None` before the first.
    last_sent: Option<Instant>,
}

impl Default for EventBatch {
    fn default() -> Self {
        Self::new(FLUSH_INTERVAL, MAX_BUFFERED_EVENTS)
    }
}

impl EventBatch {
    #[must_use]
    pub fn new(interval: Duration, max_events: usize) -> Self {
        Self { interval, max_events, pending: Vec::new(), turns: 0, last_sent: None }
    }

    /// Offer one turn's `events` at `now`. They are held unless the batch is
    /// empty and the last message is at least an interval old — then nothing
    /// is waiting ahead of them and the caller sends them as they are.
    pub fn offer(&mut self, events: &[ComponentEvent], now: Instant) -> Offer {
        let due = self.last_sent.map(|sent| sent + self.interval);
        if self.pending.is_empty() && !due.is_some_and(|due| now < due) {
            self.last_sent = Some(now);
            return Offer::Send;
        }
        let first = self.pending.is_empty();
        self.pending.extend_from_slice(events);
        self.turns += 1;
        if self.pending.len() >= self.max_events {
            return Offer::Full;
        }
        // `first` implies `due` is in the future: the branch above took the rest.
        let due_in = if first { due.map(|due| due.saturating_duration_since(now)) } else { None };
        Offer::Held { due_in }
    }

    /// When the held events are due; `None` while nothing is held.
    #[must_use]
    pub fn deadline(&self) -> Option<Instant> {
        if self.pending.is_empty() {
            return None;
        }
        self.last_sent.map(|sent| sent + self.interval)
    }

    /// Whether held events are due at `now`.
    #[must_use]
    pub fn is_due(&self, now: Instant) -> bool {
        self.deadline().is_some_and(|deadline| now >= deadline)
    }

    /// Hand everything held to `send` as one slice, in the order offered, and
    /// start the next interval at `now`. `false`, without calling `send`, when
    /// nothing is held.
    pub fn flush(&mut self, now: Instant, send: impl FnOnce(&[ComponentEvent])) -> bool {
        if self.pending.is_empty() {
            return false;
        }
        send(&self.pending);
        self.pending.clear();
        self.turns = 0;
        self.last_sent = Some(now);
        true
    }

    /// How many events are held.
    #[must_use]
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// How many turns the held events came from.
    #[must_use]
    pub fn turns(&self) -> usize {
        self.turns
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use microflow_core::runtime::ComponentValue;

    fn event(sequence: u64) -> ComponentEvent {
        ComponentEvent {
            source: "n".into(),
            source_handle: "value".into(),
            value: ComponentValue::default(),
            edge_id: None,
            sequence,
        }
    }

    fn sequences(events: &[ComponentEvent]) -> Vec<u64> {
        events.iter().map(|event| event.sequence).collect()
    }

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn a_turn_after_a_quiet_interval_is_sent_at_once() {
        let mut batch = EventBatch::default();
        let t0 = Instant::now();
        assert_eq!(batch.offer(&[event(1)], t0), Offer::Send, "the first turn ever");
        assert_eq!(batch.offer(&[event(2)], t0 + FLUSH_INTERVAL), Offer::Send, "a full interval later");
        assert!(batch.is_empty());
        assert_eq!(batch.deadline(), None, "nothing held, nothing to time");
    }

    #[test]
    fn turns_inside_the_interval_are_held_in_order_for_one_flush() {
        let mut batch = EventBatch::default();
        let t0 = Instant::now();
        assert_eq!(batch.offer(&[event(0)], t0), Offer::Send);

        // The first held turn says when the batch is due; the rest ride along.
        assert_eq!(batch.offer(&[event(1), event(2)], t0 + 4 * MS), Offer::Held { due_in: Some(12 * MS) });
        assert_eq!(batch.offer(&[event(3)], t0 + 9 * MS), Offer::Held { due_in: None });
        assert_eq!(batch.offer(&[event(4), event(5)], t0 + 15 * MS), Offer::Held { due_in: None });
        assert_eq!((batch.len(), batch.turns()), (5, 3));
        assert_eq!(batch.deadline(), Some(t0 + FLUSH_INTERVAL));
        assert!(!batch.is_due(t0 + 15 * MS));
        assert!(batch.is_due(t0 + 16 * MS));

        let mut sent = Vec::new();
        assert!(batch.flush(t0 + 16 * MS, |events| sent.push(sequences(events))));
        assert_eq!(sent, vec![vec![1, 2, 3, 4, 5]], "one message, every event, in order");
        assert_eq!((batch.len(), batch.turns(), batch.deadline()), (0, 0, None));
    }

    #[test]
    fn a_turn_is_held_while_earlier_ones_wait_even_past_the_deadline() {
        // The timer is late (a busy actor): a turn that arrives meanwhile goes
        // behind the held ones, never ahead of them as a message of its own.
        let mut batch = EventBatch::default();
        let t0 = Instant::now();
        assert_eq!(batch.offer(&[event(0)], t0), Offer::Send);
        assert_eq!(batch.offer(&[event(1)], t0 + MS), Offer::Held { due_in: Some(15 * MS) });
        assert_eq!(batch.offer(&[event(2)], t0 + 40 * MS), Offer::Held { due_in: None });
        let mut sent = Vec::new();
        batch.flush(t0 + 40 * MS, |events| sent = sequences(events));
        assert_eq!(sent, vec![1, 2]);
    }

    #[test]
    fn a_flush_starts_the_next_interval() {
        let mut batch = EventBatch::default();
        let t0 = Instant::now();
        assert_eq!(batch.offer(&[event(0)], t0), Offer::Send);
        assert_eq!(batch.offer(&[event(1)], t0 + MS), Offer::Held { due_in: Some(15 * MS) });
        // Flushed early (a disconnect, say) at 5 ms: the next message is due
        // an interval after that, not after the first.
        assert!(batch.flush(t0 + 5 * MS, |_| {}));
        assert_eq!(batch.offer(&[event(2)], t0 + 6 * MS), Offer::Held { due_in: Some(15 * MS) });
    }

    #[test]
    fn an_empty_batch_flushes_nothing() {
        let mut batch = EventBatch::default();
        let mut calls = 0;
        assert!(!batch.flush(Instant::now(), |_| calls += 1));
        assert_eq!(calls, 0);
    }

    #[test]
    fn the_bound_asks_for_a_flush_before_the_interval_is_over() {
        let mut batch = EventBatch::new(FLUSH_INTERVAL, 4);
        let t0 = Instant::now();
        assert_eq!(batch.offer(&[event(0)], t0), Offer::Send);
        assert_eq!(batch.offer(&[event(1), event(2)], t0 + MS), Offer::Held { due_in: Some(15 * MS) });
        assert_eq!(batch.offer(&[event(3)], t0 + MS), Offer::Held { due_in: None });
        // A turn is never split: the one that crosses the bound goes whole.
        assert_eq!(batch.offer(&[event(4), event(5)], t0 + 2 * MS), Offer::Full);
        let mut sent = Vec::new();
        assert!(batch.flush(t0 + 2 * MS, |events| sent = sequences(events)));
        assert_eq!(sent, vec![1, 2, 3, 4, 5]);
    }

    /// One second of `turns_per_second` evenly spaced one-event turns, with
    /// the flush timer firing on its deadline. Returns the messages sent.
    fn messages_in_one_second(turns_per_second: u32) -> Vec<Vec<u64>> {
        let mut batch = EventBatch::default();
        let t0 = Instant::now();
        let mut sent = Vec::new();
        for turn in 0..turns_per_second {
            let now = t0 + Duration::from_secs(1) * turn / turns_per_second;
            if let Some(deadline) = batch.deadline().filter(|deadline| *deadline <= now) {
                batch.flush(deadline, |events| sent.push(sequences(events)));
            }
            let events = [event(u64::from(turn))];
            match batch.offer(&events, now) {
                Offer::Send => sent.push(sequences(&events)),
                Offer::Full => {
                    batch.flush(now, |events| sent.push(sequences(events)));
                }
                Offer::Held { .. } => {}
            }
        }
        if let Some(deadline) = batch.deadline() {
            batch.flush(deadline, |events| sent.push(sequences(events)));
        }
        sent
    }

    /// The measurement behind `docs/perf/06-desktop-ipc-batch.md`: IPC
    /// messages a second, where a message per turn is one per turn.
    #[test]
    fn a_300_turn_per_second_load_is_at_most_one_message_per_interval() {
        // 64 = the turn at 0, a flush every 16 ms up to 992, and the tail's.
        for (turns, expected) in [(50, 50), (300, 64), (1000, 64)] {
            let sent = messages_in_one_second(turns);
            println!("{turns} turns/s: {turns} messages unbatched, {} batched", sent.len());
            assert_eq!(sent.len(), expected, "{turns} turns/s");
            let intervals = usize::try_from(Duration::from_secs(1).as_millis() / FLUSH_INTERVAL.as_millis()).unwrap();
            assert!(sent.len() <= intervals + 2, "never more than one message per interval");
            let all: Vec<u64> = sent.into_iter().flatten().collect();
            assert_eq!(all, (0..u64::from(turns)).collect::<Vec<_>>(), "every event, once, in order");
        }
    }
}
