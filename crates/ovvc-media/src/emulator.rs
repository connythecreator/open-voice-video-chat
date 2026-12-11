//! A deterministic store-and-forward link emulator.
//!
//! The emulator is the counterfactual for the courier envelope: given a
//! bandwidth, a duty cycle, a loss percentage, a base latency and a jitter
//! window, plus a seed, it decides exactly which fragments go out, when they
//! arrive and which were dropped. Two runs with the same seed and the same
//! submission order produce the same transcript, so a convergence run can be
//! replayed.
//!
//! It models a packet radio, not a stream: a dropped fragment is placed in the
//! next duty window and retried, because the medium forgets a packet after it
//! is lost and the courier layer is responsible for repeating it. Nothing is
//! modelled as lost forever.

use crate::courier::{CourierError, CourierFragment, CourierPacer, DutyCycle};

/// How the emulated medium behaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkConfig {
    /// Average bits per second over a whole duty period.
    pub bandwidth_bps: u64,
    /// One-way delay added to every delivered fragment, in milliseconds.
    pub base_latency_ms: u64,
    /// Uniform jitter in `0..=jitter_ms`, added on top of the latency. A
    /// jitter window wider than the spacing between fragments reorders them.
    pub jitter_ms: u64,
    /// Percentage of send attempts dropped, in `0..=100`.
    pub loss_percent: u8,
    /// The radio's on/off windows. A fragment may only leave during `on_ms`,
    /// and the pacer will not exceed the bytes a full period budget allows.
    pub duty: DutyCycle,
}

impl LinkConfig {
    /// A clean, always-on link at `bandwidth_bps` with no loss or jitter.
    pub fn continuous(bandwidth_bps: u64) -> Self {
        Self {
            bandwidth_bps,
            base_latency_ms: 0,
            jitter_ms: 0,
            loss_percent: 0,
            duty: DutyCycle::CONTINUOUS,
        }
    }

    /// A `on_ms`/`off_ms` duty-cycled link at an average `bandwidth_bps`.
    pub fn duty_cycled(bandwidth_bps: u64, duty: DutyCycle) -> Self {
        Self {
            bandwidth_bps,
            base_latency_ms: 0,
            jitter_ms: 0,
            loss_percent: 0,
            duty,
        }
    }
}

/// Counters for one emulated transfer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkStats {
    /// Fragments submitted by the caller.
    pub submitted: u64,
    /// Send attempts, including retries.
    pub attempts: u64,
    /// Attempts that were not dropped.
    pub delivered: u64,
    /// Attempts the medium dropped.
    pub dropped: u64,
    /// Dropped fragments that were queued for another window.
    pub retried: u64,
    /// Dropped fragments that could not be retried at all.
    pub abandoned: u64,
}

#[derive(Debug, Clone)]
struct Scheduled {
    at_ms: u64,
    order: u64,
    fragment: CourierFragment,
}

#[derive(Debug, Clone)]
struct Arrived {
    at_ms: u64,
    order: u64,
    fragment: CourierFragment,
}

/// A deterministic emulated packet radio.
///
/// Submit fragments with [`CourierLink::submit`] and advance the clock by
/// calling [`CourierLink::poll`] with increasing instants. Each poll returns
/// the fragments whose delivery instant has been reached, in arrival order,
/// which is where reordering shows up.
#[derive(Debug, Clone)]
pub struct CourierLink {
    config: LinkConfig,
    rng: SplitMix64,
    pacer: CourierPacer,
    scheduled: Vec<Scheduled>,
    arrived: Vec<Arrived>,
    stats: LinkStats,
    order: u64,
}

impl CourierLink {
    pub fn new(config: LinkConfig, seed: u64) -> Result<Self, CourierError> {
        if config.loss_percent > 100 {
            return Err(CourierError::Malformed(format!(
                "loss is {}%, which is above 100%",
                config.loss_percent
            )));
        }
        // The pacer's unit is bytes per second; the config's is bits.
        let bytes_per_second = (config.bandwidth_bps / 8).max(1);
        let pacer = CourierPacer::new(bytes_per_second, config.duty)?;
        Ok(Self {
            config,
            rng: SplitMix64(seed),
            pacer,
            scheduled: Vec::new(),
            arrived: Vec::new(),
            stats: LinkStats::default(),
            order: 0,
        })
    }

    pub fn config(&self) -> LinkConfig {
        self.config
    }

    pub fn stats(&self) -> LinkStats {
        self.stats
    }

    /// Fragments queued for a send attempt but not yet transmitted.
    pub fn queued(&self) -> usize {
        self.scheduled.len()
    }

    /// Fragments transmitted but not yet due to arrive.
    pub fn in_flight(&self) -> usize {
        self.arrived.len()
    }

    /// The earliest instant at which a queued send or a due arrival can
    /// happen, so a caller can jump its clock instead of polling in a loop.
    /// `None` means the link holds nothing.
    pub fn next_instant_ms(&self) -> Option<u64> {
        self.scheduled
            .iter()
            .map(|scheduled| scheduled.at_ms)
            .chain(self.arrived.iter().map(|arrived| arrived.at_ms))
            .min()
    }

    /// Queue one fragment. Returns the instant it is scheduled to leave.
    pub fn submit(&mut self, fragment: CourierFragment, now_ms: u64) -> Result<u64, CourierError> {
        let at_ms = self.pacer.schedule(now_ms, fragment.len())?;
        self.stats.submitted += 1;
        self.order += 1;
        let order = self.order;
        self.scheduled.push(Scheduled {
            at_ms,
            order,
            fragment,
        });
        Ok(at_ms)
    }

