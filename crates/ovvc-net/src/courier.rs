//! Store-and-forward text over a simulated packet-radio link.
//!
//! This is the network-side half of the courier envelope in `ovvc-media`. The
//! media crate owns the envelope, the fragments, the pacer and the seeded link
//! emulator; this module supplies the *extension point* a real radio driver
//! would implement and an in-process implementation that drives the emulator.
//!
//! The path is deliberately not a libp2p stream. A stream promises ordered,
//! reliable bytes and a radio does not provide either: a fragment is a small
//! datagram, the radio is off under a duty cycle, and a lost datagram is gone
//! until the courier layer repeats it. [`Courier`] therefore exposes
//! store-and-forward operations — stage a bundle, advance the clock, collect
//! completions and expiry reports — rather than `read`/`write`.
//!
//! Everything is simulated and in-process. No hardware is touched, nothing
//! sleeps and nothing is sent over the swarm. The default ([`CourierConfig`])
//! is off; an off configuration does no work at all, so the ordinary
//! request-response path is unchanged.

use std::collections::{BTreeMap, BTreeSet};

use thiserror::Error;

use ovvc_core::SignedEvent;
use ovvc_media::{
    AcceptOutcome, BandwidthProfile, BundleId, CourierBundle, CourierError, CourierFragment,
    CourierLink, CourierOutbox, CourierPayload, CourierReceiver, DEFAULT_FRAGMENT_BYTES, DutyCycle,
    ExpiredBundle, LinkConfig, LinkStats, MAX_BUNDLE_BYTES, MAX_FRAGMENT_BYTES, MAX_PAYLOAD_BYTES,
    MAX_PAYLOADS, PayloadId,
};

use crate::PeerId;

/// The canonical bundle header: `version(1) | id(16) | deadline(8) | count(2)`.
/// Kept here so the bridge can pack without re-encoding a bundle first.
const BUNDLE_HEADER_BYTES: usize = 27;

/// Per-payload framing inside a bundle: `payload_id(8) | len(4)`.
const PAYLOAD_HEADER_BYTES: usize = 12;

/// The most events one bridge call will accept. A bounded batch keeps a single
/// transfer from becoming an unbounded queue on a link that is already slow.
pub const MAX_BATCH_EVENTS: usize = 1024;

/// A hard stop on the number of clock jumps one bridge run may take. The
/// emulator advances its clock on every retry, so convergence is bounded; this
/// only turns a configuration mistake into an error instead of a hang.
pub const MAX_POLL_STEPS: u32 = 1_000_000;

/// Optional impairments layered on top of the configured link. The policy
/// (bandwidth, duty cycle, payload cap) lives in [`CourierConfig`]; the
/// medium's badness lives here so a test can model loss without pretending the
/// radio has a different budget.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Impairment {
    /// One-way delay added to every delivered fragment.
    pub base_latency_ms: u64,
    /// Uniform jitter in `0..=jitter_ms`, added on top of the latency.
    pub jitter_ms: u64,
    /// Percentage of send attempts the medium drops, `0..=100`.
    pub loss_percent: u8,
}

/// The network layer's courier settings.
///
/// The default is **off**. An off configuration is not a slow path or a
/// different encoding: it means the courier code never runs, so a build that
/// leaves the default alone behaves exactly as it did before this module
/// existed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CourierConfig {
    /// Whether the store-and-forward path may be used at all.
    pub enabled: bool,
    /// The nominal profile this configuration is serving. Informational: the
    /// byte budget and duty cycle below are what actually drive the pacer.
    pub profile: BandwidthProfile,
    /// Average payload bytes per second over a whole duty period.
    pub bytes_per_second: u64,
    /// The radio's on/off windows.
    pub duty_cycle: DutyCycle,
    /// The largest single event payload this path will carry. Never above the
    /// envelope's [`MAX_PAYLOAD_BYTES`].
    pub max_payload_bytes: usize,
}

impl Default for CourierConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            profile: BandwidthProfile::TextCourier,
            // 250 bits/s, the text-courier floor, expressed as payload bytes.
            bytes_per_second: 31,
            duty_cycle: DutyCycle::CONTINUOUS,
            max_payload_bytes: MAX_PAYLOAD_BYTES,
        }
    }
}

impl CourierConfig {
    /// Explicitly off. Identical to [`Self::default`].
    pub fn disabled() -> Self {
        Self::default()
    }

    /// A text-courier path at 250 bps and a 1% duty cycle: 1000 ms on out of a
    /// 100 s period. This is the low-bandwidth profile the roadmap describes,
    /// not a measured radio configuration.
    pub fn text_courier() -> Self {
        Self {
            enabled: true,
            profile: BandwidthProfile::TextCourier,
            bytes_per_second: 31,
            duty_cycle: DutyCycle {
                on_ms: 1_000,
                off_ms: 99_000,
            },
            max_payload_bytes: MAX_PAYLOAD_BYTES,
        }
    }

