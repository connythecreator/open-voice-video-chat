//! Voice profiles and profile-set codec negotiation.
//!
//! A voice channel does not pick a codec centrally. Every member advertises
//! the profiles it can encode and decode, the sets are intersected, and the
//! highest-quality profile left in the intersection wins. That keeps the
//! decision deterministic and transport-free: each peer can recompute the same
//! answer from the same roster.

use serde::{Deserialize, Serialize};

use crate::error::{MediaError, Result};

/// Frame durations the voice codec and the RTC transport accept, in
/// milliseconds.
pub const SUPPORTED_FRAME_MS: [u16; 3] = [10, 20, 40];

/// A quality tier of the voice codec. The ordering is by quality, so
/// `Minimal < Low < Standard`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default,
)]
pub enum VoiceProfile {
    Minimal,
    Low,
    #[default]
    Standard,
}

impl VoiceProfile {
    /// Every profile, best first.
    pub const ALL: [VoiceProfile; 3] = [
        VoiceProfile::Standard,
        VoiceProfile::Low,
        VoiceProfile::Minimal,
    ];

    /// The profile's wire name.
    pub const fn name(self) -> &'static str {
        match self {
            VoiceProfile::Standard => "voice-standard",
            VoiceProfile::Low => "voice-low",
            VoiceProfile::Minimal => "voice-minimal",
        }
    }

    /// The codec family this profile uses.
    pub const fn codec(self) -> &'static str {
        match self {
            VoiceProfile::Standard | VoiceProfile::Low => "opus",
            VoiceProfile::Minimal => "codec2",
        }
    }

    pub const fn bitrate_kbps(self) -> u16 {
        match self {
            VoiceProfile::Standard => 10,
            VoiceProfile::Low => 6,
            VoiceProfile::Minimal => 2,
        }
    }

    pub const fn frame_ms(self) -> u16 {
        match self {
            VoiceProfile::Standard | VoiceProfile::Low => 20,
            VoiceProfile::Minimal => 40,
        }
    }

    pub const fn sample_rate(self) -> u32 {
        match self {
            VoiceProfile::Standard => 48_000,
            VoiceProfile::Low | VoiceProfile::Minimal => 8_000,
        }
    }

    /// Minimal exists for links too weak for continuous audio, so it is
    /// push-to-talk only.
    pub const fn ptt_only(self) -> bool {
        matches!(self, VoiceProfile::Minimal)
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "voice-standard" => Some(VoiceProfile::Standard),
            "voice-low" => Some(VoiceProfile::Low),
            "voice-minimal" => Some(VoiceProfile::Minimal),
            _ => None,
        }
    }

    /// The profile's bit in [`ProfileSet`].
    pub const fn bit(self) -> u8 {
        match self {
            VoiceProfile::Minimal => 1,
            VoiceProfile::Low => 2,
            VoiceProfile::Standard => 4,
        }
    }
}

/// A set of supported [`VoiceProfile`]s, encoded as a bit field so it can be
/// carried in a control frame without allocating.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct ProfileSet(pub u8);

impl ProfileSet {
    pub const NONE: ProfileSet = ProfileSet(0);
    pub const STANDARD: ProfileSet = ProfileSet(VoiceProfile::Standard.bit());
    /// The Opus tiers this build can encode.
    pub const OPUS: ProfileSet = ProfileSet(VoiceProfile::Standard.bit() | VoiceProfile::Low.bit());
    pub const ALL: ProfileSet = ProfileSet(
        VoiceProfile::Minimal.bit() | VoiceProfile::Low.bit() | VoiceProfile::Standard.bit(),
    );

    pub const fn contains(self, profile: VoiceProfile) -> bool {
        self.0 & profile.bit() != 0
    }

    pub fn insert(&mut self, profile: VoiceProfile) {
        self.0 |= profile.bit();
    }

    pub const fn union(self, other: Self) -> Self {
        ProfileSet(self.0 | other.0)
    }

    pub const fn intersection(self, other: Self) -> Self {
        ProfileSet(self.0 & other.0)
    }

    /// The highest-quality profile contained in the set.
    pub fn preferred(self) -> Option<VoiceProfile> {
        VoiceProfile::ALL
            .into_iter()
            .find(|profile| self.contains(*profile))
    }

    /// Every profile at or below `ceiling`, so a ceiling caps without
    /// removing the lower tiers.
    pub fn at_or_below(ceiling: VoiceProfile) -> Self {
        let bits = VoiceProfile::ALL
            .into_iter()
            .filter(|profile| *profile <= ceiling)
            .fold(0, |bits, profile| bits | profile.bit());
        ProfileSet(bits)
    }

    /// Iterate the contained profiles, best first.
    pub fn profiles(self) -> impl Iterator<Item = VoiceProfile> {
        VoiceProfile::ALL
            .into_iter()
            .filter(move |profile| self.contains(*profile))
    }
}

impl From<VoiceProfile> for ProfileSet {
    fn from(profile: VoiceProfile) -> Self {
        ProfileSet(profile.bit())
    }
}

