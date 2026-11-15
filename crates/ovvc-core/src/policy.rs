//! Signed guild and media policy.
//!
//! These are the durable, versioned choices a guild creator makes. Enforcement
//! arrives with Phase 5, but the wire shape is fixed now, so a policy written
//! today still parses after enforcement lands and a client cannot quietly
//! invent an axis that the rest of the federation does not understand.
//!
//! The design rule from `SECURITY.local.md` is carried in
//! [`GuildPolicy::with_client_floor`]: policy is a floor, not a ceiling. A
//! member's own minimum can raise an axis, never lower it, and a downgrade is
//! meant to be visible as read-only or leave rather than silent.

use serde::{Deserialize, Serialize};

use crate::error::{CoreError, Result};

/// The version written into every new policy.
pub const POLICY_VERSION: u16 = 1;

/// The largest threshold or erasure-coding set the format allows. Keeping the
/// caps small bounds the policy frame and the work a peer must do to validate
/// it.
pub const MAX_THRESHOLD_SHARES: u8 = 16;
pub const MAX_PARITY_SHARDS: u8 = 32;

/// A named starting point for a guild.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum GuildProfile {
    #[default]
    Standard,
    Private,
    Paranoid,
    Custom,
}

impl GuildProfile {
    pub const ALL: [Self; 4] = [Self::Standard, Self::Private, Self::Paranoid, Self::Custom];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Private => "private",
            Self::Paranoid => "paranoid",
            Self::Custom => "custom",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|profile| profile.name() == name.trim().to_ascii_lowercase())
    }
}

/// How the guild decides who owns the log and who orders writes.
///
/// `P2PSharded` is the default and the long-term model. `ServerAuthoritative`
/// is a deliberately different trust model for guilds that want a traditional
/// server, and it must be chosen explicitly rather than arrived at by
/// accident.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum GuildTopology {
    #[default]
    P2PSharded,
    P2PSmall,
    ServerAssisted,
    ServerAuthoritative,
}

impl GuildTopology {
    pub const fn name(self) -> &'static str {
        match self {
            Self::P2PSharded => "p2p-sharded",
            Self::P2PSmall => "p2p-small",
            Self::ServerAssisted => "server-assisted",
            Self::ServerAuthoritative => "server-authoritative",
        }
    }

    /// Whether this topology needs an opt-in server to function.
    pub const fn requires_server(self) -> bool {
        matches!(self, Self::ServerAssisted | Self::ServerAuthoritative)
    }

    /// Whether the server is allowed to be the ordering authority. Even here
    /// it must not own identity: signatures remain verifiable by every member.
    pub const fn server_owns_ordering(self) -> bool {
        matches!(self, Self::ServerAuthoritative)
    }
}

/// How peers find a guild.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Discovery {
    #[default]
    InviteOnly,
    PrivateRendezvous,
    PublicDht,
}

impl Discovery {
    const fn strictness(self) -> u8 {
        match self {
            Self::PublicDht => 0,
            Self::PrivateRendezvous => 1,
            Self::InviteOnly => 2,
        }
    }

    pub const fn stricter(self, other: Self) -> Self {
        if other.strictness() > self.strictness() {
            other
        } else {
            self
        }
    }
}

/// The transport floor for the durable plane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum TransportPolicy {
    #[default]
    Direct,
    RelayOnly,
    Tor,
    Mixnet,
}

impl TransportPolicy {
    const fn strictness(self) -> u8 {
        match self {
            Self::Direct => 0,
            Self::RelayOnly => 1,
            Self::Tor => 2,
            Self::Mixnet => 3,
        }
    }

    pub const fn stricter(self, other: Self) -> Self {
        if other.strictness() > self.strictness() {
            other
        } else {
            self
        }
    }