    /// Reject a configuration the pacer cannot honour. Enabling the path with
    /// a zero budget or a zero-length on window would otherwise look like a
    /// silent stall.
    pub fn validate(&self) -> Result<(), CourierWireError> {
        if self.bytes_per_second == 0 {
            return Err(CourierWireError::InvalidConfig(
                "bytes_per_second is zero".into(),
            ));
        }
        if self.duty_cycle.on_ms == 0 {
            return Err(CourierWireError::InvalidConfig(
                "duty cycle has a zero on-time".into(),
            ));
        }
        if self.max_payload_bytes == 0 || self.max_payload_bytes > MAX_PAYLOAD_BYTES {
            return Err(CourierWireError::InvalidConfig(format!(
                "max_payload_bytes {} is outside 1..=MAX_PAYLOAD_BYTES",
                self.max_payload_bytes
            )));
        }
        Ok(())
    }

    /// The emulator configuration this policy implies, with a clean medium.
    pub fn link_config(&self) -> LinkConfig {
        LinkConfig {
            bandwidth_bps: self.bytes_per_second.saturating_mul(8),
            base_latency_ms: 0,
            jitter_ms: 0,
            loss_percent: 0,
            duty: self.duty_cycle,
        }
    }
}

/// Why a courier operation was refused.
#[derive(Debug, Error)]
pub enum CourierWireError {
    /// A failure from the media envelope (caps, checksums, incomplete sets).
    #[error(transparent)]
    Media(#[from] CourierError),

    /// The path is off and the caller asked it to carry something anyway.
    #[error("courier path is disabled")]
    Disabled,

    /// The caller asked for more events than one bridge run accepts.
    #[error("courier batch has {count} events, above the {max}-event cap")]
    BatchTooLarge { count: usize, max: usize },

    /// One event is larger than the configured per-payload cap.
    #[error("event {index} is {bytes} bytes, above the {cap}-byte payload cap")]
    PayloadTooLarge {
        index: usize,
        bytes: usize,
        cap: usize,
    },

    /// One event does not fit a whole bundle even on its own, so no amount of
    /// splitting would carry it.
    #[error("event {index} does not fit one courier bundle")]
    EventTooLargeForBundle { index: usize },

    /// The bridge was asked for a bundle budget smaller than the header.
    #[error("courier bundle budget {budget} is below the {header}-byte header")]
    BundleBudgetTooSmall { budget: usize, header: usize },

    /// The simulated clock advanced this many times without draining every
    /// bundle. Treat it as a configuration error, not a normal outcome.
    #[error("courier bridge did not converge within {steps} poll steps")]
    NotConverged { steps: u32 },

    /// A reassembled payload was not a decodable signed event.
    #[error("event {index} did not decode: {reason}")]
    Decode { index: usize, reason: String },

    /// The configuration itself cannot be honoured.
    #[error("invalid courier configuration: {0}")]
    InvalidConfig(String),
}

/// One bundle that completed at a peer.
#[derive(Debug, Clone)]
pub struct CourierDelivery {
    pub from: PeerId,
    pub to: PeerId,
    pub bundle: CourierBundle,
    /// The simulated instant at which the set completed.
    pub at_ms: u64,
}

/// One bundle whose deadline passed before the set completed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CourierExpiry {
    pub from: PeerId,
    pub to: PeerId,
    pub bundle_id: BundleId,
    pub deadline_ms: u64,
    /// Bundle-level retries the sender's outbox recorded. Fragment retries are
    /// counted in [`CourierLinkStats::retried`] instead.
    pub retries: u32,
}

/// Cumulative counters for one courier path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CourierLinkStats {
    /// Bundles handed to the path.
    pub bundles: u64,
    /// Fragments submitted, before retries.
    pub fragments_submitted: u64,
    /// Send attempts, retries included.
    pub attempts: u64,
    /// Attempts the medium delivered.
    pub delivered: u64,
    /// Attempts the medium dropped.
    pub dropped: u64,
    /// Dropped fragments re-queued for another window.
    pub retried: u64,
    /// Fragments the medium could never schedule.
    pub abandoned: u64,
    /// Fragments a receiver refused (for example a bad checksum).
    pub rejected: u64,
}

/// Everything one clock step produced.
#[derive(Debug, Clone, Default)]
pub struct CourierPoll {
    /// Bundles that completed before their deadline.
    pub delivered: Vec<CourierDelivery>,
    /// Bundles whose deadline passed first. Reported, never dropped silently.
    pub expired: Vec<CourierExpiry>,
    /// Cumulative counters at this instant.
    pub stats: CourierLinkStats,
}

