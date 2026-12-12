//! Store-and-forward courier envelope for packet radios.
//!
//! LoRa and BLE are not streams: they deliver small packets, often after a
//! duty-cycle window, with loss and reordering. A voice call cannot run over
//! them, and modelling them as a libp2p stream would be a lie. This module is
//! the honest shape instead: a signed batch of events is packed into one
//! [`CourierBundle`], cut into deterministic [`CourierFragment`]s, paced across
//! windows by a [`CourierPacer`], retried until acknowledged, and finally
//! reassembled byte-for-byte by a [`CourierReceiver`].
//!
//! Nothing here sleeps, opens a socket or knows about a radio. Every function
//! takes the caller's clock in milliseconds and returns the instant the caller
//! should act at, so the same code runs in a test, a daemon and a simulator.
//!
//! Payloads are opaque bytes. Compression is a caller decision and is not done
//! here; the roadmap's delta encoding and zstd step, if it lands, happens
//! before [`CourierBundle::new`].

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use thiserror::Error;

/// Wire version of the encoded bundle.
pub const COURIER_VERSION: u8 = 1;

/// The largest encoded bundle this crate will build or accept.
pub const MAX_BUNDLE_BYTES: usize = 1024 * 1024;

/// The largest single payload inside a bundle.
pub const MAX_PAYLOAD_BYTES: usize = 256 * 1024;

/// The most payloads one bundle may carry.
pub const MAX_PAYLOADS: usize = 8192;

/// The largest fragment a caller may ask for. A LoRa packet is far smaller;
/// the cap only stops a caller from asking for an unbounded datagram.
pub const MAX_FRAGMENT_BYTES: usize = 4096;

/// A conservative default that fits a LoRa-style MTU with the header added.
pub const DEFAULT_FRAGMENT_BYTES: usize = 128;

/// The most fragments one bundle may be cut into.
pub const MAX_FRAGMENTS: u32 = 65_535;

/// The most bundles one receiver will hold half-assembled at once.
pub const MAX_PENDING_BUNDLES: usize = 64;

/// A bundle identifier. Random or derived by the caller; this type only
/// requires it to be stable for the life of the transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BundleId(pub [u8; 16]);

impl BundleId {
    /// A deterministic id from a single byte, useful in examples and tests.
    pub const fn splat(byte: u8) -> Self {
        BundleId([byte; 16])
    }
}

impl fmt::Display for BundleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        Ok(())
    }
}

/// A payload identifier, unique within its bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PayloadId(pub u64);

/// One bounded opaque payload carried by a bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CourierPayload {
    pub id: PayloadId,
    pub bytes: Vec<u8>,
}

impl CourierPayload {
    /// A payload, checked against [`MAX_PAYLOAD_BYTES`].
    pub fn new(id: PayloadId, bytes: Vec<u8>) -> Result<Self, CourierError> {
        if bytes.len() > MAX_PAYLOAD_BYTES {
            return Err(CourierError::PayloadTooLarge(bytes.len()));
        }
        Ok(Self { id, bytes })
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// A batch of payloads that one store-and-forward hop carries.
///
/// The deadline is absolute, in whatever monotonic millisecond clock the
/// caller uses everywhere else. A bundle that reaches its deadline without an
/// acknowledgement is reported by [`CourierOutbox::expire`], never dropped in
/// silence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CourierBundle {
    pub id: BundleId,
    pub deadline_ms: u64,
    pub payloads: Vec<CourierPayload>,
}

impl CourierBundle {
    pub fn new(
        id: BundleId,
        deadline_ms: u64,
        payloads: Vec<CourierPayload>,
    ) -> Result<Self, CourierError> {
        if payloads.len() > MAX_PAYLOADS {
            return Err(CourierError::TooManyPayloads(payloads.len()));
        }
        let bundle = Self {
            id,
            deadline_ms,
            payloads,
        };
        if bundle.encoded_len() > MAX_BUNDLE_BYTES {
            return Err(CourierError::BundleTooLarge(bundle.encoded_len()));
        }
        Ok(bundle)
    }

    /// Total payload bytes, which is what the link budget applies to.
    pub fn payload_bytes(&self) -> usize {
        self.payloads.iter().map(CourierPayload::len).sum()
    }