/// The local media caps a call must not exceed.
///
/// A call intersects every member's advertised profiles and then applies this
/// ceiling, so a Standard-capable member is still held to Low when the local
/// profile says so. Video and screen sharing are refused rather than silently
/// dropped, because a member asking for a camera needs to know it will not
/// start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaLimits {
    /// The best voice profile this call may negotiate.
    pub ceiling: VoiceProfile,
    /// Whether a member may start video.
    pub allow_video: bool,
    /// Whether a member may share a screen.
    pub allow_screen_share: bool,
}

impl Default for MediaLimits {
    fn default() -> Self {
        Self {
            ceiling: VoiceProfile::Standard,
            allow_video: true,
            allow_screen_share: true,
        }
    }
}

impl MediaLimits {
    /// The low-bandwidth cap: narrowband Opus only and no camera or screen.
    ///
    /// Push-to-talk stays available; this does not force the PTT-only
    /// `voice-minimal` tier.
    pub const fn low_bandwidth() -> Self {
        Self {
            ceiling: VoiceProfile::Low,
            allow_video: false,
            allow_screen_share: false,
        }
    }

    /// The profile set this ceiling admits.
    pub fn profile_set(self) -> ProfileSet {
        ProfileSet::at_or_below(self.ceiling)
    }

    /// Apply this ceiling to an already-intersected member set.
    pub fn cap(self, common: ProfileSet) -> ProfileSet {
        common.intersection(self.profile_set())
    }
}

/// The codec decision a call converges on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NegotiatedCodec {
    pub profile: VoiceProfile,
    pub audio: String,
    pub bitrate_kbps: u16,
    pub frame_ms: u16,
    pub sample_rate: u32,
    pub ptt_only: bool,
    pub video: Option<String>,
}

/// Intersect every member's profile set and pick the highest-quality common
/// profile.
///
/// An empty iterator means there are no members to negotiate for; that is
/// reported as [`MediaError::NoCommonCodec`] rather than inventing a profile.
/// Video is negotiated as a single yes/no capability: when any member asks for
/// it, the call uses VP8.
pub fn negotiate(
    profiles: impl IntoIterator<Item = ProfileSet>,
    video: bool,
) -> Result<NegotiatedCodec> {
    negotiate_with_limits(profiles, video, MediaLimits::default())
}

/// Intersect every member's profile set, apply the local [`MediaLimits`]
/// ceiling, then pick the highest-quality profile left.
///
/// The cap is applied after the intersection so a Standard-only member is
/// still usable at Low; it is not an error that a member advertises more than
/// the local link can carry. Video is offered only when a member asked for it
/// *and* the limits allow it.
pub fn negotiate_with_limits(
    profiles: impl IntoIterator<Item = ProfileSet>,
    video: bool,
    limits: MediaLimits,
) -> Result<NegotiatedCodec> {
    let mut common: Option<ProfileSet> = None;
    for set in profiles {
        common = Some(match common {
            Some(current) => current.intersection(set),
            None => set,
        });
    }

    let profile = common
        .map(|set| limits.cap(set))
        .and_then(ProfileSet::preferred)
        .ok_or(MediaError::NoCommonCodec)?;

    Ok(NegotiatedCodec {
        profile,
        audio: profile.codec().to_string(),
        bitrate_kbps: profile.bitrate_kbps(),
        frame_ms: profile.frame_ms(),
        sample_rate: profile.sample_rate(),
        ptt_only: profile.ptt_only(),
        video: if video && limits.allow_video {
            Some("vp8".to_string())
        } else {
            None
        },
    })
}

/// Intersect every member's profile set, or `NONE` when there are no members.
pub fn common_profiles(profiles: impl IntoIterator<Item = ProfileSet>) -> ProfileSet {
    let mut profiles = profiles.into_iter();
    let Some(first) = profiles.next() else {
        return ProfileSet::NONE;
    };
    profiles.fold(first, |common, profiles| common.intersection(profiles))
}

