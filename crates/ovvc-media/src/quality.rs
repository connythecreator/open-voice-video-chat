//! Sequence-window reception quality for one voice call.
//!
//! A voice receiver measures loss from the media sequence it actually sees.
//! The window is a fixed span of sequence numbers, so it needs no arrival
//! clock and behaves the same on every transport.

use std::collections::{BTreeMap, BTreeSet};

use ovvc_core::AuthorId;
use serde::{Deserialize, Serialize};

use crate::jitter::extend_sequence;

/// Sequence numbers in one quality window, about two seconds at 20 ms frames.
pub const QUALITY_WINDOW_SEQUENCES: u32 = 100;
/// Safety cap on retained sequence numbers, above the window span.
pub const MAX_QUALITY_SEQUENCES: usize = 512;

/// What one receiver saw from one sender over the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct PeerQuality {
    pub sender: AuthorId,
    pub loss_permille: u16,
    pub received: u32,
    pub expected: u32,
}

/// A quality sample together with the member that measured it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerQualityReport {
    pub reporter: AuthorId,
    pub quality: PeerQuality,
}

/// Received sequences for one sender, trimmed to a sliding window.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReceiveQuality {
    received: BTreeSet<u32>,
    highest: Option<u32>,
}

impl ReceiveQuality {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record one packet's sequence number.
    pub fn observe(&mut self, seq: u16) {
        let extended = match self.highest {
            Some(highest) => extend_sequence(highest, seq),
            None => u32::from(seq),
        };
        let Some(highest) = self.highest else {
            self.highest = Some(extended);
            self.received.insert(extended);
            return;
        };

        if extended > highest && extended - highest > QUALITY_WINDOW_SEQUENCES {
            self.received.clear();
            self.received.insert(extended);
            self.highest = Some(extended);
            return;
        }

        self.received.insert(extended);
        if extended > highest {
            self.highest = Some(extended);
        }
        self.trim();
    }

    /// The window's sample for `sender`, or `None` when nothing was received.
    pub fn sample(&self, sender: AuthorId) -> Option<PeerQuality> {
        let lowest = *self.received.first()?;
        let highest = self.highest?;
        let expected = highest - lowest + 1;
        let received = self.received.len() as u32;
        let loss_permille = (expected - received).saturating_mul(1000) / expected;
        Some(PeerQuality {
            sender,
            loss_permille: loss_permille as u16,
            received,
            expected,
        })
    }

    pub fn reset(&mut self) {
        self.received.clear();
        self.highest = None;
    }

    fn trim(&mut self) {
        let Some(highest) = self.highest else {
            return;
        };
        let low = highest.saturating_sub(QUALITY_WINDOW_SEQUENCES - 1);
        self.received.retain(|seq| *seq >= low);
        while self.received.len() > MAX_QUALITY_SEQUENCES {
            self.received.pop_first();
        }
    }
}

/// One [`ReceiveQuality`] per sender in a call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReceiveQualitySet {
    peers: BTreeMap<AuthorId, ReceiveQuality>,
}

impl ReceiveQualitySet {
    pub fn observe(&mut self, sender: AuthorId, seq: u16) {
        self.peers.entry(sender).or_default().observe(seq);
    }

    pub fn reports(&self) -> Vec<PeerQuality> {
        self.peers
            .iter()
            .filter_map(|(sender, quality)| quality.sample(*sender))
            .collect()
    }

    pub fn remove(&mut self, sender: AuthorId) {
        self.peers.remove(&sender);
    }

    pub fn reset(&mut self) {
        self.peers.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovvc_core::AuthorId;

    #[test]
    fn in_order_packets_report_no_loss() {
        let mut q = ReceiveQuality::new();
        for seq in 0..10 {
            q.observe(seq);
        }
        let sample = q.sample(AuthorId([1; 32])).expect("sample");
        assert_eq!(sample.received, 10);
        assert_eq!(sample.expected, 10);
        assert_eq!(sample.loss_permille, 0);
    }

    #[test]
    fn a_gap_is_loss() {
        let mut q = ReceiveQuality::new();
        for seq in [0, 1, 3, 4] {
            q.observe(seq);
        }
        let sample = q.sample(AuthorId([1; 32])).expect("sample");
        assert_eq!(sample.expected, 5);
        assert_eq!(sample.received, 4);
        assert_eq!(sample.loss_permille, 200);
    }

    #[test]
    fn reordering_is_not_loss() {
        let mut q = ReceiveQuality::new();
        for seq in [0, 2, 1, 3] {
            q.observe(seq);
        }
        assert_eq!(q.sample(AuthorId([1; 32])).unwrap().loss_permille, 0);
    }

    #[test]
    fn a_sequence_wrap_is_not_loss() {
        let mut q = ReceiveQuality::new();
        for seq in [65_534, 65_535, 0, 1] {
            q.observe(seq);
        }
        assert_eq!(q.sample(AuthorId([1; 32])).unwrap().loss_permille, 0);
    }

    #[test]
    fn a_late_packet_below_the_window_is_ignored() {
        let mut q = ReceiveQuality::new();
        for seq in 0..200 {
            q.observe(seq);
        }
        q.observe(0);
        let sample = q.sample(AuthorId([1; 32])).unwrap();
        assert_eq!(sample.expected, QUALITY_WINDOW_SEQUENCES);
        assert_eq!(sample.received, QUALITY_WINDOW_SEQUENCES);
        assert_eq!(sample.loss_permille, 0);
    }

    #[test]
    fn a_silence_longer_than_the_window_starts_fresh() {
        let mut q = ReceiveQuality::new();
        q.observe(0);
        q.observe(500);
        let sample = q.sample(AuthorId([1; 32])).unwrap();
        assert_eq!(sample.expected, 1);
        assert_eq!(sample.loss_permille, 0);
    }

    #[test]
    fn an_empty_window_has_no_sample() {
        let q = ReceiveQuality::new();
        assert!(q.sample(AuthorId([1; 32])).is_none());
    }

    #[test]
    fn the_set_reports_only_senders_it_has_seen() {
        let mut set = ReceiveQualitySet::default();
        set.observe(AuthorId([1; 32]), 0);
        set.observe(AuthorId([1; 32]), 1);
        set.observe(AuthorId([2; 32]), 7);
        let reports = set.reports();
        assert_eq!(reports.len(), 2);
        assert!(
            reports
                .iter()
                .any(|r| r.sender == AuthorId([1; 32]) && r.expected == 2)
        );
        assert!(
            reports
                .iter()
                .any(|r| r.sender == AuthorId([2; 32]) && r.expected == 1)
        );
        set.remove(AuthorId([1; 32]));
        assert_eq!(set.reports().len(), 1);
    }
}