    /// Bytes of the canonical encoding, header included.
    pub fn encoded_len(&self) -> usize {
        let header = 1 + 16 + 8 + 2;
        header
            + self
                .payloads
                .iter()
                .map(|payload| 8 + 4 + payload.bytes.len())
                .sum::<usize>()
    }

    /// The canonical encoding. Deterministic for a given bundle: payload order
    /// is the vector order and every field is fixed width big-endian.
    pub fn encode(&self) -> Result<Vec<u8>, CourierError> {
        let total = self.encoded_len();
        if total > MAX_BUNDLE_BYTES {
            return Err(CourierError::BundleTooLarge(total));
        }
        let count = u16::try_from(self.payloads.len())
            .map_err(|_| CourierError::TooManyPayloads(self.payloads.len()))?;

        let mut out = Vec::with_capacity(total);
        out.push(COURIER_VERSION);
        out.extend_from_slice(&self.id.0);
        out.extend_from_slice(&self.deadline_ms.to_be_bytes());
        out.extend_from_slice(&count.to_be_bytes());
        for payload in &self.payloads {
            let len = u32::try_from(payload.bytes.len())
                .map_err(|_| CourierError::PayloadTooLarge(payload.bytes.len()))?;
            out.extend_from_slice(&payload.id.0.to_be_bytes());
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(&payload.bytes);
        }
        Ok(out)
    }

    /// Parse the canonical encoding, enforcing the same caps the builder does.
    pub fn decode(bytes: &[u8]) -> Result<Self, CourierError> {
        if bytes.len() < 27 {
            return Err(CourierError::Malformed(format!(
                "bundle is {} bytes, shorter than the 27-byte header",
                bytes.len()
            )));
        }
        if bytes[0] != COURIER_VERSION {
            return Err(CourierError::Malformed(format!(
                "unsupported courier version {}",
                bytes[0]
            )));
        }
        let mut id = [0u8; 16];
        id.copy_from_slice(&bytes[1..17]);
        let deadline_ms = u64::from_be_bytes(
            bytes[17..25]
                .try_into()
                .map_err(|_| CourierError::Malformed("truncated deadline".into()))?,
        );
        let count = usize::from(u16::from_be_bytes([bytes[25], bytes[26]]));
        if count > MAX_PAYLOADS {
            return Err(CourierError::TooManyPayloads(count));
        }

        let mut offset = 27;
        let mut payloads = Vec::with_capacity(count);
        let mut payload_bytes = 0usize;
        for _ in 0..count {
            if offset + 12 > bytes.len() {
                return Err(CourierError::Malformed("truncated payload header".into()));
            }
            let payload_id = u64::from_be_bytes(
                bytes[offset..offset + 8]
                    .try_into()
                    .map_err(|_| CourierError::Malformed("truncated payload id".into()))?,
            );
            let len = u32::from_be_bytes(
                bytes[offset + 8..offset + 12]
                    .try_into()
                    .map_err(|_| CourierError::Malformed("truncated payload length".into()))?,
            ) as usize;
            if len > MAX_PAYLOAD_BYTES {
                return Err(CourierError::PayloadTooLarge(len));
            }
            offset += 12;
            if offset + len > bytes.len() {
                return Err(CourierError::Malformed(format!(
                    "payload declares {len} bytes with {} left",
                    bytes.len() - offset
                )));
            }
            payload_bytes += len;
            if payload_bytes > MAX_BUNDLE_BYTES {
                return Err(CourierError::BundleTooLarge(payload_bytes));
            }
            payloads.push(CourierPayload {
                id: PayloadId(payload_id),
                bytes: bytes[offset..offset + len].to_vec(),
            });
            offset += len;
        }
        if offset != bytes.len() {
            return Err(CourierError::Malformed(format!(
                "{} trailing bytes after the bundle",
                bytes.len() - offset
            )));
        }
        CourierBundle::new(BundleId(id), deadline_ms, payloads)
    }

