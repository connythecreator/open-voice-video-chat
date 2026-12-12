//! The SDK's own version, the wire version it speaks, and its capability view.
//!
//! The wire protocol is the stable contract (`IPC_PROTOCOL` in
//! `docs/VERSIONS.md`). [`SDK_VERSION`] identifies this Rust crate and is
//! pinned in the same file; a wire change never renumbers it and a crate
//! release never renumbers the wire.

use ovvc_ipc::{DaemonCapabilities, IPC_PROTOCOL, protocol_major};

use crate::error::{Error, Result};

/// The version of this crate. Pinned in `docs/VERSIONS.md`.
pub const SDK_VERSION: &str = "0.5.0-alpha.1";

/// The lowest wire major this build speaks.
pub const MIN_IPC_MAJOR: u32 = 11;

/// Every wire major this build accepts.
///
/// Only one entry today. A second entry is how the SDK keeps working against
/// the previous daemon major during a migration window.
pub const SUPPORTED_IPC_MAJORS: &[u32] = &[11];

/// The oldest daemon version this SDK documents support for.
///
/// Informational apart from the refusal in [`ensure_daemon_compatible`]: a
/// daemon version is often a local build, so the real gate is the wire major
/// plus the capability names the daemon advertises.
pub const MIN_DAEMON_VERSION: &str = "0.1.0";

/// A local capability bitmask, derived from the daemon's handshake.
///
/// The SDK never sends this value: the daemon's capability registry is closed
/// and an unknown client name is rejected. The bits tell a caller which SDK
/// methods the attached daemon can answer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Capabilities(u64);

impl Capabilities {
    /// Handshake and status.
    pub const ATTACH: u64 = 1 << 0;
    /// Guild and channel reads.
    pub const GUILDS: u64 = 1 << 1;
    /// Roster and profile reads.
    pub const MEMBERS: u64 = 1 << 2;
    /// Backwards history pages.
    pub const HISTORY_BACK: u64 = 1 << 3;
    /// Forward history pages, guild-wide and per channel.
    pub const HISTORY_FORWARD: u64 = 1 << 4;
    /// Backlog, live and resync in one subscription.
    pub const STREAM: u64 = 1 << 5;
    /// Whole-blob transfer.
    pub const BLOBS: u64 = 1 << 6;
    /// Chunked blob transfer. Needs a wire op that does not exist yet.
    pub const BLOBS_STREAM: u64 = 1 << 7;
    /// Control join, leave and snapshot.
    pub const CONTROL: u64 = 1 << 8;
    /// Presence and typing.
    pub const PRESENCE_TYPING: u64 = 1 << 9;
    /// Call state.
    pub const VOICE: u64 = 1 << 10;
    /// Per-call audio counters.
    pub const VOICE_AUDIO: u64 = 1 << 11;
    /// Camera and screen capture.
    pub const VIDEO: u64 = 1 << 12;
    /// Audio device picker.
    pub const AUDIO_DEVICES: u64 = 1 << 13;
    /// Notification settings and events.
    pub const NOTIFICATIONS: u64 = 1 << 14;
    /// Guild search.
    pub const SEARCH: u64 = 1 << 15;
    /// Direct conversations and calls.
    pub const DM: u64 = 1 << 16;
    /// The guild policy read model.
    pub const POLICY_READ: u64 = 1 << 17;
    /// The permission read model.
    pub const PERMISSIONS: u64 = 1 << 18;
    /// Plugin management. Post-plugin-host.
    pub const PLUGINS: u64 = 1 << 19;
    /// Whether admission and roles are reported as enforced. Not available.
    pub const ENFORCEMENT_STATUS: u64 = 1 << 20;
    /// The per-channel read watermark.
    pub const READ_CURSOR: u64 = 1 << 21;

    /// The raw bitset, for logging or a diagnostic display.
    pub fn bits(self) -> u64 {
        self.0
    }

    /// Whether every bit in `bits` is set.
    pub fn contains(self, bits: u64) -> bool {
        self.0 & bits == bits
    }

