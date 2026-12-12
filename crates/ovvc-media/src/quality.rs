//! Sequence-window reception quality for one voice call.
//!
//! A voice receiver measures loss from the media sequence it actually sees.
//! The window is a fixed span of sequence numbers, so it needs no arrival
//! clock and behaves the same on every transport.

use std::collections::{BTreeMap, BTreeSet};

use ovvc_core::AuthorId;
use serde::{Deserialize, Serialize};

use crate::codec::{ProfileSet, VoiceProfile};
use crate::error::MediaError;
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

/// Thresholds and hold times for the profile controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfilePolicy {
    /// Loss above this value starts a downgrade.
    pub down_permille: u16,
    /// Loss at or below this value starts an upgrade.
    pub up_permille: u16,
    /// How long the high loss must last before a downgrade.
    pub down_hold_ms: u64,
    /// How long the low loss must last before an upgrade.
    pub up_hold_ms: u64,
    /// Minimum time between two profile changes.
    pub min_dwell_ms: u64,
}

impl Default for ProfilePolicy {
    fn default() -> Self {
        Self {
            down_permille: 50,
            up_permille: 10,
            down_hold_ms: 3_000,
            up_hold_ms: 10_000,
            min_dwell_ms: 5_000,
        }
    }
}

/// Chooses the outgoing profile from the worst report about one sender.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileController {
    effective: ProfileSet,
    policy: ProfilePolicy,
    current: VoiceProfile,
    down_since_ms: Option<u64>,
    up_since_ms: Option<u64>,
    last_change_ms: Option<u64>,
}

impl ProfileController {
    pub fn new(
        allowed: ProfileSet,
        ceiling: VoiceProfile,
        policy: ProfilePolicy,
        _now_ms: u64,
    ) -> crate::Result<Self> {
        let effective = allowed.intersection(ProfileSet::at_or_below(ceiling));
        let current = effective.preferred().ok_or(MediaError::NoCommonCodec)?;
        Ok(Self {
            effective,
            policy,
            current,
            down_since_ms: None,
            up_since_ms: None,
            last_change_ms: None,
        })
    }

    pub fn current(&self) -> VoiceProfile {
        self.current
    }

    pub fn allowed(&self) -> ProfileSet {
        self.effective
    }

    /// Apply a new roster intersection and ceiling, clamping the current tier.
    pub fn set_allowed(
        &mut self,
        allowed: ProfileSet,
        ceiling: VoiceProfile,
        _now_ms: u64,
    ) -> crate::Result<()> {
        let effective = allowed.intersection(ProfileSet::at_or_below(ceiling));
        let current = VoiceProfile::ALL
            .into_iter()
            .find(|profile| *profile <= self.current && effective.contains(*profile))
            .or_else(|| effective.preferred())
            .ok_or(MediaError::NoCommonCodec)?;
        self.effective = effective;
        self.current = current;
        self.down_since_ms = None;
        self.up_since_ms = None;
        self.last_change_ms = None;
        Ok(())
    }