    /// Cut the encoding into at most `fragment_bytes` chunks.
    ///
    /// The split is deterministic: index 0 holds the first chunk, index
    /// `count - 1` the last, and every chunk but the last is exactly
    /// `fragment_bytes` long.
    pub fn fragment(&self, fragment_bytes: usize) -> Result<Vec<CourierFragment>, CourierError> {
        if fragment_bytes == 0 || fragment_bytes > MAX_FRAGMENT_BYTES {
            return Err(CourierError::InvalidFragmentSize(fragment_bytes));
        }
        let encoded = self.encode()?;
        let count = encoded.len().div_ceil(fragment_bytes);
        let count = u32::try_from(count).map_err(|_| CourierError::TooManyFragments(count))?;
        if count > MAX_FRAGMENTS {
            return Err(CourierError::TooManyFragments(count as usize));
        }
        Ok(encoded
            .chunks(fragment_bytes)
            .enumerate()
            .map(|(index, chunk)| {
                CourierFragment::new(self.id, index as u32, count, chunk.to_vec())
            })
            .collect())
    }
}

/// One fragment of one bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CourierFragment {
    pub bundle_id: BundleId,
    pub index: u32,
    pub count: u32,
    pub bytes: Vec<u8>,
    /// CRC-32 (IEEE) over `bytes`, so a bit-flipped fragment is refused
    /// rather than reassembled into a corrupt bundle.
    pub checksum: u32,
}

impl CourierFragment {
    pub fn new(bundle_id: BundleId, index: u32, count: u32, bytes: Vec<u8>) -> Self {
        let checksum = crc32(&bytes);
        Self {
            bundle_id,
            index,
            count,
            bytes,
            checksum,
        }
    }

    /// Whether the carried bytes still match the checksum.
    pub fn is_intact(&self) -> bool {
        crc32(&self.bytes) == self.checksum
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bytes.is_empty()
    }
}

/// Accumulates the fragments of one bundle.
///
/// Fragments may arrive in any order and duplicates are ignored. A fragment
/// that contradicts an earlier one at the same index is an error, not a
/// silent overwrite, because the two halves of the set cannot both be right.
#[derive(Debug, Clone)]
pub struct CourierReassembler {
    bundle_id: BundleId,
    count: Option<u32>,
    fragments: BTreeMap<u32, Vec<u8>>,
    total_bytes: usize,
}

impl CourierReassembler {
    pub fn new(bundle_id: BundleId) -> Self {
        Self {
            bundle_id,
            count: None,
            fragments: BTreeMap::new(),
            total_bytes: 0,
        }
    }

    pub fn bundle_id(&self) -> BundleId {
        self.bundle_id
    }

    /// How many distinct fragments have been accepted.
    pub fn received(&self) -> usize {
        self.fragments.len()
    }

    /// The fragment count the first accepted fragment declared, if any.
    pub fn expected(&self) -> Option<u32> {
        self.count
    }

    pub fn is_complete(&self) -> bool {
        match self.count {
            Some(count) => self.fragments.len() == count as usize,
            None => false,
        }
    }

    /// Accept one fragment.
    pub fn accept(&mut self, fragment: CourierFragment) -> Result<AcceptOutcome, CourierError> {
        if fragment.bundle_id != self.bundle_id {
            return Err(CourierError::UnexpectedBundle {
                expected: self.bundle_id,
                actual: fragment.bundle_id,
            });
        }
        if !fragment.is_intact() {
            return Err(CourierError::ChecksumMismatch {
                index: fragment.index,
                expected: fragment.checksum,
                actual: crc32(&fragment.bytes),
            });
        }
        if fragment.count == 0 {
            return Err(CourierError::Malformed("fragment count is zero".into()));
        }
        if fragment.index >= fragment.count {
            return Err(CourierError::IndexOutOfRange {
                index: fragment.index,
                count: fragment.count,
            });
        }
        match self.count {
            None => self.count = Some(fragment.count),
            Some(count) if count != fragment.count => {
                return Err(CourierError::CountMismatch {
                    expected: count,
                    actual: fragment.count,
                });
            }
            Some(_) => {}
        }

        if let Some(existing) = self.fragments.get(&fragment.index) {
            return if existing == &fragment.bytes {
                Ok(AcceptOutcome::Duplicate)
            } else {
                Err(CourierError::FragmentConflict {
                    index: fragment.index,
                })
            };
        }

        let total = self.total_bytes + fragment.bytes.len();
        if total > MAX_BUNDLE_BYTES {
            return Err(CourierError::BundleTooLarge(total));
        }
        self.total_bytes = total;
        self.fragments.insert(fragment.index, fragment.bytes);
        Ok(if self.is_complete() {
            AcceptOutcome::Complete
        } else {
            AcceptOutcome::Buffered
        })
    }

