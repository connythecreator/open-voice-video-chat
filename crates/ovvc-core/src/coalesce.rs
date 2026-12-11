//! Rate-limited coalescing for ephemeral sends.
//!
//! Typing and presence are sent as they happen today. On a low-bandwidth link
//! that is a steady stream of near-identical frames, so a profile may coalesce
//! them to one send per interval while keeping the latest value. The same rule
//! is applied to durable read markers on the network path: the newest marker is
//! the one that matters, and the store still holds every marker locally.
//!
//! The value is always kept, not discarded: a suppressed send leaves the newest
//! value pending, and either the next interval tick or the next offer after the
//! interval flushes it. That is what makes read state converge.

use std::time::Duration;

/// The default coalescing interval: at most one send per second.
pub const DEFAULT_COALESCE_MS: u64 = 1_000;

/// What to do with an offered value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoalesceAction<T> {
    /// Send this value now.
    Send(T),
    /// Keep the value (or replace an older pending one) and send it later.
    Suppressed,
    /// The value is identical to the pending one and was dropped.
    Duplicate,
}

/// A leading-edge rate limiter that retains the newest suppressed value.
///
/// The first value is always sent. Values offered inside the interval replace
/// one another and are flushed by [`Self::tick`] once the interval has passed,
/// or by the first offer after the interval. A send therefore costs at most one
/// per interval plus the leading send.
#[derive(Debug, Clone)]
pub struct Coalescer<T> {
    interval_ms: u64,
    last_sent_ms: Option<u64>,
    pending: Option<T>,
}

impl<T> Coalescer<T> {
    pub fn new(interval_ms: u64) -> Self {
        Self {
            interval_ms,
            last_sent_ms: None,
            pending: None,
        }
    }

    pub fn from_duration(interval: Duration) -> Self {
        let millis = interval.as_millis().min(u128::from(u64::MAX)) as u64;
        Self::new(millis.max(1))
    }

    pub fn interval_ms(&self) -> u64 {
        self.interval_ms
    }

    /// Whether a value is waiting for the next tick.
    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }
}

impl<T: PartialEq> Coalescer<T> {
    /// Offer one value observed at `now_ms`.
    pub fn offer(&mut self, now_ms: u64, value: T) -> CoalesceAction<T> {
        // The interval has passed: send the new value now, which supersedes any
        // older pending value. This is the trailing flush and it keeps the
        // newest state, not the stale one that was waiting.
        if let Some(last) = self.last_sent_ms
            && now_ms.saturating_sub(last) >= self.interval_ms
        {
            self.pending = None;
            self.last_sent_ms = Some(now_ms);
            return CoalesceAction::Send(value);
        }
        if self.pending.as_ref() == Some(&value) {
            return CoalesceAction::Duplicate;
        }
        match self.last_sent_ms {
            None => {
                self.last_sent_ms = Some(now_ms);
                CoalesceAction::Send(value)
            }
            Some(_) => {
                self.pending = Some(value);
                CoalesceAction::Suppressed
            }
        }
    }

    /// Return the pending value when the interval has passed.
    pub fn tick(&mut self, now_ms: u64) -> Option<T> {
        let pending = self.pending.take()?;
        if self
            .last_sent_ms
            .is_some_and(|last| now_ms.saturating_sub(last) < self.interval_ms)
        {
            // Not due yet; put it back.
            self.pending = Some(pending);
            return None;
        }
        self.last_sent_ms = Some(now_ms);
        Some(pending)
    }

    /// Return the pending value immediately, without waiting for the interval.
    pub fn flush(&mut self, now_ms: u64) -> Option<T> {
        let pending = self.pending.take()?;
        self.last_sent_ms = Some(now_ms);
        Some(pending)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_value_is_sent_immediately() {
        let mut coalescer = Coalescer::new(1_000);
        assert_eq!(coalescer.offer(0, "typing"), CoalesceAction::Send("typing"));
    }

    #[test]
    fn fifty_rapid_values_cost_at_most_one_send_per_interval() {
        let mut coalescer = Coalescer::new(1_000);
        let mut sends = 0;
        // 50 typing events over 100 ms.
        for step in 0..50u64 {
            if let CoalesceAction::Send(_) = coalescer.offer(step * 2, "typing") {
                sends += 1;
            }
        }
        assert_eq!(
            sends, 1,
            "only the leading send goes out inside one interval"
        );

        // The trailing value is flushed once the interval has passed.
        let flushed = coalescer.flush(1_000);
        assert_eq!(flushed, Some("typing"));
        assert_eq!(coalescer.tick(1_100), None);
    }

    #[test]
    fn identical_pending_values_are_dropped() {
        let mut coalescer = Coalescer::new(1_000);
        assert!(matches!(coalescer.offer(0, 1), CoalesceAction::Send(1)));
        assert_eq!(coalescer.offer(10, 2), CoalesceAction::Suppressed);
        assert_eq!(coalescer.offer(20, 2), CoalesceAction::Duplicate);
        assert_eq!(coalescer.tick(1_001), Some(2));
    }

    #[test]
    fn a_new_value_after_the_interval_supersedes_the_pending_one() {
        let mut coalescer = Coalescer::new(1_000);
        assert!(matches!(coalescer.offer(0, 1), CoalesceAction::Send(1)));
        assert_eq!(coalescer.offer(10, 2), CoalesceAction::Suppressed);
        // A newer marker arrives after the window: it is sent, and the older
        // pending marker is dropped rather than sent first.
        assert_eq!(coalescer.offer(1_001, 3), CoalesceAction::Send(3));
        assert!(!coalescer.has_pending());
    }

    #[test]
    fn a_pending_marker_survives_until_a_later_offer_flushes_it() {
        // This is the read-marker convergence rule: the store keeps every
        // marker, and the network send may lag, but the newest value is never
        // lost while a client keeps marking.
        let mut coalescer = Coalescer::new(1_000);
        assert!(matches!(coalescer.offer(0, 1), CoalesceAction::Send(1)));
        for (index, at) in [100u64, 200, 300, 400].into_iter().enumerate() {
            coalescer.offer(at, 10 + index);
        }
        assert_eq!(coalescer.tick(600), None, "still inside the interval");
        assert_eq!(coalescer.tick(1_000), Some(13));
    }
}
