//! The actor's host timers: one thread that sleeps until the earliest deadline
//! and posts that timer's message to the actor's queue.
//!
//! A timer is a deadline (an [`Instant`]) and the [`ActorMsg`] to post when it
//! passes. The thread waits on a condition variable for the earliest deadline:
//! there is no timer wheel to round it to, and no task to schedule per timer.
//! Arming and cancelling take the lock and, when the earliest deadline
//! changed, wake the thread to wait for the new one.
//!
//! **The wait is taken in stages.** A system wakes a sleeping thread late, and
//! later the longer it was asked to sleep: macOS ends a 16 ms wait a median
//! 1.2 ms after its deadline (p99 3.7 ms), a 2 ms wait 0.3 ms after. So the
//! thread never sleeps the whole way: it waits [`STAGE`] of what is left, looks
//! at the clock, and waits again, down to [`LAST_STAGE`], which it waits out.
//! Each stage's lateness is spent inside the time that was left, and only the
//! last, short one lands on the deadline: a median 30 µs after it (p99 under
//! 1 ms) for the same 16 ms, at five wake-ups per timer instead of one.
//!
//! A fired timer is a message in the actor's queue like any other, in arrival
//! order among the serial bytes and commands (see `Actor::run`): a timer does
//! not run on this thread, and the queue's order is what keeps a fast timer
//! from starving the port's reads.

use crate::runtime::host::ActorMsg;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;

/// The share of the time left to a deadline that one stage of the wait covers,
/// as `(numerator, denominator)`.
const STAGE: (u32, u32) = (3, 4);

/// The time left at which the wait goes all the way to the deadline.
const LAST_STAGE: Duration = Duration::from_micros(200);

/// How long to wait now for a deadline `left` away: a stage of it.
fn stage_of(left: Duration) -> Duration {
    if left <= LAST_STAGE {
        left
    } else {
        left * STAGE.0 / STAGE.1
    }
}

/// Names one armed timer, for [`Timers::cancel`]. Never reused.
pub type TimerId = u64;

/// The timers armed and not yet fired or cancelled.
#[derive(Default)]
struct State {
    /// Deadlines, earliest first; ids order the timers that share one. An
    /// entry whose id is no longer in `armed` was cancelled and is skipped.
    queue: BinaryHeap<Reverse<(Instant, TimerId)>>,
    armed: HashMap<TimerId, ActorMsg>,
    next_id: TimerId,
    stopped: bool,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    /// The earliest deadline changed, or the timers stopped.
    changed: Condvar,
}

impl Shared {
    /// A panic never happens under this lock (no message is sent while it is
    /// held), so a poisoned one still guards a consistent state.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The timer thread, as the actor holds it. Dropping it stops the thread;
/// timers still armed never fire.
pub struct Timers {
    shared: Arc<Shared>,
}

impl Timers {
    /// Start the timer thread, posting fired timers to `actor`.
    pub fn new(actor: UnboundedSender<ActorMsg>) -> Self {
        Self::waiting_in(stage_of, actor)
    }

    /// [`Timers::new`], with `wait_for` deciding how long one wait for a
    /// deadline is, given the time left to it.
    fn waiting_in(wait_for: fn(Duration) -> Duration, actor: UnboundedSender<ActorMsg>) -> Self {
        let shared = Arc::new(Shared::default());
        let thread_shared = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("microflow-timers".into())
            .spawn(move || run(&thread_shared, &actor, wait_for));
        if let Err(e) = spawned {
            log::error!("[actor] no timer thread ({e}); timers will not fire");
        }
        Self { shared }
    }

    /// Post `message` to the actor once `deadline` has passed. The id is for
    /// a [`Timers::cancel`]; a timer nobody cancels needs none.
    #[allow(clippy::must_use_candidate)]
    pub fn arm(&self, deadline: Instant, message: ActorMsg) -> TimerId {
        let mut state = self.shared.lock();
        let id = state.next_id;
        state.next_id += 1;
        let earliest = state.queue.peek().map(|Reverse((at, _))| *at);
        state.armed.insert(id, message);
        state.queue.push(Reverse((deadline, id)));
        // The thread is waiting for the deadline that was earliest: only an
        // earlier one changes what it waits for.
        if earliest.map_or(true, |at| deadline < at) {
            self.shared.changed.notify_one();
        }
        id
    }

    /// Drop the timer `id` names, unless it fired already.
    pub fn cancel(&self, id: TimerId) {
        // Its queue entry stays until its deadline, where it is skipped: the
        // thread wakes once for it, and a heap has no cheap removal.
        self.shared.lock().armed.remove(&id);
    }