    /// Join the set and parse it. Refuses an incomplete set by name.
    pub fn assemble(&self) -> Result<CourierBundle, CourierError> {
        let count = self.count.ok_or(CourierError::Incomplete {
            received: 0,
            expected: 0,
        })?;
        if self.fragments.len() != count as usize {
            return Err(CourierError::Incomplete {
                received: self.fragments.len(),
                expected: count,
            });
        }
        let mut encoded = Vec::with_capacity(self.total_bytes);
        for index in 0..count {
            let chunk = self.fragments.get(&index).ok_or(CourierError::Incomplete {
                received: self.fragments.len(),
                expected: count,
            })?;
            encoded.extend_from_slice(chunk);
        }
        CourierBundle::decode(&encoded)
    }
}

/// What [`CourierReassembler::accept`] did with a fragment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcceptOutcome {
    /// Kept; the set is still incomplete.
    Buffered,
    /// The same bytes were already held at this index; ignored.
    Duplicate,
    /// This fragment completed the set.
    Complete,
}

/// A receiver that holds several bundles at once and remembers finished ones
/// so a retransmitted bundle is not delivered twice.
#[derive(Debug, Default)]
pub struct CourierReceiver {
    pending: BTreeMap<BundleId, CourierReassembler>,
    completed: BTreeSet<BundleId>,
    ready: Vec<CourierBundle>,
    duplicates: u64,
}

impl CourierReceiver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fragments that were recognised as copies and ignored.
    pub fn duplicates(&self) -> u64 {
        self.duplicates
    }

    /// Bundles still being assembled.
    pub fn pending(&self) -> usize {
        self.pending.len()
    }

    /// Accept a fragment, assembling and queueing its bundle on completion.
    pub fn accept(&mut self, fragment: CourierFragment) -> Result<AcceptOutcome, CourierError> {
        if self.completed.contains(&fragment.bundle_id) {
            self.duplicates += 1;
            return Ok(AcceptOutcome::Duplicate);
        }
        if !self.pending.contains_key(&fragment.bundle_id)
            && self.pending.len() >= MAX_PENDING_BUNDLES
        {
            return Err(CourierError::TooManyBundles(self.pending.len() + 1));
        }

        let bundle_id = fragment.bundle_id;
        let outcome = {
            let entry = self
                .pending
                .entry(bundle_id)
                .or_insert_with(|| CourierReassembler::new(bundle_id));
            entry.accept(fragment)?
        };
        match outcome {
            AcceptOutcome::Duplicate => {
                self.duplicates += 1;
                Ok(AcceptOutcome::Duplicate)
            }
            AcceptOutcome::Buffered => Ok(AcceptOutcome::Buffered),
            AcceptOutcome::Complete => {
                let reassembler = self.pending.remove(&bundle_id).expect("entry");
                let bundle = reassembler.assemble()?;
                self.completed.insert(bundle.id);
                self.ready.push(bundle);
                Ok(AcceptOutcome::Complete)
            }
        }
    }

    /// Drain the bundles that completed since the last call.
    pub fn take_completed(&mut self) -> Vec<CourierBundle> {
        std::mem::take(&mut self.ready)
    }
}

/// What the outbox reports when a bundle reaches its deadline unacknowledged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiredBundle {
    pub bundle_id: BundleId,
    pub deadline_ms: u64,
    pub retries: u32,
}

#[derive(Debug, Clone)]
struct PendingBundle {
    bundle: CourierBundle,
    fragment_bytes: usize,
    retries: u32,
    acknowledged: bool,
}

/// Tracks bundles until they are acknowledged or expire.
///
/// The outbox does not send. It remembers enough state to re-cut a bundle for
/// a retry and to report a deadline, which keeps the transport policy out of
/// the envelope.
#[derive(Debug, Default)]
pub struct CourierOutbox {
    pending: BTreeMap<BundleId, PendingBundle>,
}