    pub const fn name(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::RelayOnly => "relay-only",
            Self::Tor => "tor",
            Self::Mixnet => "mixnet",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PaddingPolicy {
    #[default]
    Off,
    Buckets,
}

impl PaddingPolicy {
    const fn strictness(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Buckets => 1,
        }
    }

    pub const fn stricter(self, other: Self) -> Self {
        if other.strictness() > self.strictness() {
            other
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum IdentityPolicy {
    #[default]
    Named,
    Pseudonymous,
    AnonymousCredentials,
}

impl IdentityPolicy {
    const fn strictness(self) -> u8 {
        match self {
            Self::Named => 0,
            Self::Pseudonymous => 1,
            Self::AnonymousCredentials => 2,
        }
    }

    pub const fn stricter(self, other: Self) -> Self {
        if other.strictness() > self.strictness() {
            other
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum TimestampPolicy {
    #[default]
    Exact,
    Coarse,
}

impl TimestampPolicy {
    const fn strictness(self) -> u8 {
        match self {
            Self::Exact => 0,
            Self::Coarse => 1,
        }
    }

    pub const fn stricter(self, other: Self) -> Self {
        if other.strictness() > self.strictness() {
            other
        } else {
            self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum KeyCustody {
    #[default]
    SharedEpochKey,
    Threshold { k: u8, n: u8 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum StoragePolicy {
    #[default]
    LocalReplicas,
    ShardedCold {
        k_data: u8,
        m: u8,
        allow_low_trust: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum RetentionPolicy {
    #[default]
    Forever,
    EpochRotate,
    Ttl { secs: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum HardwareKeys {
    #[default]
    Off,
    Preferred,
    Required,
}

impl HardwareKeys {
    const fn strictness(self) -> u8 {
        match self {
            Self::Off => 0,
            Self::Preferred => 1,
            Self::Required => 2,
        }
    }

    pub const fn stricter(self, other: Self) -> Self {
        if other.strictness() > self.strictness() {
            other
        } else {
            self
        }
    }
}

/// Which third-party code a guild accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PluginPolicy {
    /// Only code built into the binary. The safe shipped default.
    #[default]
    BuiltInOnly,
    /// Plugins whose manifest carries an accepted signature.
    SignedAllowlist,
    /// Any plugin, including unsigned local builds. Never for strict guilds.
    Any,
}

impl PluginPolicy {
    const fn strictness(self) -> u8 {
        match self {
            Self::Any => 0,
            Self::SignedAllowlist => 1,
            Self::BuiltInOnly => 2,
        }
    }

    pub const fn stricter(self, other: Self) -> Self {
        if other.strictness() > self.strictness() {
            other
        } else {
            self
        }
    }
}

/// The full durable-plane policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GuildPolicy {
    pub version: u16,
    pub profile: GuildProfile,
    pub topology: GuildTopology,
    pub discovery: Discovery,
    pub transport: TransportPolicy,
    pub padding: PaddingPolicy,
    pub author_identity: IdentityPolicy,
    pub timestamps: TimestampPolicy,
    pub key_custody: KeyCustody,
    pub storage: StoragePolicy,
    pub retention: RetentionPolicy,
    pub hardware_keys: HardwareKeys,
    pub plugins: PluginPolicy,
}

impl Default for GuildPolicy {
    fn default() -> Self {
        Self::standard()
    }
}

impl GuildPolicy {
    /// Fastest, and the only preset that exposes peer IP addresses.
    pub const fn standard() -> Self {
        Self {
            version: POLICY_VERSION,
            profile: GuildProfile::Standard,
            topology: GuildTopology::P2PSharded,
            discovery: Discovery::InviteOnly,
            transport: TransportPolicy::Direct,
            padding: PaddingPolicy::Off,
            author_identity: IdentityPolicy::Named,
            timestamps: TimestampPolicy::Exact,
            key_custody: KeyCustody::SharedEpochKey,
            storage: StoragePolicy::LocalReplicas,
            retention: RetentionPolicy::Forever,
            hardware_keys: HardwareKeys::Preferred,
            plugins: PluginPolicy::BuiltInOnly,
        }
    }

    /// Relayed traffic, no clearnet dialling, encrypted cold shards.
    pub const fn private() -> Self {
        Self {
            version: POLICY_VERSION,
            profile: GuildProfile::Private,
            topology: GuildTopology::P2PSharded,
            discovery: Discovery::InviteOnly,
            transport: TransportPolicy::RelayOnly,
            padding: PaddingPolicy::Buckets,
            author_identity: IdentityPolicy::Named,
            timestamps: TimestampPolicy::Exact,
            key_custody: KeyCustody::SharedEpochKey,
            storage: StoragePolicy::ShardedCold {
                k_data: 3,
                m: 2,
                allow_low_trust: false,
            },
            retention: RetentionPolicy::EpochRotate,
            hardware_keys: HardwareKeys::Preferred,
            plugins: PluginPolicy::SignedAllowlist,
        }
    }

    /// Tor or a mixnet only, threshold custody, no third-party code.
    pub const fn paranoid() -> Self {
        Self {
            version: POLICY_VERSION,
            profile: GuildProfile::Paranoid,
            topology: GuildTopology::P2PSharded,
            discovery: Discovery::InviteOnly,
            transport: TransportPolicy::Tor,
            padding: PaddingPolicy::Buckets,
            author_identity: IdentityPolicy::Pseudonymous,
            timestamps: TimestampPolicy::Coarse,
            key_custody: KeyCustody::Threshold { k: 3, n: 5 },
            storage: StoragePolicy::ShardedCold {
                k_data: 4,
                m: 2,
                allow_low_trust: false,
            },
            retention: RetentionPolicy::EpochRotate,
            hardware_keys: HardwareKeys::Required,
            plugins: PluginPolicy::BuiltInOnly,
        }
    }

    /// A copy of `standard` with the profile marker changed, ready for the
    /// caller to adjust individual axes.
    pub const fn custom() -> Self {
        let mut policy = Self::standard();
        policy.profile = GuildProfile::Custom;
        policy
    }

    pub const fn for_profile(profile: GuildProfile) -> Self {
        match profile {
            GuildProfile::Standard => Self::standard(),
            GuildProfile::Private => Self::private(),
            GuildProfile::Paranoid => Self::paranoid(),
            GuildProfile::Custom => Self::custom(),
        }
    }

    /// Raise each axis to the stricter of the guild policy and the member's
    /// own minimum. The result can never be weaker than `self`.
    pub fn with_client_floor(&self, floor: &ClientPolicyFloor) -> Self {
        let mut policy = self.clone();
        if let Some(value) = floor.discovery {
            policy.discovery = policy.discovery.stricter(value);
        }
        if let Some(value) = floor.transport {
            policy.transport = policy.transport.stricter(value);
        }
        if let Some(value) = floor.padding {
            policy.padding = policy.padding.stricter(value);
        }
        if let Some(value) = floor.author_identity {
            policy.author_identity = policy.author_identity.stricter(value);
        }
        if let Some(value) = floor.timestamps {
            policy.timestamps = policy.timestamps.stricter(value);
        }
        if let Some(value) = floor.hardware_keys {
            policy.hardware_keys = policy.hardware_keys.stricter(value);
        }
        if let Some(value) = floor.plugins {
            policy.plugins = policy.plugins.stricter(value);
        }
        policy
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != POLICY_VERSION {
            return Err(CoreError::InvalidInput(format!(
                "unsupported guild policy version {}",
                self.version
            )));
        }
        match self.key_custody {
            KeyCustody::Threshold { k, n } => {
                if k == 0 || n == 0 || k > n || n > MAX_THRESHOLD_SHARES {
                    return Err(CoreError::InvalidInput(format!(
                        "threshold custody needs 1 <= k <= n <= {MAX_THRESHOLD_SHARES}; got k={k}, n={n}"
                    )));
                }
            }
            KeyCustody::SharedEpochKey => {}
        }
        if let StoragePolicy::ShardedCold { k_data, m, .. } = self.storage
            && (k_data == 0
                || m == 0
                || k_data > MAX_THRESHOLD_SHARES
                || m > MAX_PARITY_SHARDS)
        {
            return Err(CoreError::InvalidInput(format!(
                "cold storage needs 1 <= k_data <= {MAX_THRESHOLD_SHARES} and 1 <= m <= {MAX_PARITY_SHARDS}; got k_data={k_data}, m={m}"
            )));
        }
        if let RetentionPolicy::Ttl { secs } = self.retention
            && secs == 0
        {
            return Err(CoreError::InvalidInput(
                "a TTL retention policy must be longer than zero seconds".to_string(),
            ));
        }
        Ok(())
    }
}

/// The minimum a member applies on top of any guild policy.
///
/// `None` means "no opinion". This is deliberately a separate type from
/// [`GuildPolicy`]: a member has no say over key custody or shard placement,
/// but they can insist on Tor, better discovery or fewer plugins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientPolicyFloor {
    pub discovery: Option<Discovery>,
    pub transport: Option<TransportPolicy>,
    pub padding: Option<PaddingPolicy>,
    pub author_identity: Option<IdentityPolicy>,
    pub timestamps: Option<TimestampPolicy>,
    pub hardware_keys: Option<HardwareKeys>,
    pub plugins: Option<PluginPolicy>,
}

/// Media sessions are not stored, so they do not inherit cold storage or
/// threshold keys, but they still carry a transport and a codec choice.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MediaPolicy {
    pub version: u16,
    pub e2ee: bool,
    pub transport: TransportPolicy,
    pub topology: MediaTopology,
    pub codecs: Vec<String>,
    pub max_bitrate_kbps: u32,
    pub allow_video_over_tor: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum MediaTopology {
    #[default]
    Mesh,
    Star,
    Sfu,
}

impl Default for MediaPolicy {
    fn default() -> Self {
        Self::standard()
    }
}

impl MediaPolicy {
    pub fn standard() -> Self {
        Self {
            version: POLICY_VERSION,
            e2ee: true,
            transport: TransportPolicy::Direct,
            topology: MediaTopology::Mesh,
            codecs: vec![
                "opus".to_string(),
                "vp9".to_string(),
                "vp8".to_string(),
                "h264".to_string(),
            ],
            max_bitrate_kbps: 512,
            allow_video_over_tor: false,
        }
    }

    pub fn private() -> Self {
        Self {
            version: POLICY_VERSION,
            e2ee: true,
            transport: TransportPolicy::RelayOnly,
            topology: MediaTopology::Mesh,
            codecs: vec!["opus".to_string()],
            max_bitrate_kbps: 128,
            allow_video_over_tor: false,
        }
    }

    pub fn paranoid() -> Self {
        Self {
            version: POLICY_VERSION,
            e2ee: true,
            transport: TransportPolicy::Tor,
            topology: MediaTopology::Mesh,
            codecs: vec!["opus".to_string(), "codec2".to_string()],
            max_bitrate_kbps: 32,
            allow_video_over_tor: false,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.version != POLICY_VERSION {
            return Err(CoreError::InvalidInput(format!(
                "unsupported media policy version {}",
                self.version
            )));
        }
        if !self.e2ee {
            return Err(CoreError::InvalidInput(
                "media policy must keep end-to-end encryption enabled".to_string(),
            ));
        }
        if self.codecs.is_empty() {
            return Err(CoreError::InvalidInput(
                "media policy must name at least one codec".to_string(),
            ));
        }
        let mut seen = std::collections::BTreeSet::new();
        for codec in &self.codecs {
            if codec.is_empty() || codec.len() > 24 {
                return Err(CoreError::InvalidInput(
                    "a media codec name must be 1 to 24 bytes".to_string(),
                ));
            }
            if !codec
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
            {
                return Err(CoreError::InvalidInput(format!(
                    "media codec {codec:?} must be lowercase ascii, digits or '-'"
                )));
            }
            if !seen.insert(codec.as_str()) {
                return Err(CoreError::InvalidInput(format!(
                    "media codec {codec:?} appears more than once"
                )));
            }
        }
        if !(8..=20_000).contains(&self.max_bitrate_kbps) {
            return Err(CoreError::InvalidInput(format!(
                "media bitrate {} kbps is outside 8..=20000",
                self.max_bitrate_kbps
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presets_match_the_documented_axes() {
        let standard = GuildPolicy::standard();
        assert_eq!(standard.transport, TransportPolicy::Direct);
        assert_eq!(standard.plugins, PluginPolicy::BuiltInOnly);
        assert_eq!(standard.key_custody, KeyCustody::SharedEpochKey);

        let private = GuildPolicy::private();
        assert_eq!(private.transport, TransportPolicy::RelayOnly);
        assert!(matches!(
            private.storage,
            StoragePolicy::ShardedCold {
                k_data: 3,
                m: 2,
                allow_low_trust: false
            }
        ));
        assert_eq!(private.plugins, PluginPolicy::SignedAllowlist);

        let paranoid = GuildPolicy::paranoid();
        assert_eq!(paranoid.transport, TransportPolicy::Tor);
        assert_eq!(paranoid.key_custody, KeyCustody::Threshold { k: 3, n: 5 });
        assert_eq!(paranoid.hardware_keys, HardwareKeys::Required);
        assert_eq!(paranoid.plugins, PluginPolicy::BuiltInOnly);
        assert_eq!(paranoid.author_identity, IdentityPolicy::Pseudonymous);
        assert_eq!(paranoid.timestamps, TimestampPolicy::Coarse);
    }

    #[test]
    fn all_presets_validate() {
        for profile in GuildProfile::ALL {
            GuildPolicy::for_profile(profile)
                .validate()
                .unwrap_or_else(|error| panic!("{} failed: {error}", profile.name()));
        }
        MediaPolicy::standard().validate().unwrap();
        MediaPolicy::private().validate().unwrap();
        MediaPolicy::paranoid().validate().unwrap();
    }

    #[test]
    fn a_client_floor_can_only_raise_an_axis() {
        let floor = ClientPolicyFloor {
            transport: Some(TransportPolicy::Tor),
            plugins: Some(PluginPolicy::BuiltInOnly),
            padding: Some(PaddingPolicy::Buckets),
            ..ClientPolicyFloor::default()
        };

        let raised = GuildPolicy::standard().with_client_floor(&floor);
        assert_eq!(raised.transport, TransportPolicy::Tor);
        assert_eq!(raised.padding, PaddingPolicy::Buckets);

        // A paranoid guild plus a lax client minimum stays paranoid.
        let lax = ClientPolicyFloor {
            transport: Some(TransportPolicy::Direct),
            plugins: Some(PluginPolicy::Any),
            ..ClientPolicyFloor::default()
        };
        let guarded = GuildPolicy::paranoid().with_client_floor(&lax);
        assert_eq!(guarded.transport, TransportPolicy::Tor);
        assert_eq!(guarded.plugins, PluginPolicy::BuiltInOnly);
    }

    #[test]
    fn invalid_thresholds_and_ttls_are_refused() {
        let mut policy = GuildPolicy::paranoid();
        policy.key_custody = KeyCustody::Threshold { k: 6, n: 5 };
        assert!(policy.validate().is_err());

        policy.key_custody = KeyCustody::Threshold { k: 0, n: 5 };
        assert!(policy.validate().is_err());

        let mut policy = GuildPolicy::private();
        policy.storage = StoragePolicy::ShardedCold {
            k_data: 0,
            m: 2,
            allow_low_trust: false,
        };
        assert!(policy.validate().is_err());

        let mut policy = GuildPolicy::standard();
        policy.retention = RetentionPolicy::Ttl { secs: 0 };
        assert!(policy.validate().is_err());
    }

    #[test]
    fn media_policy_rejects_bad_codecs_and_bitrates() {
        let mut media = MediaPolicy::standard();
        media.codecs = vec!["Opus".to_string()];
        assert!(media.validate().is_err());

        media.codecs = vec!["opus".to_string(), "opus".to_string()];
        assert!(media.validate().is_err());

        media.codecs = vec!["opus".to_string()];
        media.max_bitrate_kbps = 0;
        assert!(media.validate().is_err());

        media.max_bitrate_kbps = 128;
        media.e2ee = false;
        assert!(media.validate().is_err());
    }

    #[test]
    fn policies_round_trip_through_serde() {
        let policy = GuildPolicy::paranoid();
        let bytes = postcard::to_allocvec(&policy).unwrap();
        assert_eq!(postcard::from_bytes::<GuildPolicy>(&bytes).unwrap(), policy);
    }

    #[test]
    fn topology_describes_its_trust_model() {
        assert!(!GuildTopology::P2PSharded.requires_server());
        assert!(GuildTopology::ServerAssisted.requires_server());
        assert!(!GuildTopology::ServerAssisted.server_owns_ordering());
        assert!(GuildTopology::ServerAuthoritative.server_owns_ordering());
    }
}