/// The extension point for a store-and-forward carrier between two peers.
///
/// An implementation carries encoded [`CourierBundle`]s, not a byte stream. It
/// owns fragmentation, pacing, acknowledgement, retries and expiry; the caller
/// only stages work and advances the clock. It must never block or sleep:
/// [`Self::poll`] is how time moves, and [`Self::next_due_ms`] is how a caller
/// skips to the next interesting instant instead of busy-waiting.
pub trait Courier {
    /// Stage one bundle for delivery from `from` to `to` and return its id.
    ///
    /// Returning does not mean it was sent; it means the path accepted it.
    fn send(
        &mut self,
        from: PeerId,
        to: PeerId,
        bundle: CourierBundle,
        now_ms: u64,
    ) -> Result<BundleId, CourierWireError>;

    /// Advance the emulated clock to `now_ms` and report completions, expiries
    /// and cumulative counters.
    fn poll(&mut self, now_ms: u64) -> CourierPoll;

    /// Acknowledge a delivered bundle, stopping its retry bookkeeping.
    ///
    /// Returns whether the bundle was still unacknowledged.
    fn acknowledge(&mut self, bundle_id: BundleId) -> bool;

    /// Bundles staged but neither acknowledged nor expired.
    fn in_flight(&self) -> usize;

    /// The next instant at which [`Self::poll`] could produce something. A
    /// caller jumps its clock here; `None` means nothing is queued.
    fn next_due_ms(&self) -> Option<u64>;

    /// Cumulative counters without advancing the clock.
    fn stats(&self) -> CourierLinkStats;
}

/// An in-process [`Courier`] backed by the media link emulator.
///
/// Each direction gets its own seeded link, so a transfer from `a` to `b` and
/// one from `b` to `a` behave independently and both are reproducible. The
/// outbox tracks acknowledgement and expiry; the emulator tracks fragments,
/// pacing, loss and retries.
#[derive(Debug)]
pub struct EmulatedCourier {
    config: CourierConfig,
    seed: u64,
    impairment: Impairment,
    fragment_bytes: usize,
    links: BTreeMap<(PeerId, PeerId), CourierLink>,
    receivers: BTreeMap<(PeerId, PeerId), CourierReceiver>,
    outboxes: BTreeMap<(PeerId, PeerId), CourierOutbox>,
    deadlines: BTreeMap<(PeerId, PeerId, BundleId), u64>,
    /// Bundle ids already reported expired or completed too late. Their late
    /// fragments are still on the simulated link and must not be delivered.
    dead: BTreeSet<(PeerId, PeerId, BundleId)>,
    sent_bundles: u64,
    rejected_fragments: u64,
}

impl EmulatedCourier {
    /// A clean, always-on carrier at the configured budget.
    pub fn new(config: CourierConfig, seed: u64) -> Result<Self, CourierWireError> {
        Self::with_impairment(config, seed, Impairment::default())
    }

    /// A carrier with explicit loss, latency and jitter.
    pub fn with_impairment(
        config: CourierConfig,
        seed: u64,
        impairment: Impairment,
    ) -> Result<Self, CourierWireError> {
        config.validate()?;
        // A fragment must fit one pacing window; the default 128-byte fragment
        // does not fit a 31 B/s window, so the fragment size follows the
        // budget down. The emulator would otherwise refuse every fragment.
        let window_bytes = (config
            .bytes_per_second
            .saturating_mul(config.duty_cycle.period_ms())
            / 1_000)
            .max(1) as usize;
        let fragment_bytes = DEFAULT_FRAGMENT_BYTES
            .min(window_bytes)
            .clamp(1, MAX_FRAGMENT_BYTES);
        Ok(Self {
            config,
            seed,
            impairment,
            fragment_bytes,
            links: BTreeMap::new(),
            receivers: BTreeMap::new(),
            outboxes: BTreeMap::new(),
            deadlines: BTreeMap::new(),
            dead: BTreeSet::new(),
            sent_bundles: 0,
            rejected_fragments: 0,
        })
    }

    pub fn config(&self) -> CourierConfig {
        self.config
    }

    /// The datagram size this path uses, derived from the pacing window.
    pub fn fragment_bytes(&self) -> usize {
        self.fragment_bytes
    }