impl CourierOutbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a bundle and cut it. Returns the fragment count.
    pub fn stage(
        &mut self,
        bundle: CourierBundle,
        fragment_bytes: usize,
    ) -> Result<usize, CourierError> {
        let fragments = bundle.fragment(fragment_bytes)?;
        let count = fragments.len();
        self.pending.insert(
            bundle.id,
            PendingBundle {
                bundle,
                fragment_bytes,
                retries: 0,
                acknowledged: false,
            },
        );
        Ok(count)
    }

    /// Mark a bundle delivered. Returns whether it was still pending.
    pub fn acknowledge(&mut self, bundle_id: BundleId) -> bool {
        match self.pending.get_mut(&bundle_id) {
            Some(pending) if !pending.acknowledged => {
                pending.acknowledged = true;
                true
            }
            _ => false,
        }
    }

    /// Re-cut an unacknowledged bundle for another attempt.
    ///
    /// Returns `None` once the bundle is acknowledged, expired or unknown, so
    /// a retry cannot resurrect work the deadline already closed.
    pub fn retry(
        &mut self,
        bundle_id: BundleId,
        now_ms: u64,
    ) -> Option<Result<Vec<CourierFragment>, CourierError>> {
        let pending = self.pending.get_mut(&bundle_id)?;
        if pending.acknowledged || now_ms >= pending.bundle.deadline_ms {
            return None;
        }
        pending.retries += 1;
        Some(pending.bundle.fragment(pending.fragment_bytes))
    }

    /// Remove and report every unacknowledged bundle whose deadline has
    /// passed. Nothing is discarded without being returned here.
    pub fn expire(&mut self, now_ms: u64) -> Vec<ExpiredBundle> {
        let mut expired = Vec::new();
        let ids: Vec<BundleId> = self
            .pending
            .iter()
            .filter(|(_, pending)| !pending.acknowledged && pending.bundle.deadline_ms <= now_ms)
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(pending) = self.pending.remove(&id) {
                expired.push(ExpiredBundle {
                    bundle_id: id,
                    deadline_ms: pending.bundle.deadline_ms,
                    retries: pending.retries,
                });
            }
        }
        expired
    }

    /// How many staged bundles are still awaiting an acknowledgement.
    pub fn pending(&self) -> usize {
        self.pending
            .values()
            .filter(|pending| !pending.acknowledged)
            .count()
    }

    pub fn is_acknowledged(&self, bundle_id: BundleId) -> bool {
        self.pending
            .get(&bundle_id)
            .is_some_and(|pending| pending.acknowledged)
    }
}

/// An on/off duty cycle: a window of `on_ms` during which the radio may
/// transmit, followed by `off_ms` during which it may not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DutyCycle {
    pub on_ms: u64,
    pub off_ms: u64,
}

impl DutyCycle {
    /// A link with no off window. The 1 s period is the granularity at which
    /// the pacer releases budget, so a continuous link still spends its bytes
    /// over time rather than all at once.
    pub const CONTINUOUS: DutyCycle = DutyCycle {
        on_ms: 1000,
        off_ms: 0,
    };

    /// A duty cycle, refusing a zero on-time because nothing could ever send.
    pub fn new(on_ms: u64, off_ms: u64) -> Result<Self, CourierError> {
        if on_ms == 0 {
            return Err(CourierError::InvalidDutyCycle);
        }
        Ok(Self { on_ms, off_ms })
    }

    /// A percentage on-time, for the labels a radio datasheet uses. On-time
    /// of 1000 ms and off-time of 99_000 ms is `1.0`.
    pub fn percent(self) -> f64 {
        (self.on_ms as f64 / self.period_ms() as f64) * 100.0
    }

    pub fn period_ms(self) -> u64 {
        self.on_ms.saturating_add(self.off_ms).max(1)
    }
}

impl Default for DutyCycle {
    fn default() -> Self {
        Self::CONTINUOUS
    }
}

/// Turns an average byte budget and a duty cycle into send instants.
///
/// The budget is the average the caller may spend over a whole period, so a
/// 1% duty cycle buys a burst equal to the whole period's budget during the
/// on window. `schedule` reserves bytes against the current window and returns
/// the earliest millisecond at which the fragment may go out. It never sleeps
/// and never sends; the caller runs the clock.
#[derive(Debug, Clone)]
pub struct CourierPacer {
    budget_bytes_per_second: u64,
    duty: DutyCycle,
    window_index: u64,
    remaining: u64,
}

