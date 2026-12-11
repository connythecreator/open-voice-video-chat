//! Bandwidth profiles for the low-bandwidth transport tiers.
//!
//! These are the nominal figures from the roadmap, in one table so a caller
//! compares a link against the same numbers everywhere. A profile says what
//! the wire will cost, not what the caller should choose: `voice-minimal` and
//! `text-courier` are marked as caller decisions and this module never picks
//! a codec, never decides that a link is good enough for a call, and never
//! claims that a profile will be intelligible.

use std::time::Duration;

/// The five low-bandwidth profiles. There are exactly these; a new tier is a
/// roadmap change, not a runtime option.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BandwidthProfile {
    /// Opus narrowband 8-12 kbps with DTX, ~9-14 kbps on the wire.
    VoiceStandard,
    /// Opus narrowband ~6 kbps, ~7-8 kbps on the wire.
    VoiceLow,
    /// Codec 2 or MELPe, ~1.3-3.6 kbps on the wire, PTT and robotic.
    VoiceMinimal,
    /// Text where a human is waiting on the reply, ~1-2 kbps.
    TextInteractive,
    /// Text over a delay-tolerant courier link, ~0.25-0.5 kbps.
    TextCourier,
}

/// One row of the profile table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProfileSpec {
    /// The wire name the config and the UI use.
    pub name: &'static str,
    /// Lowest nominal wire bitrate in bits per second.
    pub min_wire_bps: u32,
    /// Highest nominal wire bitrate in bits per second.
    pub max_wire_bps: u32,
    /// Whether the profile needs a continuously available, low-latency link.
    /// A duty-cycled radio satisfies neither half of that.
    pub requires_continuous_link: bool,
    /// Whether choosing this profile is the caller's decision rather than a
    /// default this crate may apply. The envelope and the profiles describe
    /// the cost; they do not decide that robotic voice or a minutes-long text
    /// delay is acceptable to the user.
    pub caller_decides: bool,
}

impl BandwidthProfile {
    /// Every profile, most demanding first.
    pub const ALL: [BandwidthProfile; 5] = [
        BandwidthProfile::VoiceStandard,
        BandwidthProfile::VoiceLow,
        BandwidthProfile::VoiceMinimal,
        BandwidthProfile::TextInteractive,
        BandwidthProfile::TextCourier,
    ];

    pub const fn spec(self) -> ProfileSpec {
        match self {
            BandwidthProfile::VoiceStandard => ProfileSpec {
                name: "voice-standard",
                min_wire_bps: 9_000,
                max_wire_bps: 14_000,
                requires_continuous_link: true,
                caller_decides: false,
            },
            BandwidthProfile::VoiceLow => ProfileSpec {
                name: "voice-low",
                min_wire_bps: 7_000,
                max_wire_bps: 8_000,
                requires_continuous_link: true,
                caller_decides: false,
            },
            BandwidthProfile::VoiceMinimal => ProfileSpec {
                name: "voice-minimal",
                min_wire_bps: 1_300,
                max_wire_bps: 3_600,
                requires_continuous_link: true,
                caller_decides: true,
            },
            BandwidthProfile::TextInteractive => ProfileSpec {
                name: "text-interactive",
                min_wire_bps: 1_000,
                max_wire_bps: 2_000,
                requires_continuous_link: true,
                caller_decides: false,
            },
            BandwidthProfile::TextCourier => ProfileSpec {
                name: "text-courier",
                min_wire_bps: 250,
                max_wire_bps: 500,
                requires_continuous_link: false,
                caller_decides: true,
            },
        }
    }

    pub const fn name(self) -> &'static str {
        self.spec().name
    }

    pub const fn min_wire_bps(self) -> u32 {
        self.spec().min_wire_bps
    }

    pub const fn max_wire_bps(self) -> u32 {
        self.spec().max_wire_bps
    }

    pub const fn requires_continuous_link(self) -> bool {
        self.spec().requires_continuous_link
    }

    pub const fn caller_decides(self) -> bool {
        self.spec().caller_decides
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|profile| profile.name() == name)
    }

    /// The wire byte budget for a duration, as a range because the nominal
    /// bitrate is a range. A caller planning capacity must use `max`.
    pub fn wire_bytes(self, duration: Duration) -> ByteBudget {
        let millis = duration.as_millis().min(u128::from(u64::MAX)) as u64;
        ByteBudget {
            min: bits_to_bytes(self.spec().min_wire_bps, millis),
            max: bits_to_bytes(self.spec().max_wire_bps, millis),
        }
    }

    /// Whether the link can carry the profile at its highest nominal rate.
    /// This is the safe test: a link that only manages the floor leaves no
    /// headroom for framing overhead.
    pub fn fits(self, link_bits_per_second: u32) -> bool {
        link_bits_per_second >= self.spec().max_wire_bps
    }

    /// Whether the link can carry the profile at its lowest nominal rate,
    /// with nothing to spare. A `true` here with a `false` from [`Self::fits`]
    /// means the profile only works with every favourable assumption.
    pub fn fits_at_minimum(self, link_bits_per_second: u32) -> bool {
        link_bits_per_second >= self.spec().min_wire_bps
    }
}

/// The byte range a duration costs at a nominal bitrate range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ByteBudget {
    pub min: u64,
    pub max: u64,
}

fn bits_to_bytes(bits_per_second: u32, duration_ms: u64) -> u64 {
    // bits = bps * ms / 1000, bytes = bits / 8. Integer maths keeps it exact
    // enough for a budget; rounding down never overstates the link.
    (u64::from(bits_per_second) * duration_ms) / 1000 / 8
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_courier_fits_a_250_bps_link_only_at_its_floor() {
        let profile = BandwidthProfile::TextCourier;
        assert_eq!(profile.min_wire_bps(), 250);
        assert_eq!(profile.max_wire_bps(), 500);
        assert!(profile.fits_at_minimum(250));
        assert!(!profile.fits(250));
        assert!(profile.fits(500));
    }

    #[test]
    fn voice_standard_does_not_fit_a_250_bps_link() {
        let profile = BandwidthProfile::VoiceStandard;
        assert!(!profile.fits(250));
        assert!(!profile.fits_at_minimum(250));
        assert!(profile.requires_continuous_link());
    }

    #[test]
    fn sixty_second_budgets_match_the_documented_ranges() {
        let minute = Duration::from_secs(60);
        let cases = [
            (BandwidthProfile::VoiceStandard, 67_500, 105_000),
            (BandwidthProfile::VoiceLow, 52_500, 60_000),
            (BandwidthProfile::VoiceMinimal, 9_750, 27_000),
            (BandwidthProfile::TextInteractive, 7_500, 15_000),
            (BandwidthProfile::TextCourier, 1_875, 3_750),
        ];
        for (profile, min, max) in cases {
            assert_eq!(
                profile.wire_bytes(minute),
                ByteBudget { min, max },
                "{} budget",
                profile.name()
            );
        }
    }
}