    fn link_seed(&self, from: PeerId, to: PeerId) -> u64 {
        let mut hash = self.seed;
        for byte in from.to_bytes().iter().chain(to.to_bytes().iter()) {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash
    }

    fn make_link(&self, from: PeerId, to: PeerId) -> Result<CourierLink, CourierWireError> {
        let config = LinkConfig {
            bandwidth_bps: self.config.bytes_per_second.saturating_mul(8),
            base_latency_ms: self.impairment.base_latency_ms,
            jitter_ms: self.impairment.jitter_ms,
            loss_percent: self.impairment.loss_percent,
            duty: self.config.duty_cycle,
        };
        Ok(CourierLink::new(config, self.link_seed(from, to))?)
    }

    fn aggregate(&self) -> CourierLinkStats {
        let mut stats = CourierLinkStats {
            bundles: self.sent_bundles,
            rejected: self.rejected_fragments,
            ..CourierLinkStats::default()
        };
        for link in self.links.values() {
            let link: LinkStats = link.stats();
            stats.fragments_submitted += link.submitted;
            stats.attempts += link.attempts;
            stats.delivered += link.delivered;
            stats.dropped += link.dropped;
            stats.retried += link.retried;
            stats.abandoned += link.abandoned;
        }
        stats
    }
}

impl Courier for EmulatedCourier {
    fn send(
        &mut self,
        from: PeerId,
        to: PeerId,
        bundle: CourierBundle,
        now_ms: u64,
    ) -> Result<BundleId, CourierWireError> {
        if !self.config.enabled {
            return Err(CourierWireError::Disabled);
        }
        let key = (from, to);
        if !self.links.contains_key(&key) {
            let link = self.make_link(from, to)?;
            self.links.insert(key, link);
        }
        let fragments = bundle.fragment(self.fragment_bytes)?;
        let link = self.links.get_mut(&key).expect("just inserted");
        for fragment in &fragments {
            link.submit(fragment.clone(), now_ms)?;
        }
        self.outboxes
            .entry(key)
            .or_default()
            .stage(bundle.clone(), self.fragment_bytes)?;
        self.deadlines
            .insert((from, to, bundle.id), bundle.deadline_ms);
        self.sent_bundles += 1;
        Ok(bundle.id)
    }

    fn poll(&mut self, now_ms: u64) -> CourierPoll {
        // Close deadlines first, so a set that completes at or after its
        // deadline is reported as expired rather than delivered late.
        let mut expired = Vec::new();
        for ((from, to), outbox) in self.outboxes.iter_mut() {
            for ExpiredBundle {
                bundle_id,
                deadline_ms,
                retries,
            } in outbox.expire(now_ms)
            {
                expired.push(CourierExpiry {
                    from: *from,
                    to: *to,
                    bundle_id,
                    deadline_ms,
                    retries,
                });
            }
        }
        for expiry in &expired {
            let key = (expiry.from, expiry.to, expiry.bundle_id);
            self.dead.insert(key);
            self.deadlines.remove(&key);
        }

        // Move the medium, then feed every accepted fragment to its receiver.
        let directions: Vec<(PeerId, PeerId)> = self.links.keys().copied().collect();
        let mut delivered = Vec::new();
        for key in directions {
            let fragments: Vec<CourierFragment> =
                self.links.get_mut(&key).expect("link").poll(now_ms);
            let receiver = self.receivers.entry(key).or_default();
            for fragment in fragments {
                match receiver.accept(fragment) {
                    Ok(AcceptOutcome::Buffered | AcceptOutcome::Duplicate) => {}
                    Ok(AcceptOutcome::Complete) => {}
                    Err(_) => self.rejected_fragments += 1,
                }
            }
            let completed = receiver.take_completed();
            if completed.is_empty() {
                continue;
            }
            let outbox = self.outboxes.entry(key).or_default();
            for bundle in completed {
                let id = bundle.id;
                let dead = self.dead.contains(&(key.0, key.1, id));
                let late = now_ms >= bundle.deadline_ms;
                self.deadlines.remove(&(key.0, key.1, id));
                if dead || late {
                    // The deadline was already reported (or closes now). The
                    // bytes exist but they are not a delivery.
                    self.dead.insert((key.0, key.1, id));
                    continue;
                }
                outbox.acknowledge(id);
                delivered.push(CourierDelivery {
                    from: key.0,
                    to: key.1,
                    bundle,
                    at_ms: now_ms,
                });
            }
        }

        CourierPoll {
            delivered,
            expired,
            stats: self.aggregate(),
        }
    }

    fn acknowledge(&mut self, bundle_id: BundleId) -> bool {
        let mut acknowledged = false;
        for ((from, to), outbox) in self.outboxes.iter_mut() {
            if outbox.acknowledge(bundle_id) {
                self.deadlines.remove(&(*from, *to, bundle_id));
                acknowledged = true;
            }
        }
        acknowledged
    }

    fn in_flight(&self) -> usize {
        self.outboxes.values().map(CourierOutbox::pending).sum()
    }

    fn next_due_ms(&self) -> Option<u64> {
        let mut next = self.deadlines.values().copied().min();
        for link in self.links.values() {
            if let Some(instant) = link.next_instant_ms() {
                next = Some(next.map_or(instant, |current| current.min(instant)));
            }
        }
        next
    }