impl CourierPacer {
    pub fn new(budget_bytes_per_second: u64, duty: DutyCycle) -> Result<Self, CourierError> {
        if budget_bytes_per_second == 0 {
            return Err(CourierError::ZeroBudget);
        }
        let window_bytes = (budget_bytes_per_second * duty.period_ms() / 1000).max(1);
        Ok(Self {
            budget_bytes_per_second,
            duty,
            window_index: 0,
            remaining: window_bytes,
        })
    }

    pub fn budget_bytes_per_second(&self) -> u64 {
        self.budget_bytes_per_second
    }

    pub fn duty(&self) -> DutyCycle {
        self.duty
    }

    /// Bytes the pacer will release in one full period. Never zero.
    pub fn window_bytes(&self) -> u64 {
        (self.budget_bytes_per_second * self.duty.period_ms() / 1000).max(1)
    }

    /// The instantaneous rate during the on window, in bytes per second.
    pub fn link_bytes_per_second(&self) -> u64 {
        (self.budget_bytes_per_second * self.duty.period_ms() / self.duty.on_ms).max(1)
    }

    /// The first instant at or after `now_ms` at which `bytes` may be sent,
    /// reserving them against that window.
    pub fn schedule(&mut self, now_ms: u64, bytes: usize) -> Result<u64, CourierError> {
        self.schedule_at_or_after(now_ms, bytes)
    }

    /// The first instant in the window after the one `now_ms` falls in.
    pub fn schedule_next_window(&mut self, now_ms: u64, bytes: usize) -> Result<u64, CourierError> {
        let period = self.duty.period_ms();
        let next = (now_ms / period + 1) * period;
        self.schedule_at_or_after(next, bytes)
    }

    fn schedule_at_or_after(
        &mut self,
        earliest_ms: u64,
        bytes: usize,
    ) -> Result<u64, CourierError> {
        let bytes = bytes as u64;
        let window_bytes = self.window_bytes();
        if bytes > window_bytes {
            return Err(CourierError::FragmentTooLargeForWindow {
                bytes: bytes as usize,
                window: window_bytes,
            });
        }
        let period = self.duty.period_ms();
        let mut window = earliest_ms / period;
        if window < self.window_index {
            // Time cannot run backwards: a caller that asks again from an
            // earlier instant still gets space in the window already open.
            window = self.window_index;
        } else if window > self.window_index {
            self.window_index = window;
            self.remaining = window_bytes;
        }

        let window_start = window * period;
        if earliest_ms >= window_start + self.duty.on_ms {
            window += 1;
            self.window_index = window;
            self.remaining = window_bytes;
        }
        if bytes > self.remaining {
            window += 1;
            self.window_index = window;
            self.remaining = window_bytes;
        }
        self.remaining -= bytes;
        Ok(window * period)
    }
}

/// Errors a courier operation refuses with. Each names the specific failure
/// so a caller can report an expired transfer instead of guessing.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum CourierError {
    #[error("bundle is {0} bytes, above the cap")]
    BundleTooLarge(usize),

    #[error("payload is {0} bytes, above the cap")]
    PayloadTooLarge(usize),

    #[error("bundle carries {0} payloads, above the cap")]
    TooManyPayloads(usize),

    #[error("fragment size {0} is outside 1..=MAX_FRAGMENT_BYTES")]
    InvalidFragmentSize(usize),

    #[error("bundle would need {0} fragments, above the cap")]
    TooManyFragments(usize),

    #[error("malformed courier data: {0}")]
    Malformed(String),

    #[error("fragment {index} checksum is {actual:#010x}, expected {expected:#010x}")]
    ChecksumMismatch {
        index: u32,
        expected: u32,
        actual: u32,
    },

    #[error("fragment declares {actual} fragments, expected {expected}")]
    CountMismatch { expected: u32, actual: u32 },

    #[error("fragment index {index} is outside a set of {count}")]
    IndexOutOfRange { index: u32, count: u32 },

    #[error("fragment {index} conflicts with the bytes already held")]
    FragmentConflict { index: u32 },

    #[error("bundle set is incomplete: {received} of {expected} fragments")]
    Incomplete { received: usize, expected: u32 },

    #[error("fragment belongs to bundle {actual}, expected {expected}")]
    UnexpectedBundle {
        expected: BundleId,
        actual: BundleId,
    },

    #[error("receiver already holds {0} half-assembled bundles")]
    TooManyBundles(usize),

    #[error("fragment of {bytes} bytes does not fit a {window}-byte window")]
    FragmentTooLargeForWindow { bytes: usize, window: u64 },

    #[error("pacer budget is zero")]
    ZeroBudget,

    #[error("duty cycle has a zero on-time")]
    InvalidDutyCycle,
}

