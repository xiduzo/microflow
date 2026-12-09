//! The I2C no-ACK throttle — a polled read nothing answers is not asked for at
//! the flow's rate.
//!
//! `StandardFirmata` answers a read of an address nothing ACKs on with a
//! `STRING_DATA` ("I2C: Too few bytes received") and an empty `I2C_REPLY`: 64
//! bytes for every poll, for as long as the read is polled. At a 10 ms
//! interval that is a tenth of the 57600-baud link, spent on a device that is
//! not there, and every other input on the board queues behind it.
//!
//! So after [`NO_ACK_LIMIT`] short replies in a row the runtime polls that read
//! once every [`PROBE_INTERVAL_MS`] instead of at its own interval. The first
//! full reply puts it back on its own interval. The node sees every reply
//! either way, so its "No response" badge appears with the first short reply
//! and clears with the first full one, exactly as without the throttle.

use super::wiring::I2cRead;
use std::collections::HashMap;

/// Consecutive short replies after which a read is slowed to a probe. A device
/// that misses a read now and then (a no-hold sensor mid-conversion) never gets
/// here; a missing one does within eight polls.
pub const NO_ACK_LIMIT: u8 = 8;

/// How often a throttled read is asked for.
pub const PROBE_INTERVAL_MS: u64 = 1000;

/// What a reply means for the read it answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Verdict {
    /// Carry on.
    Nothing,
    /// The read went unanswered [`NO_ACK_LIMIT`] times: probe it instead.
    Throttle(I2cRead),
    /// A throttled read was answered in full: back to its own interval.
    Resume(I2cRead),
}

#[derive(Debug, Default)]
pub(super) struct NoAckThrottle {
    /// Consecutive short replies per polled read, by `(address, register)`.
    misses: HashMap<(u8, u8), u8>,
    /// The reads probed instead of polled at their interval.
    throttled: Vec<I2cRead>,
}

impl NoAckThrottle {
    /// Judge a reply of `len` bytes from `register` of `address`, given the
    /// reads being `polled`. A reply to a read nobody polls (a node's
    /// triggered read, a PN532 frame) is not judged.
    pub(super) fn reply<'a>(
        &mut self,
        polled: impl IntoIterator<Item = &'a I2cRead>,
        address: u8,
        register: u8,
        len: usize,
    ) -> Verdict {
        let answers = |r: &I2cRead| r.address == address && r.register == register;
        if let Some(at) = self.throttled.iter().position(answers) {
            if len < usize::from(self.throttled[at].length) {
                return Verdict::Nothing;
            }
            return Verdict::Resume(self.throttled.remove(at));
        }
        let Some(&read) = polled.into_iter().find(|r| answers(r)) else {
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

    /// Whether `read` is probed instead of polled at its interval.
    pub(super) fn is_throttled(&self, read: I2cRead) -> bool {
        self.throttled.contains(&read)
    }

    /// Forget every read nobody polls any more.
    pub(super) fn settle<'a>(&mut self, polled: impl IntoIterator<Item = &'a I2cRead> + Clone) {
        self.throttled.retain(|r| polled.clone().into_iter().any(|p| p == r));
        self.misses.retain(|&(address, register), _| {
            polled.clone().into_iter().any(|r| r.address == address && r.register == register)
        });
    }

    /// The board reset: nothing is throttled, nothing has been missed.
    pub(super) fn clear(&mut self) {
        self.misses.clear();
        self.throttled.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const READ: I2cRead = I2cRead { address: 0x42, register: 0, length: 2 };

    #[test]
    fn a_read_is_throttled_after_the_limit_of_short_replies_in_a_row() {
        let mut throttle = NoAckThrottle::default();
        for _ in 0..NO_ACK_LIMIT - 1 {
            assert_eq!(throttle.reply(&[READ], 0x42, 0, 0), Verdict::Nothing);
        }
        assert_eq!(throttle.reply(&[READ], 0x42, 0, 0), Verdict::Throttle(READ));
        assert!(throttle.is_throttled(READ));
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
        assert!(!throttle.is_throttled(READ));
    }

    #[test]
    fn a_throttled_read_resumes_on_its_first_full_reply() {
        let mut throttle = NoAckThrottle::default();
        for _ in 0..NO_ACK_LIMIT {
            throttle.reply(&[READ], 0x42, 0, 0);
        }
        assert_eq!(throttle.reply(&[READ], 0x42, 0, 0), Verdict::Nothing);
        assert_eq!(throttle.reply(&[READ], 0x42, 0, 2), Verdict::Resume(READ));
        assert!(!throttle.is_throttled(READ));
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
    fn settling_keeps_a_polled_read_throttled_and_forgets_an_unpolled_one() {
        let mut throttle = NoAckThrottle::default();
        for _ in 0..NO_ACK_LIMIT {
            throttle.reply(&[READ], 0x42, 0, 0);
        }
        let other = I2cRead { address: 0x68, register: 0x3B, length: 6 };
        throttle.settle(&[READ, other]);
        assert!(throttle.is_throttled(READ), "still polled, still throttled");
        throttle.settle(&[other]);
        assert!(!throttle.is_throttled(READ), "the flow no longer reads 0x42");
    }
}