    fn stats(&self) -> CourierLinkStats {
        self.aggregate()
    }
}

/// What a bridge run reassembled.
#[derive(Debug, Clone)]
pub struct CourierBatch {
    /// Every delivered event, restored to the order they were supplied in.
    pub events: Vec<SignedEvent>,
    /// Bundles that expired before they could be delivered.
    pub expired: Vec<CourierExpiry>,
    /// Counters at the end of the run.
    pub stats: CourierLinkStats,
    /// How many bundles the bridge built.
    pub bundles: usize,
}

/// Encodes a batch of signed text events into courier bundles, ships them over
/// a [`Courier`] path and reassembles them in order.
///
/// The bridge knows nothing about radios. It chooses a bundle layout that
/// respects the envelope's caps, hands each bundle to the carrier, and drives
/// the carrier's clock from one scheduled instant to the next. It never
/// busy-waits and never sleeps.
#[derive(Debug, Clone)]
pub struct CourierBridge {
    config: CourierConfig,
    bundle_budget: usize,
}

impl CourierBridge {
    /// A bridge that fills bundles up to the envelope's [`MAX_BUNDLE_BYTES`].
    pub fn new(config: CourierConfig) -> Result<Self, CourierWireError> {
        Self::with_bundle_budget(config, MAX_BUNDLE_BYTES)
    }

    /// A bridge with a smaller per-bundle budget, for a link whose useful
    /// bundle is smaller than the envelope's absolute cap.
    pub fn with_bundle_budget(
        config: CourierConfig,
        bundle_budget: usize,
    ) -> Result<Self, CourierWireError> {
        config.validate()?;
        if bundle_budget < BUNDLE_HEADER_BYTES {
            return Err(CourierWireError::BundleBudgetTooSmall {
                budget: bundle_budget,
                header: BUNDLE_HEADER_BYTES,
            });
        }
        Ok(Self {
            config,
            bundle_budget: bundle_budget.min(MAX_BUNDLE_BYTES),
        })
    }

    pub fn config(&self) -> CourierConfig {
        self.config
    }

    pub fn enabled(&self) -> bool {
        self.config.enabled
    }

    /// Ship `events` from `from` to `to`, then drive the carrier until every
    /// bundle is acknowledged or has expired.
    ///
    /// `None` means the path is disabled and **nothing was done**: the caller
    /// must fall back to its ordinary delivery path. `Some(batch)` means the
    /// courier ran; `batch.events` holds what arrived, in input order, and
    /// `batch.expired` names what did not.
    pub fn transfer<C: Courier + ?Sized>(
        &self,
        courier: &mut C,
        from: PeerId,
        to: PeerId,
        events: &[SignedEvent],
        now_ms: u64,
        deadline_ms: u64,
    ) -> Result<Option<CourierBatch>, CourierWireError> {
        if !self.config.enabled {
            return Ok(None);
        }
        if events.len() > MAX_BATCH_EVENTS {
            return Err(CourierWireError::BatchTooLarge {
                count: events.len(),
                max: MAX_BATCH_EVENTS,
            });
        }
        if events.is_empty() {
            return Ok(Some(CourierBatch {
                events: Vec::new(),
                expired: Vec::new(),
                stats: courier.stats(),
                bundles: 0,
            }));
        }

        let bundles = self.encode_bundles(from, to, events, deadline_ms)?;
        for bundle in &bundles {
            courier.send(from, to, bundle.clone(), now_ms)?;
        }

        let mut delivered = Vec::new();
        let mut expired = Vec::new();
        let mut stats;
        let mut now = now_ms;
        let mut steps = 0u32;
        loop {
            let poll = courier.poll(now);
            delivered.extend(poll.delivered);
            expired.extend(poll.expired);
            stats = poll.stats;

            if courier.in_flight() == 0 {
                break;
            }

            match courier.next_due_ms() {
                Some(next) if next > now => now = next,
                // Defensive: the medium must move forward. If an
                // implementation reports a stale instant, advance one
                // millisecond rather than spin on the same poll.
                Some(_) => now = now.saturating_add(1),
                None => {
                    // Nothing is scheduled but a bundle is still pending: poll
                    // at the deadline so expiry reports it, then stop.
                    let final_now = now.max(deadline_ms);
                    let poll = courier.poll(final_now);
                    delivered.extend(poll.delivered);
                    expired.extend(poll.expired);
                    stats = poll.stats;
                    break;
                }
            }

            steps += 1;
            if steps >= MAX_POLL_STEPS {
                return Err(CourierWireError::NotConverged { steps });
            }
        }

        let mut payloads: BTreeMap<u64, Vec<u8>> = BTreeMap::new();
        for delivery in delivered {
            for payload in delivery.bundle.payloads {
                // A retransmitted bundle can complete twice only if the
                // receiver was replaced; the first copy wins, so a duplicate
                // payload id can never reorder the batch.
                payloads.entry(payload.id.0).or_insert(payload.bytes);
            }
        }

        let mut events_out = Vec::with_capacity(payloads.len());
        for (index, bytes) in payloads {
            let event =
                SignedEvent::from_bytes(&bytes).map_err(|error| CourierWireError::Decode {
                    index: index as usize,
                    reason: error.to_string(),
                })?;
            events_out.push(event);
        }

        Ok(Some(CourierBatch {
            events: events_out,
            expired,
            stats,
            bundles: bundles.len(),
        }))
    }

