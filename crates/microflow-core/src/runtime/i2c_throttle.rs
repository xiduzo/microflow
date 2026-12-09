//! The I2C no-ACK throttle — a continuous read nothing answers is not left
//! streaming errors.
//!
//! `StandardFirmata` answers a continuous read of an address nothing ACKs on
//! with a `STRING_DATA` ("I2C: Too few bytes received") and an empty
//! `I2C_REPLY`: 64 bytes every sampling interval, for as long as the read is
//! armed. At a 10 ms interval that is the whole 57600-baud link, spent on a
//! device that is not there, and every other input on the board queues behind
//! it.
//!
//! So after [`NO_ACK_LIMIT`] short replies in a row the runtime stops that read
//! and asks for it once every [`PROBE_INTERVAL_MS`] instead. The first full
//! reply arms the continuous read again, at the rate the flow set. The node sees
//! every reply either way, so its "No response" badge appears with the first
//! short reply and clears with the first full one, exactly as without the
//! throttle.

use super::wiring::I2cContinuousRead;
use std::collections::HashMap;

/// Consecutive short replies after which a continuous read is stopped. A
/// device that misses a read now and then (a no-hold sensor mid-conversion)
/// never gets here; a missing one does within eight sampling intervals.
pub const NO_ACK_LIMIT: u8 = 8;

/// How often a stopped read is asked for again.
pub const PROBE_INTERVAL_MS: u64 = 1000;

/// The internal timer method the probe runs on, on the node that listens to
/// the read. Handled by the runtime, never dispatched to the node.
pub(super) const PROBE_METHOD: &str = "_i2c_probe";

/// What a reply means for the read it answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Carry on.
    Nothing,
    /// The read went unanswered [`NO_ACK_LIMIT`] times: stop it and probe.
    Throttle(I2cContinuousRead),
    /// A stopped read was answered in full: arm it again.
    Resume(I2cContinuousRead),
}

#[derive(Debug, Default)]
pub(super) struct NoAckThrottle {
    /// Consecutive short replies per armed read, by `(address, register)`.
    misses: HashMap<(u8, u8), u8>,
    /// The reads stopped and probed instead.
    throttled: Vec<I2cContinuousRead>,
}

impl NoAckThrottle {
    /// Judge a reply of `len` bytes from `register` of `address`, given the
    /// reads `armed` on the board.
    pub(super) fn reply(&mut self, armed: &[I2cContinuousRead], address: u8, register: u8, len: usize) -> Verdict {
        let answers = |r: &&I2cContinuousRead| r.address == address && r.register == register;
        if let Some(at) = self.throttled.iter().position(|r| answers(&r)) {
            if len < usize::from(self.throttled[at].length) {
                return Verdict::Nothing;
            }
            return Verdict::Resume(self.throttled.remove(at));
        }
        let Some(&read) = armed.iter().find(answers) else {
            return Verdict::Nothing;
        };
        if len >= usize::from(read.length) {
            self.misses.remove(&(address, register));
            return Verdict::Nothing;
        }
        let misses = self.misses.entry((address, register)).or_default();
        *misses += 1;
        if *misses < NO_ACK_LIMIT {
            return Verdict::Nothing;
        }
        self.misses.remove(&(address, register));
        self.throttled.push(read);
        Verdict::Throttle(read)
    }

    /// The reads stopped at the moment.
    pub(super) fn throttled(&self) -> &[I2cContinuousRead] {
        &self.throttled
    }

    /// Forget every read the flow no longer wants, then take the stopped ones
    /// out of `desired`: what is left is what belongs on the board.
    pub(super) fn settle(&mut self, desired: &mut Vec<I2cContinuousRead>) {
        self.throttled.retain(|r| desired.contains(r));
        self.misses.retain(|&(address, register), _| {
            desired.iter().any(|r| r.address == address && r.register == register)
        });
        for stopped in &self.throttled {
            if let Some(at) = desired.iter().position(|r| r == stopped) {
                desired.remove(at);
            }
        }
    }

    /// The board reset: nothing is stopped, nothing has been missed.
    pub(super) fn clear(&mut self) {
        self.misses.clear();
        self.throttled.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const READ: I2cContinuousRead = I2cContinuousRead { address: 0x42, register: 0, length: 2 };

    #[test]
    fn a_read_is_throttled_after_the_limit_of_short_replies_in_a_row() {
        let mut throttle = NoAckThrottle::default();
        for _ in 0..NO_ACK_LIMIT - 1 {
            assert_eq!(throttle.reply(&[READ], 0x42, 0, 0), Verdict::Nothing);
        }
        assert_eq!(throttle.reply(&[READ], 0x42, 0, 0), Verdict::Throttle(READ));
        assert_eq!(throttle.throttled(), &[READ]);
    }

    #[test]
    fn a_full_reply_in_between_starts_the_count_over() {
        let mut throttle = NoAckThrottle::default();
        for _ in 0..5 {
            for _ in 0..NO_ACK_LIMIT - 1 {
                assert_eq!(throttle.reply(&[READ], 0x42, 0, 1), Verdict::Nothing);
            }
            assert_eq!(throttle.reply(&[READ], 0x42, 0, 2), Verdict::Nothing);
        }
        assert_eq!(throttle.throttled().len(), 0);
    }

    #[test]
    fn a_throttled_read_resumes_on_its_first_full_reply() {
        let mut throttle = NoAckThrottle::default();
        for _ in 0..NO_ACK_LIMIT {
            throttle.reply(&[READ], 0x42, 0, 0);
        }
        // The probe's replies, with the read no longer armed.
        assert_eq!(throttle.reply(&[], 0x42, 0, 0), Verdict::Nothing);
        assert_eq!(throttle.reply(&[], 0x42, 0, 2), Verdict::Resume(READ));
        assert_eq!(throttle.throttled().len(), 0);
    }

    #[test]
    fn a_reply_for_another_read_is_not_counted() {
        let mut throttle = NoAckThrottle::default();
        for _ in 0..NO_ACK_LIMIT * 2 {
            assert_eq!(throttle.reply(&[READ], 0x43, 0, 0), Verdict::Nothing);
            assert_eq!(throttle.reply(&[READ], 0x42, 7, 0), Verdict::Nothing);
        }
    }

    #[test]
    fn settling_keeps_a_wanted_read_stopped_and_forgets_an_unwanted_one() {
        let mut throttle = NoAckThrottle::default();
        for _ in 0..NO_ACK_LIMIT {
            throttle.reply(&[READ], 0x42, 0, 0);
        }
        let other = I2cContinuousRead { address: 0x68, register: 0x3B, length: 6 };
        let mut desired = vec![READ, other];
        throttle.settle(&mut desired);
        assert_eq!(desired, vec![other], "the stopped read stays off the board");
        let mut desired = vec![other];
        throttle.settle(&mut desired);
        assert!(throttle.throttled().is_empty(), "the flow no longer reads 0x42");
    }
}