    /// Drop every timer.
    pub fn clear(&self) {
        let mut state = self.shared.lock();
        state.armed.clear();
        state.queue.clear();
    }
}

impl Drop for Timers {
    fn drop(&mut self) {
        self.shared.lock().stopped = true;
        self.shared.changed.notify_one();
    }
}

/// The timer thread: wait for the earliest deadline, post what is due, until
/// the timers stop or the actor is gone.
fn run(shared: &Shared, actor: &UnboundedSender<ActorMsg>, wait_for: fn(Duration) -> Duration) {
    let mut state = shared.lock();
    loop {
        if state.stopped {
            return;
        }
        let Some(&Reverse((deadline, id))) = state.queue.peek() else {
            state = shared.changed.wait(state).unwrap_or_else(std::sync::PoisonError::into_inner);
            continue;
        };
        let now = Instant::now();
        if deadline > now {
            state = shared
                .changed
                .wait_timeout(state, wait_for(deadline - now))
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
            continue;
        }
        state.queue.pop();
        let Some(message) = state.armed.remove(&id) else { continue };
        // Sent without the lock: the actor may be arming a timer right now.
        drop(state);
        if actor.send(message).is_err() {
            return;
        }
        state = shared.lock();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;

    fn flush(batch: u64) -> ActorMsg {
        ActorMsg::FlushEvents { batch }
    }

    fn batch_of(message: Option<ActorMsg>) -> u64 {
        match message {
            Some(ActorMsg::FlushEvents { batch }) => batch,
            _ => panic!("a fired timer posts the message it was armed with"),
        }
    }

    #[test]
    fn timers_fire_in_deadline_order_whatever_order_they_were_armed_in() {
        let (tx, mut rx) = unbounded_channel();
        let timers = Timers::new(tx);
        let now = Instant::now();
        timers.arm(now + Duration::from_millis(30), flush(3));
        timers.arm(now + Duration::from_millis(10), flush(1));
        timers.arm(now + Duration::from_millis(20), flush(2));
        let fired: Vec<u64> = (0..3).map(|_| batch_of(rx.blocking_recv())).collect();
        assert_eq!(fired, [1, 2, 3]);
        assert!(now.elapsed() >= Duration::from_millis(30), "the last one waited for its deadline");
    }

    #[test]
    fn a_timer_never_fires_ahead_of_its_deadline() {
        let (tx, mut rx) = unbounded_channel();
        let timers = Timers::new(tx);
        for _ in 0..20 {
            let deadline = Instant::now() + Duration::from_millis(3);
            timers.arm(deadline, flush(0));
            batch_of(rx.blocking_recv());
            assert!(Instant::now() >= deadline);
        }
    }

    #[test]
    fn the_stages_of_a_wait_shrink_to_the_deadline() {
        let mut left = Duration::from_millis(16);
        let mut stages = 0;
        while left > Duration::ZERO {
            let stage = stage_of(left);
            assert!(stage <= left, "a stage never passes the deadline");
            left -= stage;
            stages += 1;
        }
        assert!(stages <= 6, "{stages} wake-ups for a 16 ms timer");
        assert_eq!(stage_of(LAST_STAGE), LAST_STAGE, "the last stage is waited out");
    }

    #[test]
    fn a_cancelled_timer_does_not_fire_and_the_ones_after_it_do() {
        let (tx, mut rx) = unbounded_channel();
        let timers = Timers::new(tx);
        let now = Instant::now();
        let cancelled = timers.arm(now + Duration::from_millis(10), flush(1));
        timers.arm(now + Duration::from_millis(20), flush(2));
        timers.cancel(cancelled);
        assert_eq!(batch_of(rx.blocking_recv()), 2);
    }

    #[test]
    fn clearing_drops_every_timer_and_later_ones_still_fire() {
        let (tx, mut rx) = unbounded_channel();
        let timers = Timers::new(tx);
        let now = Instant::now();
        timers.arm(now + Duration::from_millis(10), flush(1));
        timers.arm(now + Duration::from_millis(15), flush(2));
        timers.clear();
        timers.arm(now + Duration::from_millis(30), flush(3));
        assert_eq!(batch_of(rx.blocking_recv()), 3);
    }

    #[test]
    fn a_deadline_already_passed_fires_at_once() {
        let (tx, mut rx) = unbounded_channel();
        let timers = Timers::new(tx);
        let armed = Instant::now();
        timers.arm(armed.checked_sub(Duration::from_millis(5)).unwrap_or(armed), flush(7));
        assert_eq!(batch_of(rx.blocking_recv()), 7);
        assert!(armed.elapsed() < Duration::from_millis(500));
    }

    /// How late a timer's message reaches the actor's queue, waiting in
    /// stages and waiting the whole way, measured turn about so both see the
    /// same machine. Prints; asserts nothing a busy machine could fail.
    #[test]
    #[ignore = "a measurement: cargo test --lib lab_timer_lateness -- --ignored --nocapture"]
    fn lab_timer_lateness() {
        fn lateness(wait_for: fn(Duration) -> Duration, period: Duration, timers_armed: u32) -> Vec<Duration> {
            let (tx, mut rx) = unbounded_channel();
            let timers = Timers::waiting_in(wait_for, tx);
            let start = Instant::now();
            (1..=timers_armed)
                .map(|tick| {
                    let deadline = start + period * tick;
                    timers.arm(deadline, flush(0));
                    batch_of(rx.blocking_recv());
                    deadline.elapsed()
                })
                .collect()
        }
        fn line(label: &str, mut late: Vec<Duration>) {
            late.sort_unstable();
            let at = |percent: usize| late[(late.len() * percent / 100).min(late.len() - 1)];
            eprintln!("{label}: n={} median {:?} p90 {:?} p99 {:?} max {:?}", late.len(), at(50), at(90), at(99), at(100));
        }
        for period_ms in [16, 100, 2] {
            let period = Duration::from_millis(period_ms);
            let timers_armed = u32::try_from(2000 / period_ms).unwrap().min(250);
            let (mut staged, mut whole) = (Vec::new(), Vec::new());
            for _ in 0..3 {
                staged.extend(lateness(stage_of, period, timers_armed));
                whole.extend(lateness(|left| left, period, timers_armed));
            }
            line(&format!("{period_ms} ms timer, waited in stages"), staged);
            line(&format!("{period_ms} ms timer, waited whole   "), whole);
        }
    }

    #[test]
    fn dropping_the_timers_stops_the_thread_and_nothing_armed_fires() {
        let (tx, mut rx) = unbounded_channel();
        let timers = Timers::new(tx);
        timers.arm(Instant::now() + Duration::from_millis(20), flush(1));
        drop(timers);
        // The thread held the only sender: the channel closes without a message.
        assert!(rx.blocking_recv().is_none());
    }
}