    fn encode_bundles(
        &self,
        from: PeerId,
        to: PeerId,
        events: &[SignedEvent],
        deadline_ms: u64,
    ) -> Result<Vec<CourierBundle>, CourierWireError> {
        let mut bundles = Vec::new();
        let mut payloads: Vec<CourierPayload> = Vec::new();
        let mut payload_bytes = BUNDLE_HEADER_BYTES;

        for (index, event) in events.iter().enumerate() {
            let bytes = event.to_bytes().map_err(|error| CourierWireError::Decode {
                index,
                reason: error.to_string(),
            })?;
            if bytes.len() > self.config.max_payload_bytes {
                return Err(CourierWireError::PayloadTooLarge {
                    index,
                    bytes: bytes.len(),
                    cap: self.config.max_payload_bytes,
                });
            }
            let addition = PAYLOAD_HEADER_BYTES + bytes.len();
            if BUNDLE_HEADER_BYTES + addition > self.bundle_budget {
                return Err(CourierWireError::EventTooLargeForBundle { index });
            }
            if !payloads.is_empty()
                && (payload_bytes + addition > self.bundle_budget || payloads.len() >= MAX_PAYLOADS)
            {
                bundles.push(self.finish_bundle(from, to, bundles.len(), deadline_ms, payloads)?);
                payloads = Vec::new();
                payload_bytes = BUNDLE_HEADER_BYTES;
            }
            payloads.push(CourierPayload::new(PayloadId(index as u64), bytes)?);
            payload_bytes += addition;
        }

        if !payloads.is_empty() {
            bundles.push(self.finish_bundle(from, to, bundles.len(), deadline_ms, payloads)?);
        }
        Ok(bundles)
    }