    /// Feed the reports about this sender and return the profile to use.
    pub fn observe(&mut self, reports: &[PeerQuality], now_ms: u64) -> VoiceProfile {
        let Some(worst) = reports.iter().map(|report| report.loss_permille).max() else {
            return self.current;
        };
        let can_change = self
            .last_change_ms
            .is_none_or(|changed| now_ms.saturating_sub(changed) >= self.policy.min_dwell_ms);

        if worst > self.policy.down_permille {
            self.up_since_ms = None;
            let since = *self.down_since_ms.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) >= self.policy.down_hold_ms && can_change {
                if let Some(lower) = self.lower() {
                    self.current = lower;
                    self.last_change_ms = Some(now_ms);
                }
                self.down_since_ms = None;
                self.up_since_ms = None;
            }
        } else if worst <= self.policy.up_permille {
            self.down_since_ms = None;
            let since = *self.up_since_ms.get_or_insert(now_ms);
            if now_ms.saturating_sub(since) >= self.policy.up_hold_ms && can_change {
                if let Some(higher) = self.higher() {
                    self.current = higher;
                    self.last_change_ms = Some(now_ms);
                }
                self.up_since_ms = None;
            }
        } else {
            self.down_since_ms = None;
            self.up_since_ms = None;
        }
        self.current
    }

    fn lower(&self) -> Option<VoiceProfile> {
        VoiceProfile::ALL
            .into_iter()
            .skip_while(|profile| *profile != self.current)
            .skip(1)
            .find(|profile| self.effective.contains(*profile))
    }

    fn higher(&self) -> Option<VoiceProfile> {
        VoiceProfile::ALL
            .into_iter()
            .take_while(|profile| *profile != self.current)
            .filter(|profile| self.effective.contains(*profile))
            .last()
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

    fn policy() -> ProfilePolicy {
        ProfilePolicy {
            down_hold_ms: 100,
            up_hold_ms: 200,
            min_dwell_ms: 50,
            ..ProfilePolicy::default()
        }
    }

    fn report(loss_permille: u16) -> PeerQuality {
        PeerQuality {
            sender: AuthorId([1; 32]),
            loss_permille,
            received: 9,
            expected: 10,
        }
    }

    #[test]
    fn starts_at_the_best_allowed_profile() {
        let c = ProfileController::new(
            ProfileSet::ALL,
            VoiceProfile::Standard,
            ProfilePolicy::default(),
            0,
        )
        .unwrap();
        assert_eq!(c.current(), VoiceProfile::Standard);
    }

    #[test]
    fn drops_after_the_down_hold() {
        let mut c =
            ProfileController::new(ProfileSet::ALL, VoiceProfile::Standard, policy(), 0).unwrap();
        assert_eq!(c.observe(&[report(80)], 50), VoiceProfile::Standard);
        assert_eq!(c.observe(&[report(80)], 150), VoiceProfile::Low);
    }

    #[test]
    fn loss_exactly_at_the_down_threshold_does_not_downgrade() {
        let mut c =
            ProfileController::new(ProfileSet::ALL, VoiceProfile::Standard, policy(), 0).unwrap();
        assert_eq!(
            c.observe(&[report(ProfilePolicy::default().down_permille)], 0),
            VoiceProfile::Standard
        );
        assert_eq!(
            c.observe(&[report(ProfilePolicy::default().down_permille)], 1_000),
            VoiceProfile::Standard,
            "loss exactly at the threshold is not above it"
        );
    }

    #[test]
    fn loss_above_the_down_threshold_downgrades() {
        let mut c =
            ProfileController::new(ProfileSet::ALL, VoiceProfile::Standard, policy(), 0).unwrap();
        let above = ProfilePolicy::default().down_permille + 1;
        assert_eq!(c.observe(&[report(above)], 0), VoiceProfile::Standard);
        assert_eq!(c.observe(&[report(above)], 1_000), VoiceProfile::Low);
    }

    #[test]
    fn rises_after_the_up_hold() {
        let mut c =
            ProfileController::new(ProfileSet::ALL, VoiceProfile::Standard, policy(), 0).unwrap();
        c.observe(&[report(80)], 50);
        assert_eq!(c.observe(&[report(80)], 150), VoiceProfile::Low);
        assert_eq!(c.observe(&[report(0)], 200), VoiceProfile::Low);
        assert_eq!(c.observe(&[report(0)], 450), VoiceProfile::Standard);
    }

    #[test]
    fn a_low_ceiling_never_rises() {
        let mut c =
            ProfileController::new(ProfileSet::ALL, VoiceProfile::Low, policy(), 0).unwrap();
        assert_eq!(c.current(), VoiceProfile::Low);
        assert_eq!(c.observe(&[report(0)], 10_000), VoiceProfile::Low);
    }

    #[test]
    fn an_empty_report_keeps_the_current_profile() {
        let mut c =
            ProfileController::new(ProfileSet::ALL, VoiceProfile::Standard, policy(), 0).unwrap();
        assert_eq!(c.observe(&[], 10_000), VoiceProfile::Standard);
    }

    #[test]
    fn a_narrower_allowed_set_clamps_down() {
        let mut c =
            ProfileController::new(ProfileSet::ALL, VoiceProfile::Standard, policy(), 0).unwrap();
        c.set_allowed(ProfileSet::from(VoiceProfile::Low), VoiceProfile::Low, 10)
            .unwrap();
        assert_eq!(c.current(), VoiceProfile::Low);
    }

    #[test]
    fn an_empty_allowed_set_is_an_error() {
        assert!(
            ProfileController::new(
                ProfileSet::NONE,
                VoiceProfile::Standard,
                ProfilePolicy::default(),
                0
            )
            .is_err()
        );
    }
}