/// Read the profile a received Opus packet was encoded at.
///
/// The TOC configuration names the audio bandwidth. Narrowband maps to
/// [`VoiceProfile::Low`]. Every wider mode maps to [`VoiceProfile::Standard`],
/// because the standard tier lets the encoder choose its own mode and it is
/// not forced to fullband.
pub fn profile_from_toc(toc: u8) -> VoiceProfile {
    match toc >> 3 {
        0..=3 | 16..=19 => VoiceProfile::Low,
        _ => VoiceProfile::Standard,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_prefers_standard() {
        assert_eq!(ProfileSet::ALL.preferred(), Some(VoiceProfile::Standard));
        assert_eq!(ProfileSet::NONE.preferred(), None);
    }

    #[test]
    fn intersection_narrows_to_lowest_common_quality() {
        let a = ProfileSet::from(VoiceProfile::Low).union(ProfileSet::from(VoiceProfile::Minimal));
        let b = ProfileSet::from(VoiceProfile::Minimal);
        let common = a.intersection(b);
        assert_eq!(common, ProfileSet::from(VoiceProfile::Minimal));
        assert_eq!(common.preferred(), Some(VoiceProfile::Minimal));
    }

    #[test]
    fn profile_bits_survive_a_round_trip() {
        let mut set = ProfileSet::NONE;
        set.insert(VoiceProfile::Low);
        set.insert(VoiceProfile::Standard);
        assert!(set.contains(VoiceProfile::Low));
        assert!(set.contains(VoiceProfile::Standard));
        assert!(!set.contains(VoiceProfile::Minimal));
        assert_eq!(
            set,
            ProfileSet(VoiceProfile::Low.bit() | VoiceProfile::Standard.bit())
        );
        assert_eq!(
            set.profiles().collect::<Vec<_>>(),
            vec![VoiceProfile::Standard, VoiceProfile::Low]
        );
    }

    #[test]
    fn every_profile_uses_a_supported_frame_size() {
        for profile in VoiceProfile::ALL {
            assert!(
                SUPPORTED_FRAME_MS.contains(&profile.frame_ms()),
                "{} ms profile frame is not in {SUPPORTED_FRAME_MS:?}",
                profile.frame_ms()
            );
        }
    }

    #[test]
    fn names_and_attributes_match_the_contract() {
        assert_eq!(VoiceProfile::Standard.name(), "voice-standard");
        assert_eq!(VoiceProfile::Low.name(), "voice-low");
        assert_eq!(VoiceProfile::Minimal.name(), "voice-minimal");
        assert_eq!(VoiceProfile::Standard.codec(), "opus");
        assert_eq!(VoiceProfile::Low.codec(), "opus");
        assert_eq!(VoiceProfile::Minimal.codec(), "codec2");
        assert_eq!(VoiceProfile::Standard.bitrate_kbps(), 10);
        assert_eq!(VoiceProfile::Low.bitrate_kbps(), 6);
        assert_eq!(VoiceProfile::Minimal.bitrate_kbps(), 2);
        assert_eq!(VoiceProfile::Standard.frame_ms(), 20);
        assert_eq!(VoiceProfile::Low.frame_ms(), 20);
        assert_eq!(VoiceProfile::Minimal.frame_ms(), 40);
        assert_eq!(VoiceProfile::Standard.sample_rate(), 48_000);
        assert_eq!(VoiceProfile::Minimal.sample_rate(), 8_000);
        assert!(VoiceProfile::Minimal.ptt_only());
        assert!(!VoiceProfile::Low.ptt_only());
        assert!(!VoiceProfile::Standard.ptt_only());
        assert_eq!(
            VoiceProfile::from_name("voice-low"),
            Some(VoiceProfile::Low)
        );
        assert_eq!(VoiceProfile::from_name("nope"), None);
    }

    #[test]
    fn negotiation_returns_the_common_profile() {
        let codec = negotiate(
            [ProfileSet::ALL, ProfileSet::from(VoiceProfile::Low)],
            false,
        )
        .expect("low is common");
        assert_eq!(codec.profile, VoiceProfile::Low);
        assert_eq!(codec.audio, "opus");
        assert_eq!(codec.video, None);
    }

    #[test]
    fn negotiation_reports_no_common_codec_for_disjoint_sets() {
        let result = negotiate(
            [
                ProfileSet::STANDARD,
                ProfileSet::from(VoiceProfile::Minimal),
            ],
            false,
        );
        assert!(matches!(result, Err(MediaError::NoCommonCodec)));
    }

    #[test]
    fn negotiation_reports_no_common_codec_for_no_members() {
        let empty: [ProfileSet; 0] = [];
        assert!(matches!(
            negotiate(empty, false),
            Err(MediaError::NoCommonCodec)
        ));
    }

    #[test]
    fn negotiation_carries_video_when_requested() {
        let codec = negotiate([ProfileSet::ALL], true).expect("standard is available");
        assert_eq!(codec.profile, VoiceProfile::Standard);
        assert_eq!(codec.video.as_deref(), Some("vp8"));
        assert!(!codec.ptt_only);
    }

    #[test]
    fn common_profiles_intersects_every_member() {
        let common = common_profiles([ProfileSet::ALL, ProfileSet::from(VoiceProfile::Low)]);
        assert_eq!(common, ProfileSet::from(VoiceProfile::Low));
        assert_eq!(
            common_profiles([ProfileSet::STANDARD, ProfileSet::from(VoiceProfile::Low)]),
            ProfileSet::NONE
        );
    }

    #[test]
    fn opus_toc_names_the_bandwidth() {
        assert_eq!(profile_from_toc(0x00), VoiceProfile::Low);
        assert_eq!(profile_from_toc(0x78), VoiceProfile::Standard);
        assert_eq!(profile_from_toc(0xE0), VoiceProfile::Standard);
        assert_eq!(profile_from_toc(0x40), VoiceProfile::Standard);
    }
}
