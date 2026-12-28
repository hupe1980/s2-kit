//! What a session counts, and how long to wait before the next one.

use crate::types::Duration;

/// What a session has done, for an operator rather than an application.
///
/// An application reacts to events; an operator asks a fleet *which gateway is being
/// refused, and how slow is the slowest peer?* — and the engine that saw it is the only
/// place the answer exists. Counters rather than a `Metrics` trait: a hook every consumer
/// must implement to learn a number the session already has is a hook.
///
/// Read them with `stats()` and push them wherever the host's metrics go.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Stats {
    /// Messages put on the wire, `ReceptionStatus` included.
    pub sent: u64,
    /// Frames fed in, whether or not they decoded.
    pub received: u64,
    /// Frames that did not decode at all.
    pub undecodable: u64,
    /// Inbound messages answered with something other than `OK`.
    pub refused: u64,
    /// Inbound messages accepted with warnings — the ones worth looking at before they
    /// become refusals.
    pub accepted_with_warnings: u64,
    /// Outbound messages this side sent that its own validator had something to say
    /// about.
    ///
    /// Counted separately from the inbound ones because they mean the opposite thing: an
    /// inbound warning is a peer to talk to, an outbound one is a bug on this side that
    /// has not been refused yet.
    pub sent_with_warnings: u64,
    /// Duplicate deliveries answered again rather than processed twice.
    pub duplicates: u64,
    /// Outbound messages the peer accepted.
    pub acked: u64,
    /// Outbound messages the peer refused.
    pub nacked: u64,
    /// Outbound messages nothing came back for in time.
    pub ack_timeouts: u64,
    /// Acknowledgements for something never sent, or already given up on.
    pub unmatched_acks: u64,
    /// The sum of every acknowledgement round trip, in milliseconds.
    ///
    /// A sum rather than a mean, because a sum can be added up across sessions;
    /// [`mean_ack_latency_ms`](Self::mean_ack_latency_ms) divides it.
    pub ack_latency_total_ms: u64,
    /// The slowest acknowledgement, in milliseconds — the number a mean hides.
    pub ack_latency_max_ms: u64,
}

impl Stats {
    /// How many outbound messages were answered at all, either way.
    #[must_use]
    pub const fn answered(&self) -> u64 {
        self.acked + self.nacked
    }

    /// The mean acknowledgement round trip in milliseconds, if anything was answered.
    #[must_use]
    pub const fn mean_ack_latency_ms(&self) -> Option<u64> {
        match self.answered() {
            0 => None,
            n => Some(self.ack_latency_total_ms / n),
        }
    }

    pub(crate) fn record_latency(&mut self, latency: Duration) {
        let ms = latency.as_millis();
        self.ack_latency_total_ms = self.ack_latency_total_ms.saturating_add(ms);
        self.ack_latency_max_ms = self.ack_latency_max_ms.max(ms);
    }
}

/// The reconnection delay S2 Connect prescribes.
///
/// `S2C §Reconnection strategy`: `delay_n = random(0, min(max_delay, base_delay × 2^n))`
/// with a base of two seconds and a maximum of six hundred.
///
/// The randomness is a parameter rather than a call into an RNG, so the core stays pure
/// and a test can pin it. [`Backoff::delay_with`] is the convenience for a driver.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    /// The first delay's ceiling.
    pub base: Duration,
    /// The ceiling no delay exceeds.
    pub max: Duration,
}

impl Default for Backoff {
    fn default() -> Self {
        Self {
            base: Duration::from_secs(2),
            max: Duration::from_secs(600),
        }
    }
}

impl Backoff {
    /// The ceiling for attempt `n`, counting from zero.
    #[must_use]
    pub fn ceiling(self, attempt: u32) -> Duration {
        let scaled = self
            .base
            .as_millis()
            .saturating_mul(1u64 << attempt.min(40));
        Duration::from_millis(scaled.min(self.max.as_millis()))
    }

    /// The delay for attempt `n`, given a random number in `[0, 1)`.
    #[must_use]
    pub fn delay(self, attempt: u32, random: f64) -> Duration {
        let ceiling = self.ceiling(attempt).as_millis();
        #[allow(
            clippy::cast_precision_loss,
            clippy::cast_sign_loss,
            clippy::cast_possible_truncation
        )]
        Duration::from_millis((ceiling as f64 * random.clamp(0.0, 1.0)) as u64)
    }

    /// The delay for attempt `n`, drawing the random number itself.
    #[cfg(feature = "std")]
    #[cfg_attr(docsrs, doc(cfg(feature = "std")))]
    #[must_use]
    pub fn delay_with(self, attempt: u32) -> Duration {
        use rand::RngExt as _;
        let mut rng = rand::rng();
        self.delay(attempt, rng.random_range(0.0..1.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_backoff_is_the_one_s2_connect_prescribes() {
        let b = Backoff::default();
        // Ceilings double from two seconds and stop at ten minutes.
        assert_eq!(b.ceiling(0), Duration::from_secs(2));
        assert_eq!(b.ceiling(1), Duration::from_secs(4));
        assert_eq!(b.ceiling(2), Duration::from_secs(8));
        assert_eq!(b.ceiling(20), Duration::from_secs(600));
        assert_eq!(b.ceiling(100), Duration::from_secs(600));
        // And the delay is uniform below the ceiling.
        assert_eq!(b.delay(3, 0.0), Duration::ZERO);
        assert_eq!(b.delay(3, 1.0), Duration::from_secs(16));
        assert_eq!(b.delay(3, 0.5), Duration::from_secs(8));
    }
}