    /// Refuse before a request is sent when the daemon cannot answer it.
    ///
    /// A missing name is a user-facing condition, not a bug: the daemon is
    /// older or was built differently. The message names the method and the
    /// capability so a caller can show it without a second lookup.
    pub fn require(self, bits: u64, method: &str, capability: &str) -> Result<()> {
        if self.contains(bits) {
            return Ok(());
        }
        Err(Error::unsupported(format!(
            "{method} needs the `{capability}` capability, which this daemon did not advertise; \
             upgrade the daemon or use another method"
        )))
    }

    /// Derive the bitmask from the daemon's `Welcome` names, the optional
    /// runtime report, and the protocol string.
    ///
    /// A name is the gate. The runtime report refines one bit: a build that
    /// reports `video_descriptor_only` does not advertise working capture, so
    /// [`Self::VIDEO`] stays clear even though the event variant exists.
    pub(crate) fn derive(
        names: &[String],
        runtime: Option<&DaemonCapabilities>,
        protocol: &str,
    ) -> Self {
        let has = |name: &str| names.iter().any(|advertised| advertised == name);
        let (major, minor) = protocol_parts(protocol).unwrap_or((0, 0));
        let descriptor_only = runtime.is_some_and(|report| report.video_descriptor_only);

        let mut bits = 0u64;
        let mut set = |bit: u64, present: bool| {
            if present {
                bits |= bit;
            }
        };
        set(Self::ATTACH, SUPPORTED_IPC_MAJORS.contains(&major));
        set(Self::GUILDS, true);
        set(Self::MEMBERS, true);
        set(Self::HISTORY_BACK, true);
        // Forward pages and the resync signal: both arrived in the 11.x line.
        // The per-channel and guild-wide forward ops shipped together in 11.3.
        set(
            Self::HISTORY_FORWARD,
            has(ovvc_ipc::CAP_EVENTS_AFTER) && has(ovvc_ipc::CAP_CHANNEL_EVENTS_AFTER),
        );
        set(Self::STREAM, (major, minor) >= (11, 1));
        set(Self::BLOBS, has(ovvc_ipc::CAP_ATTACHMENTS));
        set(Self::CONTROL, has(ovvc_ipc::CAP_CONTROL));
        set(
            Self::PRESENCE_TYPING,
            has(ovvc_ipc::CAP_PRESENCE) && has(ovvc_ipc::CAP_TYPING),
        );
        set(Self::VOICE, has(ovvc_ipc::CAP_VOICE));
        set(Self::VOICE_AUDIO, has(ovvc_ipc::CAP_VOICE_AUDIO));
        set(Self::VIDEO, has(ovvc_ipc::CAP_VIDEO) && !descriptor_only);
        set(Self::AUDIO_DEVICES, has(ovvc_ipc::CAP_AUDIO_DEVICES));
        set(Self::NOTIFICATIONS, has(ovvc_ipc::CAP_NOTIFICATIONS));
        // Search has no capability name in the closed registry; it is part of
        // the major-11 surface.
        set(Self::SEARCH, major >= 11);
        set(
            Self::DM,
            has(ovvc_ipc::CAP_DM) && has(ovvc_ipc::CAP_DM_CALL),
        );
        set(Self::POLICY_READ, has(ovvc_ipc::CAP_POLICY));
        set(Self::PERMISSIONS, has(ovvc_ipc::CAP_PERMISSIONS));
        set(Self::READ_CURSOR, has(ovvc_ipc::CAP_READ_CURSOR));
        set(Self::PLUGINS, has("plugins"));
        Self(bits)
    }
}

/// Refuse a daemon this build cannot talk to, with a message that names both
/// sides. Called once during attach, after the handshake.
pub(crate) fn ensure_daemon_compatible(protocol: &str, daemon_version: &str) -> Result<()> {
    let major = protocol_major(protocol);
    if !major.is_some_and(|major| SUPPORTED_IPC_MAJORS.contains(&major)) {
        return Err(Error::unsupported(format!(
            "daemon speaks IPC {protocol}, this SDK speaks {IPC_PROTOCOL}; upgrade the daemon"
        )));
    }
    if let (Some(have), Some(minimum)) = (
        version_parts(daemon_version),
        version_parts(MIN_DAEMON_VERSION),
    ) && have < minimum
    {
        return Err(Error::unsupported(format!(
            "daemon {daemon_version} is older than the minimum {MIN_DAEMON_VERSION} this SDK \
             supports; upgrade the daemon"
        )));
    }
    Ok(())
}