/// CRC-32 (IEEE 802.3), the same polynomial zlib uses. Small and dependency
/// free; the point is to refuse a corrupt fragment, not to authenticate it.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_bundle(id: u8, deadline_ms: u64) -> CourierBundle {
        CourierBundle::new(
            BundleId::splat(id),
            deadline_ms,
            vec![
                CourierPayload::new(PayloadId(1), b"first payload".to_vec()).expect("payload"),
                CourierPayload::new(PayloadId(2), vec![0xA5; 700]).expect("payload"),
            ],
        )
        .expect("bundle")
    }

    #[test]
    fn multi_payload_bundle_reassembles_byte_identically() {
        let bundle = sample_bundle(0x11, 60_000);
        let fragments = bundle.fragment(64).expect("fragment");
        assert!(fragments.len() > 2, "the sample spans several fragments");

        let mut reassembler = CourierReassembler::new(bundle.id);
        for fragment in fragments.iter().rev() {
            reassembler.accept(fragment.clone()).expect("accept");
        }
        assert!(reassembler.is_complete());
        let assembled = reassembler.assemble().expect("assemble");
        assert_eq!(assembled, bundle);
        assert_eq!(
            assembled.encode().expect("encode"),
            bundle.encode().expect("encode")
        );
    }

    #[test]
    fn duplicates_and_out_of_order_fragments_are_accepted() {
        let bundle = sample_bundle(0x22, 60_000);
        let fragments = bundle.fragment(96).expect("fragment");
        let mut reassembler = CourierReassembler::new(bundle.id);

        // Last fragment first, duplicated, then the middle and the rest.
        assert_eq!(
            reassembler
                .accept(fragments.last().expect("fragment").clone())
                .expect("accept"),
            AcceptOutcome::Buffered
        );
        assert_eq!(
            reassembler
                .accept(fragments.last().expect("fragment").clone())
                .expect("accept"),
            AcceptOutcome::Duplicate
        );
        for fragment in fragments.iter().take(fragments.len() - 1) {
            reassembler.accept(fragment.clone()).expect("accept");
        }
        assert!(reassembler.is_complete());
        assert_eq!(reassembler.assemble().expect("assemble"), bundle);
    }

    #[test]
    fn incomplete_sets_are_refused_by_name() {
        let bundle = sample_bundle(0x33, 60_000);
        let fragments = bundle.fragment(64).expect("fragment");
        let mut reassembler = CourierReassembler::new(bundle.id);
        reassembler
            .accept(fragments[0].clone())
            .expect("first fragment");
        assert_eq!(
            reassembler.assemble(),
            Err(CourierError::Incomplete {
                received: 1,
                expected: fragments.len() as u32,
            })
        );
    }

    #[test]
    fn a_corrupt_fragment_is_a_checksum_mismatch() {
        let bundle = sample_bundle(0x44, 60_000);
        let mut fragment = bundle.fragment(64).expect("fragment").remove(0);
        let expected = fragment.checksum;
        fragment.bytes[0] ^= 0xFF;
        let actual = crc32(&fragment.bytes);

        let mut reassembler = CourierReassembler::new(bundle.id);
        assert_eq!(
            reassembler.accept(fragment),
            Err(CourierError::ChecksumMismatch {
                index: 0,
                expected,
                actual,
            })
        );
    }

    #[test]
    fn a_different_fragment_count_is_a_count_mismatch() {
        let id = BundleId::splat(0x55);
        let mut reassembler = CourierReassembler::new(id);
        reassembler
            .accept(CourierFragment::new(id, 0, 2, vec![1, 2, 3]))
            .expect("first fragment");
        assert_eq!(
            reassembler.accept(CourierFragment::new(id, 1, 3, vec![4, 5, 6])),
            Err(CourierError::CountMismatch {
                expected: 2,
                actual: 3,
            })
        );
    }

    #[test]
    fn conflicting_fragment_bytes_are_refused() {
        let id = BundleId::splat(0x66);
        let mut reassembler = CourierReassembler::new(id);
        reassembler
            .accept(CourierFragment::new(id, 0, 2, vec![1, 2, 3]))
            .expect("first fragment");
        assert_eq!(
            reassembler.accept(CourierFragment::new(id, 0, 2, vec![9, 9, 9])),
            Err(CourierError::FragmentConflict { index: 0 })
        );
    }

    #[test]
    fn an_index_past_the_declared_count_is_out_of_range() {
        let id = BundleId::splat(0x77);
        let mut reassembler = CourierReassembler::new(id);
        assert_eq!(
            reassembler.accept(CourierFragment::new(id, 2, 2, vec![1, 2, 3])),
            Err(CourierError::IndexOutOfRange { index: 2, count: 2 })
        );
    }

    #[test]
    fn a_fragment_pushing_the_set_over_the_bundle_cap_is_refused() {
        let id = BundleId::splat(0x88);
        let mut reassembler = CourierReassembler::new(id);
        let oversized = vec![0u8; MAX_BUNDLE_BYTES + 1];
        assert_eq!(
            reassembler.accept(CourierFragment::new(id, 0, 1, oversized)),
            Err(CourierError::BundleTooLarge(MAX_BUNDLE_BYTES + 1))
        );
    }

    #[test]
    fn acknowledging_a_bundle_takes_it_out_of_the_outbox() {
        let bundle = sample_bundle(0x99, 60_000);
        let id = bundle.id;
        let mut outbox = CourierOutbox::new();
        let count = outbox.stage(bundle, 64).expect("stage");
        assert!(count > 1);
        assert_eq!(outbox.pending(), 1);

        assert!(outbox.acknowledge(id));
        assert_eq!(outbox.pending(), 0);
        assert!(outbox.is_acknowledged(id));
        assert!(!outbox.acknowledge(id), "a second acknowledge is a no-op");
        assert!(
            outbox.retry(id, 0).is_none(),
            "an acknowledged bundle never retries"
        );
    }

    #[test]
    fn a_retry_after_the_deadline_is_refused() {
        let bundle = sample_bundle(0xAA, 1_000);
        let id = bundle.id;
        let mut outbox = CourierOutbox::new();
        outbox.stage(bundle, 64).expect("stage");

        assert!(outbox.retry(id, 999).is_some(), "before the deadline");
        assert!(
            outbox.retry(id, 1_000).is_none(),
            "the deadline closes the bundle"
        );
        assert_eq!(
            outbox.pending(),
            1,
            "the deadline does not silently drop it"
        );
    }

    #[test]
    fn expiry_reports_the_bundle_id_deadline_and_retry_count() {
        let bundle = sample_bundle(0xBB, 5_000);
        let id = bundle.id;
        let mut outbox = CourierOutbox::new();
        outbox.stage(bundle, 64).expect("stage");
        assert!(outbox.retry(id, 100).is_some());
        assert!(outbox.retry(id, 200).is_some());

        assert_eq!(
            outbox.expire(5_000),
            vec![ExpiredBundle {
                bundle_id: id,
                deadline_ms: 5_000,
                retries: 2,
            }]
        );
        assert_eq!(outbox.pending(), 0);
        assert!(outbox.expire(5_000).is_empty());
    }

    #[test]
    fn a_duty_cycle_schedules_into_an_on_window() {
        let duty = DutyCycle::new(1_000, 9_000).expect("duty");
        let mut pacer = CourierPacer::new(1_000, duty).expect("pacer");
        assert_eq!(pacer.window_bytes(), 10_000);

        // 1500 ms is in the off window of period 0; the next send is at the
        // start of the next on window.
        let next = pacer.schedule(1_500, 100).expect("schedule");
        assert_eq!(next, 10_000);
        assert!(next % duty.period_ms() < duty.on_ms);
        assert_eq!(next % duty.period_ms(), 0);
    }

    #[test]
    fn a_fragment_larger_than_the_window_budget_is_refused() {
        let mut pacer = CourierPacer::new(100, DutyCycle::CONTINUOUS).expect("pacer");
        assert_eq!(pacer.window_bytes(), 100);
        assert_eq!(pacer.schedule(0, 100).expect("fits"), 0);
        assert_eq!(
            pacer.schedule(0, 101),
            Err(CourierError::FragmentTooLargeForWindow {
                bytes: 101,
                window: 100,
            })
        );
    }
}