    fn finish_bundle(
        &self,
        from: PeerId,
        to: PeerId,
        batch: usize,
        deadline_ms: u64,
        payloads: Vec<CourierPayload>,
    ) -> Result<CourierBundle, CourierWireError> {
        let id = derive_bundle_id(from, to, batch, deadline_ms, &payloads);
        Ok(CourierBundle::new(id, deadline_ms, payloads)?)
    }
}

/// A deterministic bundle id derived from who is talking, which batch it is
/// and the bytes carried. Same batch -> same id on every run, so a replay is
/// reproducible and a retransmitted bundle is recognised as a duplicate.
fn derive_bundle_id(
    from: PeerId,
    to: PeerId,
    batch: usize,
    deadline_ms: u64,
    payloads: &[CourierPayload],
) -> BundleId {
    fn mix(h1: &mut u64, h2: &mut u64, bytes: &[u8]) {
        for &byte in bytes {
            *h1 ^= u64::from(byte);
            *h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
            *h2 = h2.rotate_left(7) ^ u64::from(byte);
            *h2 = h2.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        }
    }

    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0x8422_2325_cbf2_9ce4;
    mix(&mut h1, &mut h2, &from.to_bytes());
    mix(&mut h1, &mut h2, &to.to_bytes());
    mix(&mut h1, &mut h2, &(batch as u64).to_be_bytes());
    mix(&mut h1, &mut h2, &deadline_ms.to_be_bytes());
    for payload in payloads {
        mix(&mut h1, &mut h2, &payload.id.0.to_be_bytes());
        mix(
            &mut h1,
            &mut h2,
            &(payload.bytes.len() as u32).to_be_bytes(),
        );
        mix(&mut h1, &mut h2, &payload.bytes);
    }
    let mut id = [0u8; 16];
    id[..8].copy_from_slice(&h1.to_be_bytes());
    id[8..].copy_from_slice(&h2.to_be_bytes());
    BundleId(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    use ovvc_core::{ChannelId, EventBody, EventKind, GuildId, Identity};

    use crate::transport_identity;

    fn peers() -> (PeerId, PeerId) {
        let alice = transport_identity([0x11; 32]).expect("alice key").1;
        let bob = transport_identity([0x22; 32]).expect("bob key").1;
        (alice, bob)
    }

    fn identity() -> Identity {
        Identity::from_seed([0x42; 32])
    }

    fn text_event(author: &Identity, seq: u64) -> SignedEvent {
        let body = EventBody {
            version: ovvc_core::EVENT_VERSION,
            guild_id: GuildId([1; 32]),
            channel_id: Some(ChannelId([2; 16])),
            author: author.author_id(),
            seq,
            lamport: seq,
            timestamp: seq * 1_000,
            prev: None,
            kind: EventKind::Message {
                body: format!("courier text #{seq}"),
            },
        };
        author.sign_body_legacy(body).expect("sign text event")
    }

    fn events(count: u64) -> Vec<SignedEvent> {
        let author = identity();
        (0..count).map(|seq| text_event(&author, seq)).collect()
    }

    /// Drive a carrier to quiescence, returning the clock instants at which
    /// each bundle completed. This is the same clock-jumping loop the bridge
    /// uses, exposed for the pacing assertion.
    fn drive(courier: &mut EmulatedCourier, deadline_ms: u64) -> Vec<(BundleId, u64)> {
        let mut now = 0u64;
        let mut done = Vec::new();
        while courier.in_flight() > 0 && now <= deadline_ms {
            let poll = courier.poll(now);
            for delivery in poll.delivered {
                done.push((delivery.bundle.id, delivery.at_ms));
            }
            for expiry in poll.expired {
                done.push((expiry.bundle_id, u64::MAX));
            }
            match courier.next_due_ms() {
                Some(next) if next > now => now = next,
                Some(_) => now = now.saturating_add(1),
                None => break,
            }
        }
        done
    }

    /// The 40-event round trip over the text-courier profile. At 31 B/s and a
    /// 1% duty cycle (3100 bytes per 100 s window) the encoded batch needs
    /// several windows; every event must still arrive byte-identically and in
    /// order.
    #[test]
    fn forty_events_round_trip_in_order_at_250_bps_and_one_percent_duty() {
        let (from, to) = peers();
        let config = CourierConfig::text_courier();
        let bridge = CourierBridge::new(config).expect("bridge");
        let mut courier = EmulatedCourier::new(config, 42).expect("courier");
        let input = events(40);

        let batch = bridge
            .transfer(&mut courier, from, to, &input, 0, 3_600_000)
            .expect("transfer")
            .expect("enabled");

        assert!(batch.expired.is_empty(), "nothing may expire");
        assert_eq!(batch.events.len(), input.len(), "every event arrives");
        assert_eq!(batch.bundles, 1, "the batch fits one bundle");
        let rebuilt: Vec<Vec<u8>> = batch
            .events
            .iter()
            .map(|event| event.to_bytes().expect("encode"))
            .collect();
        let expected: Vec<Vec<u8>> = input
            .iter()
            .map(|event| event.to_bytes().expect("encode"))
            .collect();
        assert_eq!(rebuilt, expected, "bodies are byte-identical and ordered");
        assert_eq!(batch.stats.bundles, 1);
        assert_eq!(batch.stats.abandoned, 0);
    }

    /// Ten percent loss with jitter must still converge; the emulator retries
    /// dropped fragments and the counters must reflect it.
    #[test]
    fn ten_percent_loss_and_reordering_converges_and_counts_retries() {
        let (from, to) = peers();
        let config = CourierConfig {
            enabled: true,
            profile: BandwidthProfile::TextCourier,
            bytes_per_second: 1_000,
            duty_cycle: DutyCycle::CONTINUOUS,
            max_payload_bytes: MAX_PAYLOAD_BYTES,
        };
        let impairment = Impairment {
            base_latency_ms: 20,
            jitter_ms: 10,
            loss_percent: 10,
        };
        let bridge = CourierBridge::new(config).expect("bridge");
        let mut courier =
            EmulatedCourier::with_impairment(config, 42, impairment).expect("courier");
        // Enough fragments that a 10% medium dropping some is essentially
        // certain, so the retry counters are not a coin flip.
        let input = events(200);

        let batch = bridge
            .transfer(&mut courier, from, to, &input, 0, 600_000)
            .expect("transfer")
            .expect("enabled");

        assert!(batch.expired.is_empty(), "the deadline is generous");
        assert_eq!(batch.events.len(), input.len());
        assert!(batch.stats.dropped > 0, "the lossy run dropped attempts");
        assert!(batch.stats.retried > 0, "dropped fragments were retried");
        assert_eq!(
            batch.stats.attempts,
            batch.stats.delivered + batch.stats.dropped,
            "every attempt is either delivered or dropped"
        );
        assert_eq!(batch.stats.abandoned, 0);
        let rebuilt: Vec<Vec<u8>> = batch
            .events
            .iter()
            .map(|event| event.to_bytes().expect("encode"))
            .collect();
        let expected: Vec<Vec<u8>> = input
            .iter()
            .map(|event| event.to_bytes().expect("encode"))
            .collect();
        assert_eq!(rebuilt, expected, "reordering does not change the order");
    }

    /// A bundle that cannot complete before its deadline is reported and is
    /// never handed back as a delivered event.
    #[test]
    fn a_bundle_past_its_deadline_is_reported_expired_not_delivered() {
        let (from, to) = peers();
        let config = CourierConfig {
            enabled: true,
            profile: BandwidthProfile::TextCourier,
            bytes_per_second: 31,
            duty_cycle: DutyCycle::CONTINUOUS,
            max_payload_bytes: MAX_PAYLOAD_BYTES,
        };
        let impairment = Impairment {
            // Every fragment arrives long after the deadline.
            base_latency_ms: 5_000,
            jitter_ms: 0,
            loss_percent: 0,
        };
        let bridge = CourierBridge::new(config).expect("bridge");
        let mut courier = EmulatedCourier::with_impairment(config, 7, impairment).expect("courier");
        let input = events(1);

        let batch = bridge
            .transfer(&mut courier, from, to, &input, 0, 1_000)
            .expect("transfer")
            .expect("enabled");

        assert!(
            batch.events.is_empty(),
            "an expired bundle is not delivered"
        );
        assert_eq!(batch.expired.len(), 1, "the expiry is reported");
        assert_eq!(batch.expired[0].deadline_ms, 1_000);
        assert_eq!(batch.expired[0].from, from);
        assert_eq!(batch.expired[0].to, to);
        assert_eq!(courier.in_flight(), 0, "expiry closes the transfer");
    }

    /// Two bundles staged at the same instant share one window's budget. The
    /// first may fill it, but the second must spill into a later window rather
    /// than being sent back to back in the same burst.
    #[test]
    fn two_bundles_from_one_peer_are_paced_across_windows() {
        let (from, to) = peers();
        let config = CourierConfig::text_courier();
        let mut courier = EmulatedCourier::new(config, 9).expect("courier");

        let first = CourierBundle::new(
            BundleId::splat(0xA1),
            10_000_000,
            vec![CourierPayload::new(PayloadId(0), vec![0x11; 2_400]).expect("payload")],
        )
        .expect("first bundle");
        let second = CourierBundle::new(
            BundleId::splat(0xB2),
            10_000_000,
            vec![CourierPayload::new(PayloadId(1), vec![0x22; 2_400]).expect("payload")],
        )
        .expect("second bundle");

        courier
            .send(from, to, first.clone(), 0)
            .expect("send first");
        courier
            .send(from, to, second.clone(), 0)
            .expect("send second");

        let completed = drive(&mut courier, 10_000_000);
        let at = |id: BundleId| {
            completed
                .iter()
                .find(|(bundle, _)| *bundle == id)
                .map(|(_, instant)| *instant)
                .expect("bundle completes")
        };
        let first_at = at(first.id);
        let second_at = at(second.id);
        let period = config.duty_cycle.period_ms();

        assert!(first_at < period, "the first bundle fits the first window");
        assert!(
            second_at >= period,
            "the second bundle is pushed to a later window: {second_at} < {period}"
        );
        assert!(
            second_at > first_at,
            "the two bundles are not sent back to back"
        );
    }

    /// Off by default: the bridge does nothing and the carrier sees no
    /// traffic, so the ordinary path is untouched.
    #[test]
    fn off_by_default_produces_no_courier_traffic() {
        let (from, to) = peers();
        let config = CourierConfig::default();
        assert!(!config.enabled, "the default is off");
        assert!(!CourierConfig::disabled().enabled);
        let bridge = CourierBridge::new(config).expect("bridge");
        let mut courier = EmulatedCourier::new(config, 1).expect("courier");
        let input = events(40);

        let result = bridge
            .transfer(&mut courier, from, to, &input, 0, 600_000)
            .expect("disabled transfer is not an error");

        assert!(result.is_none(), "a disabled path returns nothing to run");
        assert_eq!(courier.in_flight(), 0);
        assert_eq!(courier.stats(), CourierLinkStats::default());
        assert_eq!(courier.stats().bundles, 0);
    }

    /// Duplicate fragments are ignored and a corrupted fragment is refused by
    /// its checksum instead of being reassembled.
    #[test]
    fn duplicate_fragments_are_ignored_and_corruption_is_refused() {
        use ovvc_media::CourierReassembler;

        let bundle = CourierBundle::new(
            BundleId::splat(0xD4),
            60_000,
            vec![CourierPayload::new(PayloadId(0), vec![0x5A; 700]).expect("payload")],
        )
        .expect("bundle");
        let fragments = bundle.fragment(64).expect("fragment");

        let mut receiver = CourierReceiver::new();
        for fragment in &fragments {
            receiver.accept(fragment.clone()).expect("accept");
        }
        let delivered = receiver.take_completed();
        assert_eq!(delivered.len(), 1);

        assert_eq!(
            receiver
                .accept(fragments[0].clone())
                .expect("duplicate accepted"),
            AcceptOutcome::Duplicate
        );
        assert!(receiver.duplicates() > 0, "the duplicate is counted");

        let mut corrupt = fragments[0].clone();
        corrupt.bytes[0] ^= 0xFF;
        let mut reassembler = CourierReassembler::new(bundle.id);
        assert!(
            matches!(
                reassembler.accept(corrupt),
                Err(CourierError::ChecksumMismatch { .. })
            ),
            "a corrupted fragment is refused by checksum"
        );
    }
}