/// `(major, minor)` when `protocol` is a well-formed `major.minor`.
fn protocol_parts(protocol: &str) -> Option<(u32, u32)> {
    let (major, minor) = protocol.split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// A numeric `major.minor.patch` tuple, ignoring a pre-release or build suffix.
///
/// `None` for anything that is not at least one numeric component. A local
/// build string is not a reason to refuse a working daemon, so the comparison
/// is skipped rather than guessed.
fn version_parts(version: &str) -> Option<(u64, u64, u64)> {
    let core = version.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().map_or(Some(0), |part| part.parse().ok())?;
    let patch = parts.next().map_or(Some(0), |part| part.parse().ok())?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_daemon_is_refused_with_the_version_message() {
        let error = ensure_daemon_compatible("10.4", "0.1.0").unwrap_err();
        assert_eq!(error.kind, crate::ErrorKind::Unsupported);
        assert!(
            error.message.contains("daemon speaks IPC 10.4"),
            "{}",
            error.message
        );
        assert!(
            error.message.contains("upgrade the daemon"),
            "{}",
            error.message
        );

        let error = ensure_daemon_compatible(IPC_PROTOCOL, "0.0.9").unwrap_err();
        assert!(error.message.contains("0.0.9"), "{}", error.message);
        assert!(
            error.message.contains(MIN_DAEMON_VERSION),
            "{}",
            error.message
        );
    }

    #[test]
    fn a_missing_capability_degrades_one_method_with_a_named_error() {
        let capabilities = Capabilities::default();
        let error = capabilities
            .require(Capabilities::PRESENCE_TYPING, "set_typing()", "typing")
            .unwrap_err();
        assert_eq!(error.kind, crate::ErrorKind::Unsupported);
        assert_eq!(error.class, ovvc_core::ErrorClass::User);
        assert!(!error.is_retryable());
        assert!(error.message.contains("set_typing()"), "{}", error.message);
        assert!(error.message.contains("`typing`"), "{}", error.message);
    }

    #[test]
    fn the_bitmask_follows_the_advertised_names() {
        let names = vec![
            "voice".to_string(),
            "typing".to_string(),
            "presence".to_string(),
            "attachments".to_string(),
        ];
        let capabilities = Capabilities::derive(&names, None, "11.1");
        assert!(capabilities.contains(Capabilities::ATTACH));
        assert!(capabilities.contains(Capabilities::HISTORY_BACK));
        assert!(capabilities.contains(Capabilities::STREAM));
        assert!(capabilities.contains(Capabilities::VOICE));
        assert!(capabilities.contains(Capabilities::PRESENCE_TYPING));
        assert!(capabilities.contains(Capabilities::BLOBS));
        assert!(!capabilities.contains(Capabilities::CONTROL));
        assert!(!capabilities.contains(Capabilities::VIDEO));
        assert!(!capabilities.contains(Capabilities::HISTORY_FORWARD));
        assert!(!capabilities.contains(Capabilities::BLOBS_STREAM));
        assert!(!capabilities.contains(Capabilities::READ_CURSOR));
        assert!(!capabilities.contains(Capabilities::PERMISSIONS));
    }

    #[test]
    fn the_forward_read_and_permission_bits_follow_their_names() {
        let names = vec![
            "events-after".to_string(),
            "channel-events-after".to_string(),
            "read-cursor".to_string(),
            "permissions".to_string(),
        ];
        let capabilities = Capabilities::derive(&names, None, "11.3");
        assert!(capabilities.contains(Capabilities::HISTORY_FORWARD));
        assert!(capabilities.contains(Capabilities::READ_CURSOR));
        assert!(capabilities.contains(Capabilities::PERMISSIONS));
        assert!(capabilities.contains(Capabilities::STREAM));

        // One of the two forward names is not enough to promise the pair.
        let only_guild = Capabilities::derive(&["events-after".to_string()], None, "11.2");
        assert!(!only_guild.contains(Capabilities::HISTORY_FORWARD));
    }
}