    /// Advance the emulated clock to `now_ms` and return the fragments that
    /// have arrived, in the order the medium delivered them.
    pub fn poll(&mut self, now_ms: u64) -> Vec<CourierFragment> {
        // Transmit everything whose send instant has passed. A retry is
        // queued for a later window, so this loop consumes each item once.
        loop {
            let Some(position) = self
                .scheduled
                .iter()
                .enumerate()
                .filter(|(_, scheduled)| scheduled.at_ms <= now_ms)
                .min_by_key(|(_, scheduled)| (scheduled.at_ms, scheduled.order))
                .map(|(position, _)| position)
            else {
                break;
            };
            let scheduled = self.scheduled.remove(position);
            self.transmit(scheduled.fragment, scheduled.at_ms);
        }

        let mut arrived = std::mem::take(&mut self.arrived);
        arrived.sort_by_key(|entry| (entry.at_ms, entry.order));
        let mut due = Vec::new();
        let mut later = Vec::new();
        for entry in arrived {
            if entry.at_ms <= now_ms {
                due.push(entry.fragment);
            } else {
                later.push(entry);
            }
        }
        self.arrived = later;
        due
    }

    fn transmit(&mut self, fragment: CourierFragment, at_ms: u64) {
        self.stats.attempts += 1;
        let lost = self.config.loss_percent > 0
            && self.rng.below(100) < u64::from(self.config.loss_percent);
        if lost {
            self.stats.dropped += 1;
            match self
                .pacer
                .schedule_next_window(at_ms.max(1), fragment.len())
            {
                Ok(next) => {
                    self.stats.retried += 1;
                    self.order += 1;
                    let order = self.order;
                    self.scheduled.push(Scheduled {
                        // Never let a retry land at or before the attempt it
                        // replaces, so the clock always advances.
                        at_ms: next.max(at_ms + 1),
                        order,
                        fragment,
                    });
                }
                // The fragment cannot fit any window, so store-and-forward
                // has no way to carry it. Count it rather than hiding it.
                Err(_) => self.stats.abandoned += 1,
            }
            return;
        }

        let jitter = if self.config.jitter_ms > 0 {
            self.rng.below(self.config.jitter_ms + 1)
        } else {
            0
        };
        let arrive_ms = at_ms + self.config.base_latency_ms + jitter;
        self.stats.delivered += 1;
        self.order += 1;
        let order = self.order;
        self.arrived.push(Arrived {
            at_ms: arrive_ms,
            order,
            fragment,
        });
    }
}

/// SplitMix64: a tiny, fully specified PRNG so a transcript can be replayed
/// across machines and Rust versions without pulling in a dependency.
#[derive(Debug, Clone)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u64) -> u64 {
        if bound == 0 {
            0
        } else {
            self.next_u64() % bound
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::courier::{BundleId, CourierBundle, CourierPayload, CourierReceiver, PayloadId};

    const SEED: u64 = 42;
    const LOSS_PERCENT: u8 = 10;

    fn config() -> LinkConfig {
        LinkConfig {
            bandwidth_bps: 8_000,
            base_latency_ms: 20,
            jitter_ms: 5,
            loss_percent: LOSS_PERCENT,
            duty: DutyCycle::CONTINUOUS,
        }
    }

    fn bundle() -> CourierBundle {
        CourierBundle::new(
            BundleId::splat(0xCC),
            600_000,
            vec![
                CourierPayload::new(PayloadId(1), b"emulated transfer".to_vec()).expect("payload"),
                CourierPayload::new(PayloadId(2), vec![0x5A; 6_000]).expect("payload"),
            ],
        )
        .expect("bundle")
    }

    /// Run one transfer to convergence and return what arrived plus the
    /// counters. The clock is the only thing that advances, so a run is
    /// exactly reproducible.
    fn transfer(seed: u64) -> (Vec<CourierFragment>, LinkStats) {
        let bundle = bundle();
        let fragments = bundle.fragment(64).expect("fragment");
        let mut link = CourierLink::new(config(), seed).expect("link");
        for fragment in &fragments {
            link.submit(fragment.clone(), 0).expect("submit");
        }

        let mut delivered = Vec::new();
        let mut now_ms = 0;
        while delivered.len() < fragments.len() && now_ms < 600_000 {
            now_ms += 100;
            delivered.extend(link.poll(now_ms));
        }
        (delivered, link.stats())
    }

    #[test]
    fn the_same_seed_produces_the_same_transcript() {
        let (first, first_stats) = transfer(SEED);
        let (second, second_stats) = transfer(SEED);

        let summary = |fragments: &[CourierFragment]| {
            fragments
                .iter()
                .map(|fragment| (fragment.bundle_id, fragment.index, fragment.checksum))
                .collect::<Vec<_>>()
        };
        assert_eq!(summary(&first), summary(&second));
        assert_eq!(first_stats, second_stats);
    }

    #[test]
    fn ten_percent_loss_still_converges_with_retries_counted() {
        let expected = bundle();
        let fragment_count = expected.fragment(64).expect("fragment").len();
        let (delivered, stats) = transfer(SEED);

        assert_eq!(delivered.len(), fragment_count, "every fragment arrives");
        assert!(stats.dropped > 0, "the lossy run actually dropped attempts");
        assert!(stats.retried > 0, "a dropped attempt was retried");
        assert_eq!(stats.attempts, stats.delivered + stats.dropped);
        assert_eq!(stats.abandoned, 0);

        let mut receiver = CourierReceiver::new();
        for fragment in delivered {
            receiver.accept(fragment).expect("accept");
        }
        assert_eq!(receiver.take_completed(), vec![expected]);
    }
}
