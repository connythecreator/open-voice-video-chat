use std::collections::HashMap;

use ovvc_control::{ControlFrame, ControlSnapshot, SessionId};
use ovvc_core::{
    Attachment, AttachmentId, AuthorId, CategoryMeta, ChannelId, ChannelKind, ChannelMeta,
    ChannelView, ClientPolicyFloor, DirectConversation, EventId, EventPage, GuildId, GuildMeta,
    GuildPolicy, Invite, MAX_ATTACHMENT_BYTES, MemberInfo, MemberProfile, SignedEvent, SyncCursor,
    ThreadView,
};
use serde::{Deserialize, Serialize};

use crate::transport::Endpoint;

/// The protocol version exchanged in `Hello` and `Welcome`, as `major.minor`.
///
/// The flat counter in [`IPC_VERSION`] records each shape change but is not
/// itself sent. Version 3.0 is the first handshake after `VoiceAudioStats`
/// gained the end-to-end encryption fields (`e2ee`, `epoch`, `e2ee_errors`);
/// 2.0 fenced the earlier media transport fields the same way. Version 3.1
/// adds the runtime capability report as new variants at the end of [`Op`] and
/// [`Reply`], leaving the existing variant indices unchanged.
///
/// Version 4.0 adds [`DaemonEvent::Diagnostic`] and the `log_path` field of
/// [`DaemonStatusDto`]. Both are postcard shape changes: an old frontend would
/// fail to decode a diagnostic event, so the major number is bumped rather
/// than relying on capability negotiation for an event class.
///
/// Version 7.0 fences the control v7 election `Priority` fields
/// (`mem_used_pct` and `recent_failures`). A `Priority` travels inside
/// `ElectionView`, `ControlSnapshot` and `ControlFrame`, so a 6.x frontend
/// would accept the handshake and then misdecode a control frame. The fields
/// are not postcard-compatible, so the major number is bumped rather than
/// relying on the frame version check, which runs after decode.
///
/// Version 8.0 removes the unused parallel control state: `ControlKind::State`
/// and `ControlSnapshot`'s `topology` and `codec` fields. Removing the variant
/// shifts every later `ControlKind` index, and removing struct fields changes
/// the snapshot shape, so a 7.x peer would misdecode after a successful
/// handshake and the major number is bumped.
///
/// Version 9.0 is the first handshake whose `Welcome` names a typed
/// [`Endpoint`] instead of a display-only socket string, so a client can open
/// either a Unix socket or a Windows named pipe. Postcard is not
/// self-describing, so an old daemon's `Welcome` cannot be read by a new
/// client; the major bump makes the existing handshake refuse that daemon
/// instead of failing later.
///
/// Version 9.1 adds camera and screen capture ops and events. Version 9.2 adds
/// the audio device picker ops (`ListAudioDevices` and `SetAudioDevices`) and
/// the `Reply::AudioDevices` payload as new variants at the end of [`Op`] and
/// [`Reply`], so no existing variant index moves. The `video` and
/// `audio-devices` capabilities let a frontend check for them before asking.
///
/// Compatibility is decided on the major number alone, so a 10.x client and a
/// 10.y daemon keep talking when only additive frames changed.
/// Version 11.0 adds the hybrid media-key fields to `VoiceAudioStats`
/// (`media_key_schedule` and `key_confirmed`), so a 10.x frontend would
/// misdecode the first audio event. The major number is bumped rather than
/// relying on capability negotiation for a stats shape.
/// Version 11.1 adds `DaemonEvent::Resync { skipped }`, sent when a frontend
/// falls behind the event ring. It is additive like the 9.x event additions, so
/// the minor number moves and an old frontend that never receives one keeps
/// working; a frontend that does receive it fails at that event, which is why
/// the numeric counter also moves.
/// Version 11.2 adds `Op::AdoptRoster`, which records the founder's roster
/// marker so admission becomes enforced for an existing guild. It is appended
/// after every older variant and reuses `Reply::OptionalEvent`, so no existing
/// discriminant moves and an old daemon that never receives the op is fine.
/// Version 11.3 adds forward history (`Op::EventsAfter` and
/// `Op::ChannelEventsAfter`), the per-channel read watermark
/// (`Op::ReadCursor`) and the effective permission read model
/// (`Op::Permissions`). They are appended at the end of [`Op`] and [`Reply`],
/// behind the new `events-after`, `channel-events-after`, `read-cursor` and
/// `permissions` daemon names, so an older daemon is never sent one.
/// Version 11.4 adds thread creation and listing (`Op::CreateThread`,
/// `Op::ListThreads`) and the `Reply::Threads` payload. They are appended at
/// the end of [`Op`] and [`Reply`] behind the `threads` daemon name, so no
/// older discriminant moves and a new client checks the daemon first.
/// Version 11.5 appends `Op::RoleWrite`, which carries one [`RoleWrite`] and
/// reuses `Reply::Event` (or `Reply::Unit` for a clear), behind the
/// daemon-only `role-write` capability. No existing discriminant moves.
/// Version 11.6 appends `Op::Moderation` and `Op::ModerationState`, which
/// carry a [`ModerationAction`] and answer [`Reply::Event`] and
/// [`Reply::ModerationState`], behind the daemon-only `moderation` capability.
/// Version 11.7 appends `Op::SetLowBandwidth`, which toggles the local
/// low-bandwidth transport/media profile, behind the daemon-only
/// `low-bandwidth` capability. No existing discriminant moves.
/// Version 11.8 appends `Op::EmojiWrite` and `Op::EmojiList` and the
/// `Reply::Emojis` payload for custom guild emoji and stickers, behind the
/// daemon-only `emoji` capability. No existing discriminant moves.
/// Version 11.9 appends `Op::GetVideoOptions` and `Op::SetVideoOptions` and the
/// `Reply::VideoOptions` payload for camera and screen capture tuning, behind
/// the daemon-only `video-options` capability. The variants are appended, so an
/// old client that does not advertise the capability never receives them and
/// an older daemon is never asked for one.
///
/// The wire protocol line.
///
/// From the 0.5 release it is the build's `major.minor`, taken from
/// `CARGO_PKG_VERSION_MAJOR` and `CARGO_PKG_VERSION_MINOR`, so a release never
/// ships a protocol string that disagrees with its version. This build speaks
/// `0.5`; every 11.x peer is fenced at the handshake. The additive versions
/// through 11.13 are recorded on [`IPC_VERSION`] below.
pub const IPC_PROTOCOL: &str = "0.5";
/// Numeric form of [`IPC_PROTOCOL`]: `major * 10 + minor`. The 0.5 line is `5`
/// and moves with the build exactly as [`IPC_PROTOCOL`] does.
///
/// A daemon and a client that disagree on the major refuse the handshake
/// instead of misreading a request.
///
/// 2: `HistoryBefore` and `Reply::HistoryPage` were added.
/// 3: `DaemonEvent::Notification` and `NotificationReason` were added.
/// 4: attachment ops (`PostMessageRich`, `PutBlob`, `GetBlob`, `HasBlob`,
///    `FetchBlob`) and their replies were added.
/// 5: channel organisation (categories, kinds, rename, move) and notification
///    settings ops were added.
/// 6: the whole-struct `SetNotificationSettings` was replaced by per-field
///    ops, so two frontends changing different preferences cannot overwrite
///    each other with a stale copy of the file.
/// 7: member profiles (`SetProfile`, `GetMember`) and direct messages
///    (`OpenDirectMessage`, `ListDirectMessages`) were added. A daemon started
///    before this bump must be restarted; the handshake refuses it.
/// 8: voice-call signalling (`VoiceJoin`, `VoiceLeave`, `SetVoiceState`,
///    `VoiceSnapshot`), the `Reply::Voice` and `DaemonEvent::Voice` variants,
///    and the `VoiceChange`/`VoiceSnapshot` payloads were added.
/// 9: call audio counters (`VoiceAudio`) and the `VoiceAudioStats` payload,
///    plus the `Reply::VoiceAudio` and `DaemonEvent::VoiceAudio` variants,
///    were added.
/// 10: protocol 1.0. `Hello`/`Welcome` carry a `protocol` string and
///    capability lists, `Welcome` advertises `max_frame_bytes`, `Rejected`
///    was added, and `Op::Policy`/`Reply::Policy` expose the guild policy
///    read model. The flat counter is not continued because an old daemon
///    must refuse the new `Hello` rather than parse its capabilities as the
///    version-9 fields.
/// 11: `VoiceAudioStats` gained the media transport fields `transport`,
///    `rtt_ms`, `packets_lost` and `relayed`.
/// 12: protocol 2.0. The `VoiceAudioStats` change above is not wire-compatible
///    in postcard, so the major number is bumped to refuse an old daemon at
///    the handshake rather than fail on the first audio event.
/// 13: protocol 3.0. `VoiceAudioStats` gained the end-to-end encryption
///    fields `e2ee`, `epoch` and `e2ee_errors`. Like the 11-to-12 change this
///    is not wire-compatible in postcard, so the major number is bumped to
///    refuse an old daemon at the handshake.
/// 14: `Op::Capabilities` and `Reply::Capabilities` expose what this build
///    actually compiled and selected. They are appended so no existing variant
///    moves, and the `capabilities` handshake name lets a frontend negotiate
///    the new request without an old daemon seeing it.
/// 15: protocol 4.0. `DaemonEvent::Diagnostic` carries a classified,
///    log-backed diagnostic, and `DaemonStatusDto` names the daemon log path.
///    The old `DaemonEvent::Error` stays in the enum for a legacy daemon but
///    this build no longer emits it.
/// 16: protocol 5.0. `VoiceSnapshot` gained the media hub, call scope, hub
///    policy and key epoch, and `GuildPolicy`/`MediaPolicy` gained the
///    per-commune `media`, `call_scope` and `hub` fields. The new fields are
///    not postcard-compatible, so the major number is bumped to refuse an old
///    daemon at the handshake rather than misdecode a voice or policy frame.
/// 17: protocol 6.0. `CallTopology` replaces the tree-shaped
///    `Forwarding { root, parents }` with the flat `Star { hub, leaves }` that
///    the leaf-to-hub key rule can key. The two variants have different
///    postcard shapes, so the major number is bumped to refuse an old daemon
///    at the handshake rather than misdecode a voice snapshot.
/// 18: protocol 7.0. Control v7 added `Priority.mem_used_pct` and
///    `Priority.recent_failures`, and `Priority` is embedded in
///    `ElectionView`, `ControlSnapshot` and `ControlFrame`. The shape change
///    is not postcard-compatible, so the major number is bumped.
/// 19: protocol 8.0. `ControlKind::State` and `ControlSnapshot`'s `topology`
///    and `codec` fields were removed. Removing a variant shifts the later
///    postcard variant indices and removing fields changes the snapshot, so
///    the major number is bumped.
/// 20: protocol 9.0. `Welcome.socket: String` became `Welcome.endpoint:
///    Endpoint`, the transport abstraction shared by Unix sockets and Windows
///    named pipes. This is also a postcard-incompatible shape change.
/// 21: protocol 9.1. `Op::StartVideo`/`StopVideo`, `DaemonEvent::VideoFrame`
///    and `VideoSourceKind` add camera and screen capture to a call, behind
///    the new `video` capability. The variants are appended, so an old client
///    that does not advertise the capability never receives the event.
/// 22: protocol 9.2. Audio device picker ops (`ListAudioDevices` and
///    `SetAudioDevices`) and `Reply::AudioDevices` were appended to [`Op`] and
///    [`Reply`], behind the `audio-devices` capability. The addition is
///    postcard-compatible, so the major number stays at 9.
/// 23: protocol 9.3. `Op::SetProfile` gained an optional avatar attachment id
///    and the profile event can carry the image hash. This is a postcard
///    shape change, so the major number stays at 9 because the field is
///    appended and a 9.2 frontend never sends it.
/// 24: protocol 9.4. `Op::StartDmCall` and `Reply::DmCall` add a one-to-one
///    call started from the direct-message page. Both variants are appended,
///    so no earlier discriminant moves.
/// 25: protocol 9.5. `ConnectionStateDto` gained the measured NAT profile and
///    `NetworkOptionsDto` gained the STUN server list used to measure it.
/// 26: protocol 10.0. `VoiceAudioStats` gained the adaptive voice-profile
///    fields `profile`, `allowed_profiles` and `downlink_profile`. The new
///    fields change the postcard shape, so the major number is bumped to
///    refuse an old daemon at the handshake rather than fail on the first
///    audio event.
/// 27: protocol 11.0. `VoiceAudioStats` gained the hybrid media-key fields
///    `media_key_schedule` and `key_confirmed`. The new fields change the
///    postcard shape, so the major number is bumped to refuse an old daemon
///    at the handshake rather than fail on the first audio event.
/// 28: protocol 11.1. `DaemonEvent::Resync { skipped }` reports a frontend
///    that fell behind the event ring; the frontend reloads from storage.
/// 29: protocol 11.2. `Op::AdoptRoster` lets the founder freeze the current
///    roster and enforce admission for an existing guild. It is appended and
///    returns `Reply::OptionalEvent`, so no older variant index moves.
/// 30: protocol 11.3. Forward history (`EventsAfter`, `ChannelEventsAfter`),
///    the per-channel read watermark (`ReadCursor`) and the effective
///    permission read model (`Permissions`) were appended to [`Op`] and
///    [`Reply`]. Each is behind its own daemon capability name, so an older
///    daemon that never receives one is fine.
/// 31: protocol 11.4. Thread creation and listing (`CreateThread`,
///    `ListThreads`) and `Reply::Threads` were appended to [`Op`] and
///    [`Reply`] behind the daemon-only `threads` capability.
/// 32: protocol 11.5. `Op::RoleWrite` carries one `RoleWrite` and answers with
///    `Reply::Event` (or `Reply::Unit` for an override clear), behind the
///    daemon-only `role-write` capability. It is appended after `ListThreads`
///    so no existing discriminant moves.
/// 33: protocol 11.6. `Op::Moderation` carries one `ModerationAction` and
///    answers `Reply::Event`; `Op::ModerationState` answers the caller's own
///    `Reply::ModerationState`. Both are appended after `RoleWrite` behind the
///    daemon-only `moderation` capability, so no existing discriminant moves.
/// 34: protocol 11.7. `Op::SetLowBandwidth` toggles the local transport and
///    media profile and answers `Reply::Unit`. It is appended after
///    `ModerationState` behind the daemon-only `low-bandwidth` capability, so
///    no existing discriminant moves and an older daemon never sees it.
/// 35: protocol 11.8. `Op::EmojiWrite` creates or deletes a custom emoji or
///    sticker and answers `Reply::Event`; `Op::EmojiList` answers
///    `Reply::Emojis`. Both are appended after `SetLowBandwidth` behind the
///    daemon-only `emoji` capability, so no existing discriminant moves and an
///    older daemon never sees them.
/// 36: protocol 11.9. `Op::GetVideoOptions` and `Op::SetVideoOptions` read and
///    change the camera and screen capture settings and answer
///    `Reply::VideoOptions`. Both are appended after `EmojiList` behind the
///    daemon-only `video-options` capability, so no existing discriminant
///    moves and an older daemon never sees them.
/// 37: protocol 11.10. The friends and direct-message privacy ops, the
///    `Reply::Friends`/`Reply::SocialSettings` payloads and
///    `DaemonEvent::FriendsChanged` were appended behind the daemon-only
///    `social` capability, so no existing discriminant moves.
/// 38: protocol 11.11. `Op::DeleteGuild` was appended behind the daemon-only
///    `commune-delete` capability.
/// 39: protocol 11.12. `Op::SetOutputVolume` was appended behind the
///    `voice-audio` capability, so no existing discriminant moves.
/// 40: protocol 11.13. `Op::SetUserVolume` was appended behind the
///    `voice-audio` capability, so no existing discriminant moves.
///
/// The 0.5 line resets both numbers to track the build: `IPC_PROTOCOL` is
/// `0.5` and `IPC_VERSION` is `5`. The 11.x entries above are the superseded
/// counter; every 11.x peer is fenced at the handshake.
pub const IPC_VERSION: u16 = 5;
/// Frames larger than this are refused before allocation. It has to clear one
/// whole attachment plus op overhead, because `PutBlob` carries the file in a
/// single frame rather than teaching both ends a chunked upload protocol.
pub const MAX_FRAME_BYTES: usize = MAX_ATTACHMENT_BYTES as usize + 1024 * 1024;
/// The largest frame either end may accept before the handshake completes.
///
/// An unauthenticated peer on the socket could otherwise announce a huge frame
/// and make the daemon allocate it. `Hello`, `Welcome` and `Rejected` are all
/// far below this, so the handshake is read with the small cap and only the
/// post-handshake reader uses [`MAX_FRAME_BYTES`].
pub const MAX_HANDSHAKE_BYTES: usize = 64 * 1024;
pub const EVENT_CHANNEL_CAPACITY: usize = 512;
pub const CLIENT_NAME: &str = "ovvc-client";

// The capability registry is closed: both ends only advertise these names, and
// an unknown string in a handshake is a peer bug rather than a negotiation
// point. Adding a capability is a protocol change and belongs with a minor
// bump, because an old peer that does not know the name must not assume it.

/// Voice signalling: join, leave, roster and call state.
pub const CAP_VOICE: &str = "voice";
/// Local audio engine counters for an active call.
pub const CAP_VOICE_AUDIO: &str = "voice-audio";
/// Camera and screen capture in a call, and the encoded frame events that
/// carry them to a frontend.
pub const CAP_VIDEO: &str = "video";
/// Control sessions and snapshots.
pub const CAP_CONTROL: &str = "control";
/// Presence status.
pub const CAP_PRESENCE: &str = "presence";
/// Typing indicators.
pub const CAP_TYPING: &str = "typing";
/// Direct conversations.
pub const CAP_DM: &str = "dm";
/// A one-to-one call can be started from the direct-message page.
///
/// A frontend checks this before sending [`Op::StartDmCall`], so an older
/// daemon is never asked for an op it cannot decode.
pub const CAP_DM_CALL: &str = "dm-call";
/// Attachment upload, fetch and caching.
pub const CAP_ATTACHMENTS: &str = "attachments";
/// Notification settings and notification events.
pub const CAP_NOTIFICATIONS: &str = "notifications";
/// The guild policy read model.
pub const CAP_POLICY: &str = "policy";
/// A frontend can apply a theme or colour scheme.
pub const CAP_THEME: &str = "theme";
/// The daemon can answer [`Op::Capabilities`] with a runtime report of the
/// audio backends, transports, codecs and features this build compiled.
///
/// It is advertised by the daemon only. A new client checks the daemon's
/// `Welcome` for it before asking; keeping it out of [`CLIENT_CAPABILITIES`]
/// means a new client's `Hello` is still accepted by an older daemon, which
/// rejects unknown client capability names.
pub const CAP_CAPABILITIES: &str = "capabilities";
/// The daemon can list capture and playback devices and switch the live call
/// between them.
///
/// A frontend checks this before sending [`Op::ListAudioDevices`] or
/// [`Op::SetAudioDevices`], so an older daemon is never asked for an op it
/// cannot decode.
pub const CAP_AUDIO_DEVICES: &str = "audio-devices";
/// The daemon derives media keys with the X-Wing hybrid KEM and confirms them
/// before accepting media.
pub const CAP_PQ_HYBRID: &str = "pq-hybrid";
/// The daemon can page a guild's event log forwards from a cursor.
///
/// A frontend checks this before sending [`Op::EventsAfter`], so an older
/// daemon is never asked for an op it cannot decode.
pub const CAP_EVENTS_AFTER: &str = "events-after";
/// The daemon can page one channel's log forwards from a cursor.
///
/// A frontend checks this before sending [`Op::ChannelEventsAfter`].
pub const CAP_CHANNEL_EVENTS_AFTER: &str = "channel-events-after";
/// The daemon can report the stored per-channel read watermark.
///
/// A frontend checks this before sending [`Op::ReadCursor`].
pub const CAP_READ_CURSOR: &str = "read-cursor";
/// The daemon can report the local author's effective permission bits.
///
/// A frontend checks this before sending [`Op::Permissions`]. The reply is the
/// local author's own bits only, never another member's.
pub const CAP_PERMISSIONS: &str = "permissions";
/// The daemon can create and list threads under a message.
///
/// It is advertised by the daemon only. A new frontend checks it before
/// sending [`Op::CreateThread`] or [`Op::ListThreads`]; keeping it out of
/// [`CLIENT_CAPABILITIES`] means an older daemon still accepts the new client's
/// `Hello` instead of rejecting an unknown capability name.
pub const CAP_THREADS: &str = "threads";
/// The daemon accepts [`Op::RoleWrite`] for durable role definitions,
/// assignments and channel overrides.
///
/// It is advertised by the daemon only. A frontend checks it before sending a
/// role write, so an older daemon is never asked for an op it cannot decode
/// and the UI can say the tab is read-only instead of sending a write it knows
/// will fail.
pub const CAP_ROLE_WRITE: &str = "role-write";
/// The daemon accepts [`Op::Moderation`] for kick, ban, timeout and purge, and
/// can answer [`Op::ModerationState`] with the caller's own state.
///
/// It is advertised by the daemon only. A frontend checks it before sending a
/// moderation write or a state read, so an older daemon is never asked for an
/// op it cannot decode and the UI can hide the action instead of failing.
pub const CAP_MODERATION: &str = "moderation";
/// The daemon accepts [`Op::SetLowBandwidth`].
///
/// Advertised by the daemon only, so an older daemon never sees the op. A new
/// frontend checks it before sending the toggle; the CLI's `--low-bandwidth`
/// flag uses it when a daemon is already running.
pub const CAP_LOW_BANDWIDTH: &str = "low-bandwidth";
/// The daemon accepts custom-emoji writes and can list a guild's expressions.
///
/// Advertised by the daemon only. A frontend checks it before sending
/// [`Op::EmojiWrite`] or [`Op::EmojiList`], so an older daemon is never asked
/// for an op it cannot decode.
pub const CAP_EMOJI: &str = "emoji";
/// The daemon accepts camera and screen capture option reads and writes.
///
/// Advertised by the daemon only. A frontend checks it before sending
/// [`Op::GetVideoOptions`] or [`Op::SetVideoOptions`], so an older daemon is
/// never asked for an op it cannot decode; the same name keeps an older client
/// from receiving a `Reply::VideoOptions` it cannot read.
pub const CAP_VIDEO_OPTIONS: &str = "video-options";
/// The daemon holds the local friend graph and enforces direct-message
/// privacy.
///
/// Advertised by the daemon only. A frontend checks it before sending
/// [`Op::ListFriends`], [`Op::GetSocialSettings`], [`Op::SetSocialSettings`],
/// [`Op::SendFriendRequest`], [`Op::RespondFriendRequest`], [`Op::BlockPeer`]
/// or [`Op::UnblockPeer`], and before expecting `DaemonEvent::FriendsChanged`,
/// so an older daemon is never asked for an op it cannot decode.
pub const CAP_SOCIAL: &str = "social";
/// The daemon can delete a commune's local copy (`Op::DeleteGuild`). The
/// control is hidden when an older daemon does not advertise it; the name is
/// deliberately absent from [`CLIENT_CAPABILITIES`], so a new window still
/// handshakes with an older daemon.
pub const CAP_COMMUNE_DELETE: &str = "commune-delete";
/// The daemon stores the local voice-input mode, sensitivity and processing
/// toggles and applies them to a running call.
///
/// Advertised by the daemon only. A frontend checks it before sending
/// [`Op::GetVoiceInput`] or [`Op::SetVoiceInput`], so an older daemon is never
/// asked for an op it cannot decode.
pub const CAP_VOICE_INPUT: &str = "voice-input";
/// The daemon can mix the desktop monitor into the outgoing audio while a
/// screen share runs.
///
/// Advertised only where the platform has a monitor source (Linux with
/// PulseAudio or PipeWire). A frontend checks it before showing the share-audio
/// toggle, so a build without the path never offers a dead control.
pub const CAP_SCREEN_AUDIO: &str = "screen-audio";
/// The stable refusal token a daemon uses when direct messages are restricted
/// to friends. A frontend may match it without parsing a human sentence.
pub const DM_FRIENDS_ONLY: &str = "DM_FRIENDS_ONLY";
/// The stable refusal token a daemon uses when the peer is locally blocked.
pub const PEER_BLOCKED: &str = "PEER_BLOCKED";

/// Everything this build's daemon can serve.
pub const DAEMON_CAPABILITIES: &[&str] = &[
    CAP_VOICE,
    CAP_VOICE_AUDIO,
    CAP_VIDEO,
    CAP_CONTROL,
    CAP_PRESENCE,
    CAP_TYPING,
    CAP_DM,
    CAP_DM_CALL,
    CAP_ATTACHMENTS,
    CAP_NOTIFICATIONS,
    CAP_POLICY,
    CAP_CAPABILITIES,
    CAP_AUDIO_DEVICES,
    CAP_PQ_HYBRID,
    CAP_EVENTS_AFTER,
    CAP_CHANNEL_EVENTS_AFTER,
    CAP_READ_CURSOR,
    CAP_PERMISSIONS,
    CAP_THREADS,
    CAP_ROLE_WRITE,
    CAP_MODERATION,
    CAP_LOW_BANDWIDTH,
    CAP_EMOJI,
    CAP_VIDEO_OPTIONS,
    CAP_SOCIAL,
    CAP_COMMUNE_DELETE,
    CAP_VOICE_INPUT,
    CAP_SCREEN_AUDIO,
];

/// Everything this build's client can render, including capabilities only a
/// frontend has an opinion about, such as `theme`.
///
/// Voice and voice-audio are listed because the daemon gates those event
/// classes on this list; a frontend that cannot show a call can send its own
/// narrower `Hello` with [`Hello::with_capabilities`].
pub const CLIENT_CAPABILITIES: &[&str] = &[
    CAP_VOICE,
    CAP_VOICE_AUDIO,
    CAP_VIDEO,
    CAP_CONTROL,
    CAP_PRESENCE,
    CAP_TYPING,
    CAP_DM,
    CAP_DM_CALL,
    CAP_ATTACHMENTS,
    CAP_NOTIFICATIONS,
    CAP_POLICY,
    CAP_THEME,
    CAP_SOCIAL,
];

/// The major number of a `major.minor` protocol string, `None` when it is not
/// exactly two dot-separated decimal numbers.
///
/// Only the major decides wire compatibility. A minor difference is additive
/// and is left to the capability lists to settle.
pub fn protocol_major(protocol: &str) -> Option<u32> {
    let (major, minor) = protocol.split_once('.')?;
    if major.is_empty()
        || minor.is_empty()
        || minor.contains('.')
        || !major.bytes().all(|byte| byte.is_ascii_digit())
        || !minor.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let major = major.parse().ok()?;
    minor.parse::<u32>().ok()?;
    Some(major)
}

/// True when every name in `required` appears in `have`.
///
/// The names are compared exactly. An empty `required` is satisfied by any
/// list, including an empty one.
pub fn capabilities_ok(have: &[String], required: &[&str]) -> bool {
    required
        .iter()
        .all(|needed| have.iter().any(|capability| capability == needed))
}

/// Names in `advertised` that are not in the closed `registry`.
///
/// A typo such as `voice_audio` would otherwise be silently ignored by
/// [`capabilities_ok`], so a peer would stop receiving the events it expects
/// with no error on either side.
pub fn unknown_capabilities<'a>(advertised: &'a [String], registry: &[&str]) -> Vec<&'a str> {
    advertised
        .iter()
        .map(String::as_str)
        .filter(|name| !registry.contains(name))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// `major.minor`, for example [`IPC_PROTOCOL`].
    pub protocol: String,
    pub client_name: String,
    pub client_version: String,
    /// Names drawn from the closed registry; see [`CAP_VOICE`] and friends.
    pub capabilities: Vec<String>,
}

impl Hello {
    /// A hello advertising [`CLIENT_CAPABILITIES`].
    pub fn new(client_name: impl Into<String>) -> Self {
        Self::with_capabilities(client_name, CLIENT_CAPABILITIES)
    }

    /// A hello advertising exactly `capabilities`.
    pub fn with_capabilities(client_name: impl Into<String>, capabilities: &[&str]) -> Self {
        Self {
            protocol: IPC_PROTOCOL.to_string(),
            client_name: client_name.into(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
            capabilities: capabilities
                .iter()
                .map(|capability| (*capability).to_string())
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    /// `major.minor`, for example [`IPC_PROTOCOL`].
    pub protocol: String,
    pub daemon_version: String,
    /// Names drawn from the closed registry; see [`DAEMON_CAPABILITIES`].
    pub capabilities: Vec<String>,
    /// The largest frame this daemon will accept or send after the handshake.
    /// A client must validate it before it trusts the connection.
    pub max_frame_bytes: u32,
    pub author_id: AuthorId,
    pub public_key_hex: String,
    pub peer_id: Option<String>,
    pub data_dir: String,
    /// Where this daemon listens. A client can use it to reattach, and the
    /// display form is in [`Endpoint`]'s `Display` implementation.
    pub endpoint: Endpoint,
}

impl Welcome {
    /// The welcome this build's daemon sends.
    pub fn for_daemon(
        daemon_version: impl Into<String>,
        author_id: AuthorId,
        public_key_hex: impl Into<String>,
        peer_id: Option<String>,
        data_dir: impl Into<String>,
        endpoint: Endpoint,
    ) -> Self {
        Self {
            protocol: IPC_PROTOCOL.to_string(),
            daemon_version: daemon_version.into(),
            capabilities: DAEMON_CAPABILITIES
                .iter()
                .map(|capability| (*capability).to_string())
                .collect(),
            max_frame_bytes: MAX_FRAME_BYTES as u32,
            author_id,
            public_key_hex: public_key_hex.into(),
            peer_id,
            data_dir: data_dir.into(),
            endpoint,
        }
    }
}

/// A guild's policy as the daemon resolved it for this member.
///
/// `guild` is what the guild published, `client_floor` is this member's local
/// minimum, and `effective` is `guild.with_client_floor(&client_floor)`, the
/// policy actually in force. `raised_by_client` names the axes the floor
/// raised, so a frontend can say why an operation is stricter than the guild
/// alone would require. It is empty when the floor changed nothing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyView {
    pub guild: GuildPolicy,
    pub client_floor: ClientPolicyFloor,
    pub effective: GuildPolicy,
    pub raised_by_client: Vec<String>,
}

/// Network settings for one guild. Multiaddrs stay strings on this boundary so
/// the IPC crate does not depend on libp2p's types.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkOptionsDto {
    pub listen: Vec<String>,
    pub dial: Vec<String>,
    pub relay: Option<String>,
    pub upnp: bool,
    pub natpmp: bool,
    /// STUN `host:port` endpoints for local NAT classification.
    pub stun_servers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionStateDto {
    pub guild_id: GuildId,
    pub connected: bool,
    pub peer_id: Option<String>,
    pub listen_addresses: Vec<String>,
    pub external_addresses: Vec<String>,
    pub peers: Vec<PeerSnapshot>,
    /// This machine's measured NAT, once classification has run.
    pub nat: Option<NatProfileDto>,
}

/// The measured NAT behaviour, in a frontend-friendly shape.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NatProfileDto {
    /// How the NAT chooses an external mapping: `endpoint-independent`,
    /// `address-dependent`, `address-and-port-dependent` or `unknown`.
    pub mapping: String,
    /// How the NAT allocates ports: `fixed`, `incremental`, `parity`,
    /// `random` or `unknown`.
    pub allocation: String,
    /// How many observations the profile is based on.
    pub observations: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSnapshot {
    pub peer: String,
    pub author: Option<AuthorId>,
    pub connected: bool,
    pub addresses: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub guild_id: GuildId,
    pub channel_id: ChannelId,
    pub event: SignedEvent,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatusDto {
    pub version: String,
    pub pid: u32,
    pub data_dir: String,
    pub socket: String,
    pub started_at: u64,
    pub uptime_secs: u64,
    pub author_id: AuthorId,
    pub connected_guilds: Vec<GuildId>,
    /// The daemon's diagnostic log, so a user can find it after a bug.
    pub log_path: String,
}

/// What this daemon build actually compiled and selected at runtime.
///
/// The point of this report is honesty before a call: a default build uses the
/// silent null backend, so a frontend or `doctor` can say that rather than
/// discovering it from per-call audio counters, and video can say it is a
/// descriptor only instead of being reported healthy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonCapabilities {
    /// Device backends compiled into this binary, `null` first. `pipewire`
    /// appears only when the daemon was built with that feature.
    pub audio_backends_compiled: Vec<String>,
    /// The backend the configuration selects. `auto` is reported as `auto`
    /// when a live backend is compiled in, because it may silently fall back
    /// to `null` if the device or server cannot open; the per-call stats name
    /// the backend that actually started. A build with no live backend reports
    /// `null` for auto.
    pub audio_backend_selected: String,
    /// Audio codecs with a real implementation. Only `opus`; the lower voice
    /// profiles and Codec2 are not claimed.
    pub audio_codecs: Vec<String>,
    /// Media transports compiled into this binary.
    pub media_transports_compiled: Vec<String>,
    /// The transport selected by configuration, `webrtc` or `libp2p`.
    pub media_transport_selected: String,
    /// Compiled and runtime features: `notify`, `tray`, `live-audio` and
    /// `e2ee`. `live-audio` means a native device backend is compiled in, not
    /// that a call has one open.
    pub features: Vec<String>,
    /// The stable host-firewall line for the configured listen port, for
    /// example `firewall: ufw active, port 41000 blocked` or
    /// `firewall: none detected`. Older daemons do not send it.
    #[serde(default)]
    pub firewall: String,
    /// Video is a descriptor only: no capture, track, screen-share op or live
    /// codec path exists in this build.
    pub video_descriptor_only: bool,
}

/// One capture or playback device a picker can offer.
///
/// The daemon maps the audio crate's device record into this shape so a
/// frontend does not depend on the backend or its direction enum.
/// `input` and `output` are both true for a device that can do either, such as
/// the ALSA `default` hint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceDto {
    /// The name stored in the runtime selection and passed to the backend.
    pub name: String,
    /// A human-readable description for the picker.
    pub description: String,
    /// Whether the device can capture.
    pub input: bool,
    /// Whether the device can play back.
    pub output: bool,
}

/// The camera and screen capture settings the daemon applies to the next
/// capture it starts.
///
/// These are the only capture settings the current backends honour. The
/// camera asks its driver for the configured size and rate and reports what
/// the driver actually chose, because a driver may clamp to its nearest mode.
/// `screen_quality` is the encoder CRF and is validated to a fixed range so a
/// frontend cannot request a lossless or unintelligible stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoOptions {
    /// V4L2 or Media Foundation camera index passed to the capture backend.
    pub camera_index: u32,
    /// Requested camera width in pixels; even and non-zero.
    pub camera_width: u32,
    /// Requested camera height in pixels; even and non-zero.
    pub camera_height: u32,
    /// Requested camera frame rate; 1 to 120.
    pub camera_fps: u32,
    /// Try a hardware VP9 encoder before the software one. The daemon reports
    /// the encoder that actually ran through [`Op::GetVideoStatus`].
    pub hardware_accel: bool,
    /// Optional video bitrate ceiling in kbps; `0` keeps constant quality.
    pub bitrate_kbps: u32,
    /// Maximum screen capture box width; the frame preserves the source
    /// aspect and is fitted inside this box. Even and non-zero.
    pub screen_width: u32,
    /// Maximum screen capture box height; the frame preserves the source
    /// aspect and is fitted inside this box. Even and non-zero.
    pub screen_height: u32,
    /// Screen capture frame rate; must be non-zero.
    pub screen_fps: u32,
    /// Draw the mouse pointer into the screen stream.
    pub screen_cursor: bool,
    /// Encoder constant quality (CRF), from 20 (best) to 45 (smallest).
    pub screen_quality: u8,
    /// Mix the desktop monitor into the outgoing audio while screen sharing.
    /// Backed on Linux where a PulseAudio/PipeWire monitor exists; the
    /// `screen-audio` capability tells a frontend whether to offer it.
    pub screen_audio: bool,
}

/// The smallest CRF a screen capture may ask for.
pub const VIDEO_QUALITY_MIN: u8 = 20;
/// The largest CRF a screen capture may ask for.
pub const VIDEO_QUALITY_MAX: u8 = 45;

impl Default for VideoOptions {
    fn default() -> Self {
        Self {
            camera_index: 0,
            camera_width: 640,
            camera_height: 480,
            camera_fps: 30,
            hardware_accel: true,
            bitrate_kbps: 0,
            screen_width: 1920,
            screen_height: 1080,
            screen_fps: 15,
            screen_cursor: true,
            screen_quality: 35,
            screen_audio: false,
        }
    }
}

impl VideoOptions {
    /// Check values that a capture backend would otherwise refuse later.
    ///
    /// The configuration applies the same rules at load time; this is the live
    /// setter's gate so a bad picker value never reaches a capture thread.
    pub fn validate(&self) -> Result<(), String> {
        for (label, value) in [
            ("screen_width", self.screen_width),
            ("screen_height", self.screen_height),
            ("camera_width", self.camera_width),
            ("camera_height", self.camera_height),
        ] {
            if value == 0 {
                return Err(format!("{label} must be non-zero"));
            }
            if !value.is_multiple_of(2) {
                return Err(format!("{label} must be even, got {value}"));
            }
        }
        if self.camera_fps == 0 || self.camera_fps > 120 {
            return Err(format!(
                "camera_fps must be 1 to 120, got {}",
                self.camera_fps
            ));
        }
        if self.bitrate_kbps > 50_000 {
            return Err(format!(
                "bitrate_kbps must be at most 50000, got {}",
                self.bitrate_kbps
            ));
        }
        if self.screen_fps == 0 {
            return Err("screen_fps must be non-zero".to_string());
        }
        if !(VIDEO_QUALITY_MIN..=VIDEO_QUALITY_MAX).contains(&self.screen_quality) {
            return Err(format!(
                "screen_quality must be between {VIDEO_QUALITY_MIN} and {VIDEO_QUALITY_MAX}, got {}",
                self.screen_quality
            ));
        }
        Ok(())
    }
}

/// How the microphone decides whether a captured frame is sent.
///
/// This is local device state, never published to the call roster. The older
/// `push_to_talk` roster flag is still sent for the two modes that had one, so
/// a 0.4 peer keeps its existing marker.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VoiceInputMode {
    /// Send every frame while unmuted.
    #[default]
    OpenMicrophone,
    /// Send only while the push-to-talk key is held.
    PushToTalk,
    /// Send only while the speaking detector hears voice.
    VoiceActivity,
}

impl VoiceInputMode {
    /// Every mode in settings order.
    pub const ALL: [VoiceInputMode; 3] = [
        VoiceInputMode::OpenMicrophone,
        VoiceInputMode::PushToTalk,
        VoiceInputMode::VoiceActivity,
    ];

    /// The stable lowercase name stored in `voice-input.json`.
    pub const fn name(self) -> &'static str {
        match self {
            VoiceInputMode::OpenMicrophone => "open",
            VoiceInputMode::PushToTalk => "push-to-talk",
            VoiceInputMode::VoiceActivity => "voice-activity",
        }
    }

    /// Map the stable name back to a mode.
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "open" | "open-mic" | "open-microphone" => Some(VoiceInputMode::OpenMicrophone),
            "push-to-talk" | "ptt" => Some(VoiceInputMode::PushToTalk),
            "voice-activity" | "vad" => Some(VoiceInputMode::VoiceActivity),
            _ => None,
        }
    }
}

/// The local voice-input settings the daemon persists and applies to a call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceInputSettings {
    /// How the microphone decides whether a frame is sent.
    pub mode: VoiceInputMode,
    /// Voice-activity sensitivity, `0..=100`; higher opens on quieter voice.
    pub sensitivity_percent: u8,
    /// Zero frames quieter than the voice-activity threshold.
    pub noise_gate: bool,
    /// Bring quiet frames up toward the automatic gain target.
    pub agc: bool,
    /// Subtract the speaker echo from the microphone before encoding.
    pub echo_cancellation: bool,
    /// Hold F9 to silence the microphone without changing the roster flag.
    pub push_to_mute: bool,
    /// Lower every remote member while the local detector hears voice.
    pub priority_speaker: bool,
}

impl Default for VoiceInputSettings {
    fn default() -> Self {
        Self {
            mode: VoiceInputMode::OpenMicrophone,
            sensitivity_percent: 50,
            noise_gate: false,
            agc: false,
            echo_cancellation: false,
            push_to_mute: true,
            priority_speaker: false,
        }
    }
}

impl VoiceInputSettings {
    /// Reject a sensitivity the daemon cannot store.
    pub fn validate(&self) -> Result<(), String> {
        if self.sensitivity_percent > 100 {
            return Err(format!(
                "voice input sensitivity must be 0-100%, got {}",
                self.sensitivity_percent
            ));
        }
        Ok(())
    }
}

/// What a running capture actually opened.
///
/// A capture backend may clamp the requested camera mode, and a hardware
/// encoder may be unavailable, so this is the truth a frontend should show
/// instead of repeating the requested [`VideoOptions`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoStatus {
    /// The encoder that actually ran, for example `ffmpeg libvpx-vp9`.
    pub encoder: String,
    pub width: u32,
    pub height: u32,
    pub frame_rate_num: u32,
    pub frame_rate_den: u32,
}

/// A guild's sidebar: categories plus every channel with its kind resolved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelTreeDto {
    pub categories: Vec<CategoryMeta>,
    pub channels: Vec<ChannelView>,
}

pub use ovvc_core::RoleWrite;
pub use ovvc_core::{CustomEmoji, EmojiWrite};
pub use ovvc_core::{Diagnostic, ErrorClass, NotificationSettings, QuietHours};
pub use ovvc_core::{FriendEntry, FriendState, PresencePolicy, RequestPolicy, SocialSettings};
pub use ovvc_core::{ModerationAction, ModerationState};

/// Counters for the local member's audio engine in one call.
///
/// The definition lives in `ovvc-media` so the client event surface can name
/// it without the frontend SDK depending on the local daemon protocol.
pub use ovvc_control::{MediaKeySchedule, VoiceAudioStats};

/// Which capture the local video service should run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum VideoSourceKind {
    Camera,
    Screen,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Op {
    Identity,
    Status,
    ListGuilds,
    GetGuild {
        guild_id: GuildId,
    },
    CreateGuild {
        name: String,
    },
    ListChannels {
        guild_id: GuildId,
    },
    CreateChannel {
        guild_id: GuildId,
        name: String,
    },
    /// Create a channel with a kind and an optional parent category.
    CreateChannelIn {
        guild_id: GuildId,
        name: String,
        kind: ChannelKind,
        parent: Option<ChannelId>,
    },
    CreateCategory {
        guild_id: GuildId,
        name: String,
    },
    RenameChannel {
        guild_id: GuildId,
        channel_id: ChannelId,
        name: String,
    },
    MoveChannel {
        guild_id: GuildId,
        channel_id: ChannelId,
        parent: Option<ChannelId>,
    },
    /// Categories and channels for the sidebar, in display order.
    ChannelTree {
        guild_id: GuildId,
    },
    NotificationSettings,
    /// Change one preference, leaving the others as the daemon has them.
    ///
    /// These exist instead of a whole-struct save because two frontends may
    /// have read the file at different times, and a save from the older copy
    /// used to undo the other window's change.
    SetDesktopNotifications {
        enabled: bool,
    },
    SetDoNotDisturb {
        enabled: bool,
    },
    SetQuietHours {
        quiet_hours: Option<QuietHours>,
    },
    SetChannelMuted {
        channel_id: ChannelId,
        muted: bool,
    },
    SetGuildMuted {
        guild_id: GuildId,
        muted: bool,
    },
    ListMembers {
        guild_id: GuildId,
    },
    SetDisplayName {
        guild_id: GuildId,
        display_name: String,
    },
    /// Publish this identity's profile. The display name stays on
    /// `SetDisplayName`; this carries only the fields profiles added.
    SetProfile {
        guild_id: GuildId,
        about: String,
        pronouns: String,
        links: Vec<String>,
        avatar: Option<AttachmentId>,
    },
    /// One member's profile plus counts derived from the guild log.
    GetMember {
        guild_id: GuildId,
        author: AuthorId,
    },
    /// Open or reopen the direct conversation with `peer`, a member of
    /// `context`. Idempotent: both sides derive the same DM guild id.
    OpenDirectMessage {
        context: GuildId,
        peer: AuthorId,
    },
    /// Every direct conversation visible in the local store.
    ListDirectMessages,
    LeaveGuild {
        guild_id: GuildId,
    },
    History {
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: usize,
    },
    /// One page of a channel's history, walking backwards from `cursor`.
    /// `cursor = None` asks for the newest events.
    HistoryBefore {
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<SyncCursor>,
        limit: usize,
    },
    GetEvent {
        guild_id: GuildId,
        event_id: EventId,
    },
    PostMessage {
        guild_id: GuildId,
        channel_id: ChannelId,
        body: String,
    },
    PostMessageFull {
        guild_id: GuildId,
        channel_id: ChannelId,
        body: String,
        reply_to: Option<EventId>,
        mentions: Vec<AuthorId>,
    },
    /// Post a message with files attached. The blobs must already be in the
    /// daemon's store, which `PutBlob` does.
    PostMessageRich {
        guild_id: GuildId,
        channel_id: ChannelId,
        body: String,
        reply_to: Option<EventId>,
        mentions: Vec<AuthorId>,
        attachments: Vec<Attachment>,
    },
    /// Store one attachment's bytes. The daemon derives the id from the bytes
    /// themselves, so the reply names the hash the bytes were filed under and a
    /// caller can compare it with the one it announced.
    PutBlob {
        bytes: Vec<u8>,
    },
    /// Read a blob from the local store, `None` when it was never downloaded.
    GetBlob {
        hash: AttachmentId,
    },
    /// Whether a blob is already local.
    HasBlob {
        hash: AttachmentId,
    },
    /// Fetch a blob over the guild's peer network, from the local store when
    /// possible, and cache what comes back.
    FetchBlob {
        guild_id: GuildId,
        hash: AttachmentId,
    },
    EditMessage {
        guild_id: GuildId,
        target: EventId,
        body: String,
    },
    DeleteMessage {
        guild_id: GuildId,
        target: EventId,
    },
    AddReaction {
        guild_id: GuildId,
        target: EventId,
        emoji: String,
    },
    RemoveReaction {
        guild_id: GuildId,
        target: EventId,
        emoji: String,
    },
    MarkRead {
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
    },
    UnreadCounts {
        guild_id: GuildId,
    },
    Search {
        guild_id: GuildId,
        query: String,
        limit: usize,
    },
    CreateInvite {
        guild_id: GuildId,
        peers: Vec<String>,
        expires_in_secs: Option<u64>,
    },
    JoinGuild {
        invite: String,
        options: NetworkOptionsDto,
    },
    Connect {
        guild_id: GuildId,
        options: NetworkOptionsDto,
    },
    Disconnect {
        guild_id: GuildId,
    },
    ConnectionState {
        guild_id: GuildId,
    },
    Lookup {
        guild_id: GuildId,
        author: AuthorId,
    },
    SetTyping {
        guild_id: GuildId,
        channel_id: ChannelId,
        typing: bool,
    },
    SetPresence {
        guild_id: GuildId,
        status: ovvc_control::PresenceStatus,
    },
    ControlSnapshot {
        guild_id: GuildId,
        session_id: SessionId,
    },
    ControlJoin {
        guild_id: GuildId,
        session_id: SessionId,
        display_name: String,
    },
    ControlLeave {
        guild_id: GuildId,
        session_id: SessionId,
    },
    /// Join the voice call on a voice channel. The daemon signs a `VoiceJoin`
    /// on the channel's control session and starts the media master/backup
    /// election so the call has coordinators before audio flows.
    VoiceJoin {
        guild_id: GuildId,
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
    },
    /// Leave the voice call on a voice channel.
    VoiceLeave {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// Publish this identity's own audio/video flags in a call.
    SetVoiceState {
        guild_id: GuildId,
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
        speaking: bool,
        video: bool,
        screen_share: bool,
    },
    /// Tell the local audio service whether the push-to-talk key is held.
    ///
    /// This is device input, not roster state: it is not published to other
    /// members and is only meaningful while `push_to_talk` is set.
    SetPushToTalkHeld {
        guild_id: GuildId,
        channel_id: ChannelId,
        held: bool,
    },
    /// Read the current call, `None` when nobody is in it.
    VoiceSnapshot {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// Read the audio counters for the local member's call on a voice
    /// channel, `None` when this daemon has no audio service for it.
    VoiceAudio {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// Read the guild's durable policy together with the local client floor
    /// and the effective policy they resolve to.
    Policy {
        guild_id: GuildId,
    },
    ShutdownDaemon,
    /// What this daemon build compiled and selected: audio backends,
    /// transports, codecs, features and the video descriptor state.
    Capabilities,
    /// Start camera or screen capture for the local member's call.
    ///
    /// Appended after every older variant so a 9.0 client's postcard
    /// discriminant for `Policy`, `ShutdownDaemon` and `Capabilities` does not
    /// move.
    StartVideo {
        guild_id: GuildId,
        channel_id: ChannelId,
        source: VideoSourceKind,
    },
    /// Stop the local member's video capture for a call.
    StopVideo {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// List the audio devices a picker can offer, together with the devices
    /// currently selected. Appended after the video ops so no earlier variant
    /// index moves; gated by [`CAP_AUDIO_DEVICES`].
    ListAudioDevices,
    /// Choose the capture and playback devices. The daemon persists the
    /// choice and switches every live call to it; the reply is the refreshed
    /// device list, exactly as [`Op::ListAudioDevices`] would return.
    SetAudioDevices {
        capture_device: String,
        playback_device: String,
    },
    /// Start or join the one-to-one voice call in a direct-message guild.
    ///
    /// Appended after the audio device ops so no earlier variant index moves.
    /// The daemon finds or creates the `call` voice channel in the direct
    /// guild and joins it through the same path as [`Op::VoiceJoin`].
    StartDmCall {
        guild_id: GuildId,
    },
    /// Freeze the current roster as the admitted set for an existing guild.
    ///
    /// Only the guild's founder may record the marker. The reply is
    /// [`Reply::OptionalEvent`]: `Some` carries the signed marker event that
    /// was written, `None` means the roster was already adopted with the same
    /// members and nothing changed. Appended after [`Op::StartDmCall`] so no
    /// earlier variant index moves.
    AdoptRoster {
        guild_id: GuildId,
    },
    /// One page of a guild's whole event log, walking forwards from `cursor`.
    ///
    /// `cursor = None` starts at the beginning. This is not channel-scoped:
    /// channel creation, membership and message events all appear in
    /// `(lamport, event_id)` order, which is what a frontend needs to rebuild
    /// its view after a restart. Appended after [`Op::AdoptRoster`] so no
    /// earlier variant index moves; gated by [`CAP_EVENTS_AFTER`].
    EventsAfter {
        guild_id: GuildId,
        cursor: Option<SyncCursor>,
        limit: usize,
    },
    /// One page of one channel's log, walking forwards from `cursor`.
    ///
    /// `cursor = None` starts at the channel's first event. The page is
    /// ordered oldest first, so it can be appended directly to a transcript.
    /// Appended after [`Op::EventsAfter`]; gated by
    /// [`CAP_CHANNEL_EVENTS_AFTER`].
    ChannelEventsAfter {
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<SyncCursor>,
        limit: usize,
    },
    /// The stored read watermark for the local author in one channel.
    ///
    /// The cursor is the same `(lamport, event_id)` position the backwards and
    /// forwards pages use, and `SyncCursor::start()` when nothing was marked.
    /// The daemon answers for its own author only, so a frontend cannot use
    /// this to read another member's state. Appended after
    /// [`Op::ChannelEventsAfter`]; gated by [`CAP_READ_CURSOR`].
    ReadCursor {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// The effective permission bits the local author holds in one channel.
    ///
    /// Read-only and presentation-only: a channel the author cannot see still
    /// answers with that author's bits (without `VIEW_CHANNEL`), so a UI can
    /// disable a control instead of discovering the refusal on write. The
    /// reply never names another member or carries their bits. Appended after
    /// [`Op::ReadCursor`]; gated by [`CAP_PERMISSIONS`].
    Permissions {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// Open a thread under one message. Appended after [`Op::Permissions`] so
    /// no older discriminant moves; gated by [`CAP_THREADS`].
    ///
    /// The parent message must be a message in a text channel. A nested or
    /// voice/forum parent is refused by the daemon with a stable error.
    CreateThread {
        guild_id: GuildId,
        name: String,
        parent_message: EventId,
    },
    /// Threads under one parent channel, optionally narrowed to a single
    /// parent message. Appended after [`Op::CreateThread`].
    ListThreads {
        guild_id: GuildId,
        parent_channel: ChannelId,
        parent_message: Option<EventId>,
    },
    /// One durable role write: create, update, delete, assign, revoke, set an
    /// override or clear one.
    ///
    /// The daemon signs as its local identity and appends the event through
    /// the ordinary local gate, so the same `authorize()` rules, rank checks,
    /// `@everyone` restrictions and unknown-bit hygiene apply as for an
    /// imported event. A refused write returns the classed error and writes
    /// nothing.
    ///
    /// The reply is [`Reply::Event`] carrying the signed event that was
    /// written, except for [`RoleWrite::OverrideClear`], which answers
    /// [`Reply::Unit`] (the clear still writes a `ChannelOverrideCleared`
    /// event, which reaches subscribers through the event stream). Appended
    /// after [`Op::ListThreads`] so no earlier discriminant moves; gated by
    /// [`CAP_ROLE_WRITE`].
    RoleWrite {
        guild_id: GuildId,
        write: RoleWrite,
    },
    /// One durable moderation action: kick, ban, timeout or purge.
    ///
    /// The daemon signs as its local identity and appends the event through
    /// the ordinary local gate, so the same `authorize()` rules, moderation
    /// rank and ban/timeout checks apply as for an imported event. A refused
    /// action returns the classed error and writes nothing. The reply is
    /// [`Reply::Event`] carrying the signed event. Appended after
    /// [`Op::RoleWrite`] so no earlier discriminant moves; gated by
    /// [`CAP_MODERATION`].
    Moderation {
        guild_id: GuildId,
        action: ModerationAction,
    },
    /// The local author's own ban/timeout state in one guild.
    ///
    /// Only actions in force are reported: an expired ban or timeout is
    /// filtered out. The reply is [`Reply::ModerationState`]. Appended after
    /// [`Op::Moderation`] and gated by [`CAP_MODERATION`].
    ModerationState {
        guild_id: GuildId,
    },
    /// Turn the local low-bandwidth transport profile on or off.
    ///
    /// This is a device setting, not a guild policy: it changes the frames this
    /// daemon sends (coalescing and response compression) and caps media for
    /// calls it starts. Appended after [`Op::ModerationState`] so no older
    /// discriminant moves; gated by [`CAP_LOW_BANDWIDTH`]. The reply is
    /// [`Reply::Unit`]. A profile that uses `signatures = "ed25519"` must still
    /// be set in the configuration file and takes effect on the next daemon
    /// start, so this op can never cause a silent signature downgrade.
    SetLowBandwidth {
        enabled: bool,
    },
    /// One durable custom-emoji write: create an emoji or sticker, or delete
    /// one by name.
    ///
    /// The daemon signs as its local identity and appends the event through
    /// the ordinary local gate, so the same `MANAGE_EXPRESSIONS` rule applies
    /// as for an imported event. A refused write returns the classed error and
    /// writes nothing; a successful write answers [`Reply::Event`]. Appended
    /// after [`Op::SetLowBandwidth`] so no earlier discriminant moves; gated by
    /// [`CAP_EMOJI`].
    EmojiWrite {
        guild_id: GuildId,
        write: EmojiWrite,
    },
    /// Every live custom emoji and sticker in one guild, in name order.
    ///
    /// Answers [`Reply::Emojis`]. Appended after [`Op::EmojiWrite`] and gated
    /// by [`CAP_EMOJI`].
    EmojiList {
        guild_id: GuildId,
    },
    /// Read the camera and screen capture settings the daemon will apply to
    /// the next capture. Answers [`Reply::VideoOptions`]. Appended after
    /// [`Op::EmojiList`] so no older discriminant moves; gated by
    /// [`CAP_VIDEO_OPTIONS`].
    GetVideoOptions,
    /// Change the camera and screen capture settings.
    ///
    /// A running capture is stopped and restarted with the new settings when
    /// its source is affected, and the reply echoes the values that are now in
    /// force. Appended after [`Op::GetVideoOptions`] so no older discriminant
    /// moves; gated by [`CAP_VIDEO_OPTIONS`].
    SetVideoOptions {
        options: VideoOptions,
    },
    /// Every relationship the local graph holds, sorted by author. Appended
    /// after [`Op::SetVideoOptions`] so no older discriminant moves; gated by
    /// [`CAP_SOCIAL`].
    ListFriends,
    /// The local privacy settings. Answers [`Reply::SocialSettings`]. Appended
    /// after [`Op::ListFriends`] and gated by [`CAP_SOCIAL`].
    GetSocialSettings,
    /// Replace the local privacy settings. The daemon validates and persists
    /// them before answering with the settings now in force. Appended after
    /// [`Op::GetSocialSettings`] and gated by [`CAP_SOCIAL`].
    SetSocialSettings {
        settings: SocialSettings,
    },
    /// Append a signed `FriendRequested` to `guild_id` and answer
    /// [`Reply::Event`]. The peer must be a member of `guild_id`, and the
    /// refreshed list reaches a frontend as [`DaemonEvent::FriendsChanged`].
    /// Appended after [`Op::SetSocialSettings`] and gated by [`CAP_SOCIAL`].
    SendFriendRequest {
        guild_id: GuildId,
        peer: AuthorId,
    },
    /// Append a signed `FriendResponded` to `guild_id` and answer
    /// [`Reply::Event`]. Appended after [`Op::SendFriendRequest`] and gated by
    /// [`CAP_SOCIAL`].
    RespondFriendRequest {
        guild_id: GuildId,
        peer: AuthorId,
        accepted: bool,
    },
    /// Add `peer` to the local block list and answer the refreshed list.
    /// Appended after [`Op::RespondFriendRequest`] and gated by
    /// [`CAP_SOCIAL`].
    BlockPeer {
        peer: AuthorId,
    },
    /// Remove `peer` from the local block list and answer the refreshed list.
    /// Appended after [`Op::BlockPeer`] and gated by [`CAP_SOCIAL`].
    UnblockPeer {
        peer: AuthorId,
    },
    /// Leave a commune if still a member, then delete its local event log,
    /// index shard and metadata on this device. Other members keep their
    /// copies. Appended after [`Op::UnblockPeer`] and gated by
    /// [`CAP_COMMUNE_DELETE`].
    DeleteGuild {
        guild_id: GuildId,
    },
    /// Set the master output gain for the local member's call, as a
    /// percentage of unity (`0..=200`). Appended after [`Op::DeleteGuild`] and
    /// gated by [`CAP_VOICE_AUDIO`]. The caller's own mix is adjusted; the
    /// value is not published to the roster.
    SetOutputVolume {
        guild_id: GuildId,
        channel_id: ChannelId,
        volume_percent: u16,
    },
    /// Set one remote author's playback gain in the local member's call, as a
    /// percentage of unity (`0..=200`). Appended after [`Op::SetOutputVolume`]
    /// and gated by [`CAP_VOICE_AUDIO`]. It scales only that member's frames
    /// in the mix; it is never published to the roster.
    SetUserVolume {
        guild_id: GuildId,
        channel_id: ChannelId,
        author: AuthorId,
        volume_percent: u16,
    },
    /// Turn the local microphone loopback test on or off for a call. Appended
    /// after [`Op::SetUserVolume`] and gated by [`CAP_VOICE_AUDIO`]. While on,
    /// the daemon plays the microphone back through the speaker, keeps the
    /// network path silent and suppresses remote playback.
    SetMicTest {
        guild_id: GuildId,
        channel_id: ChannelId,
        enabled: bool,
    },
    /// Read the persisted voice-input settings. Answers
    /// [`Reply::VoiceInput`]. Appended after [`Op::SetMicTest`] and gated by
    /// [`CAP_VOICE_INPUT`].
    GetVoiceInput,
    /// Replace the persisted voice-input settings and apply them to the
    /// running call, if any. Answers [`Reply::VoiceInput`] with the values now
    /// in force. Appended after [`Op::GetVoiceInput`] and gated by
    /// [`CAP_VOICE_INPUT`].
    SetVoiceInput {
        settings: VoiceInputSettings,
    },
    /// Read what a running capture actually opened, `None` when this daemon
    /// has no capture for the call. Answers [`Reply::VideoStatus`]. Appended
    /// after [`Op::SetVoiceInput`] and gated by [`CAP_VIDEO_OPTIONS`].
    GetVideoStatus {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    /// Tell the local audio service whether the push-to-mute key is held.
    ///
    /// This is device input, not roster state: it never changes the published
    /// mute flag. Appended after [`Op::GetVideoStatus`] and gated by
    /// [`CAP_VOICE_INPUT`].
    SetPushToMuteHeld {
        guild_id: GuildId,
        channel_id: ChannelId,
        held: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Reply {
    Unit,
    Identity {
        author_id: AuthorId,
        public_key_hex: String,
        peer_id: Option<String>,
    },
    Status(DaemonStatusDto),
    Guilds(Vec<GuildMeta>),
    Guild(Option<GuildMeta>),
    GuildCreated(GuildMeta),
    Channels(Vec<ChannelMeta>),
    Channel(ChannelMeta),
    ChannelTree(ChannelTreeDto),
    Category(CategoryMeta),
    NotificationSettings(NotificationSettings),
    Members(Vec<MemberInfo>),
    Event(SignedEvent),
    Events(Vec<SignedEvent>),
    HistoryPage(EventPage),
    OptionalEvent(Option<SignedEvent>),
    Invite(Invite),
    Connection(ConnectionStateDto),
    Peers(Vec<PeerSnapshot>),
    Unread(HashMap<ChannelId, usize>),
    BlobId(AttachmentId),
    Blob(Option<Vec<u8>>),
    Bool(bool),
    Search(Vec<SearchHit>),
    Control(ControlSnapshot),
    /// A voice call after the requested change, `None` when the call no
    /// longer has any member.
    Voice(Option<ovvc_control::VoiceSnapshot>),
    /// The local audio counters after the requested change, `None` when no
    /// audio service is running for that call.
    VoiceAudio(Option<VoiceAudioStats>),
    /// One member's profile and derived activity.
    Member(MemberProfile),
    /// Direct conversations, newest first.
    DirectMessages(Vec<DirectConversation>),
    /// The guild policy read model for one guild.
    Policy(PolicyView),
    /// The runtime capability report; see [`Op::Capabilities`].
    Capabilities(DaemonCapabilities),
    /// The devices a picker can offer and the current capture and playback
    /// choices. Both audio device ops return this, so a setter reply also
    /// refreshes the picker state. Appended after [`Reply::Capabilities`].
    AudioDevices {
        devices: Vec<AudioDeviceDto>,
        capture_device: String,
        playback_device: String,
    },
    /// The direct-message call channel and its snapshot after
    /// [`Op::StartDmCall`]. Appended after [`Reply::AudioDevices`].
    DmCall {
        channel_id: ChannelId,
        snapshot: ovvc_control::VoiceSnapshot,
    },
    /// The stored read watermark from [`Op::ReadCursor`].
    ///
    /// `cursor` is `SyncCursor::start()` when nothing was marked. Appended
    /// after [`Reply::DmCall`].
    ReadCursor {
        cursor: SyncCursor,
    },
    /// The local author's effective permission bits from [`Op::Permissions`].
    ///
    /// The founder and an administrator answer `u64::MAX`, so a caller must
    /// test `bits & BIT != 0` rather than compare against a mask. Appended
    /// after [`Reply::ReadCursor`].
    Permissions {
        bits: u64,
    },
    /// Threads in one parent channel, from [`Op::ListThreads`]. Appended after
    /// [`Reply::Permissions`]; an older daemon never sends it.
    Threads(Vec<ThreadView>),
    /// The local author's own active ban/timeout state, from
    /// [`Op::ModerationState`]. Appended after [`Reply::Threads`]; an older
    /// daemon never sends it.
    ModerationState(ModerationState),
    /// Every live custom emoji and sticker, from [`Op::EmojiList`]. Appended
    /// after [`Reply::ModerationState`]; an older daemon never sends it.
    Emojis(Vec<CustomEmoji>),
    /// The camera and screen capture settings in force, from
    /// [`Op::GetVideoOptions`] and [`Op::SetVideoOptions`]. Appended after
    /// [`Reply::Emojis`]; an older daemon never sends it.
    VideoOptions(VideoOptions),
    /// Every relationship the local graph holds, from [`Op::ListFriends`] and
    /// as the answer to every friend write. Appended after
    /// [`Reply::VideoOptions`]; an older daemon never sends it.
    Friends(Vec<FriendEntry>),
    /// The local privacy settings, from [`Op::GetSocialSettings`] and
    /// [`Op::SetSocialSettings`]. Appended after [`Reply::Friends`].
    SocialSettings(SocialSettings),
    /// The local voice-input settings in force, from [`Op::GetVoiceInput`] and
    /// [`Op::SetVoiceInput`]. Appended after [`Reply::SocialSettings`].
    VoiceInput(VoiceInputSettings),
    /// What a running capture actually opened, from [`Op::GetVideoStatus`].
    /// Appended after [`Reply::VoiceInput`].
    VideoStatus(Option<VideoStatus>),
}

/// Why a remote message was raised to the frontends as a notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotificationReason {
    /// The message names the local author, either in `MessageV2::mentions` or
    /// through an `@name` token resolved against the guild roster.
    Mention,
    /// The message replies to a message the local author wrote.
    Reply,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum DaemonEvent {
    Connected {
        daemon_version: String,
        author_id: AuthorId,
    },
    Disconnected {
        reason: String,
    },
    Listening {
        guild_id: GuildId,
        address: String,
    },
    ExternalAddr {
        guild_id: GuildId,
        address: String,
    },
    ExternalAddrRemoved {
        guild_id: GuildId,
        address: String,
    },
    PeerConnected {
        guild_id: GuildId,
        peer: String,
        author: Option<AuthorId>,
    },
    PeerDisconnected {
        guild_id: GuildId,
        peer: String,
        author: Option<AuthorId>,
    },
    Synced {
        guild_id: GuildId,
        peer: String,
    },
    HolePunch {
        guild_id: GuildId,
        peer: String,
        success: bool,
    },
    Event {
        guild_id: GuildId,
        event: SignedEvent,
        local: bool,
    },
    /// A remote message that mentions the local author or replies to one of
    /// their messages. The daemon deduplicates by `event_id`, so a resync that
    /// re-imports the same event does not notify twice.
    Notification {
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
        author: AuthorId,
        body: String,
        reason: NotificationReason,
    },
    Control {
        guild_id: GuildId,
        session_id: SessionId,
        frame: ControlFrame,
    },
    ControlState {
        guild_id: GuildId,
        snapshot: ControlSnapshot,
    },
    /// A voice call changed. `snapshot` is the call after the change; it is
    /// `Some` even when the last member left, so a frontend can clear the
    /// channel's call state.
    Voice {
        guild_id: GuildId,
        channel_id: ChannelId,
        change: ovvc_control::VoiceChange,
        snapshot: Option<ovvc_control::VoiceSnapshot>,
    },
    /// The local audio engine's counters for a call, sampled once a second
    /// while the service runs.
    VoiceAudio {
        guild_id: GuildId,
        channel_id: ChannelId,
        stats: VoiceAudioStats,
    },
    Typing {
        guild_id: GuildId,
        channel_id: ChannelId,
        author: AuthorId,
        until_ms: u64,
    },
    TypingEnded {
        guild_id: GuildId,
        channel_id: ChannelId,
        author: AuthorId,
    },
    Presence {
        guild_id: GuildId,
        author: AuthorId,
        status: ovvc_control::PresenceStatus,
    },
    /// A legacy, unclassified error from an older daemon. This build reports
    /// [`DaemonEvent::Diagnostic`] instead, because the class has to be decided
    /// where the error is known rather than guessed from its text in a UI.
    Error {
        guild_id: Option<GuildId>,
        message: String,
    },
    /// A classified diagnostic with its daemon log path.
    ///
    /// `Diagnostic::class` separates an expected transport condition from a
    /// bug, a security rejection and a user error, so a frontend can colour and
    /// retain each one appropriately.
    Diagnostic(Diagnostic),
    /// One complete encoded camera or screen access unit for a call.
    ///
    /// The payload is a VP9 (the default) or AV1 access unit. A frontend
    /// feeds it to a decoder and starts a decoder only on a `keyframe` unit. The event is only sent to
    /// clients that advertise [`CAP_VIDEO`].
    VideoFrame {
        guild_id: GuildId,
        channel_id: ChannelId,
        author: AuthorId,
        source: VideoSourceKind,
        timestamp_ms: u64,
        width: u32,
        height: u32,
        keyframe: bool,
        payload: Vec<u8>,
    },
    /// This connection's forwarder fell behind the daemon's event ring and the
    /// daemon dropped `skipped` events before it could write them.
    ///
    /// The loss happens between the daemon's broadcast and this connection's
    /// socket, so the frontend cannot observe it on its own receiver. A
    /// frontend that receives this must reload its history and control state
    /// from storage instead of trusting the incremental events it did get.
    /// Lags that a frontend can detect itself (its local receiver reports
    /// `Lagged`) already have their own resync path and are not signalled
    /// twice.
    Resync {
        skipped: u64,
    },
    /// The local friend graph changed. `friends` is the refreshed list, so a
    /// frontend can replace its view without a second request. Sent whenever a
    /// signed friend event is folded (a local echo or a remote one) and when a
    /// local block changes the list. Appended after [`DaemonEvent::Resync`];
    /// only sent to clients that advertise [`CAP_SOCIAL`].
    FriendsChanged {
        friends: Vec<FriendEntry>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Frame {
    Hello(Hello),
    Welcome(Welcome),
    /// The daemon refused the handshake. It names the protocol it was
    /// answering and gives a human-readable reason, then closes the
    /// connection, so a client records this as the connection error instead of
    /// retrying against a daemon it cannot talk to.
    Rejected {
        protocol: String,
        reason: String,
    },
    Request {
        id: u64,
        op: Op,
    },
    Response {
        id: u64,
        result: std::result::Result<Reply, IpcError>,
    },
    Event(DaemonEvent),
    Ping(u64),
    Pong(u64),
    Goodbye,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorKind {
    NotFound,
    InvalidInput,
    InvalidSignature,
    Network,
    Timeout,
    NotConnected,
    Unsupported,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcError {
    pub kind: ErrorKind,
    pub message: String,
}

impl IpcError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotFound, message)
    }

    pub fn invalid(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::InvalidInput, message)
    }

    pub fn network(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Network, message)
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Timeout, message)
    }

    pub fn not_connected(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::NotConnected, message)
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unsupported, message)
    }

    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Internal, message)
    }
}

impl std::fmt::Display for IpcError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

impl std::error::Error for IpcError {}

/// The taxonomy class for a wire error kind.
///
/// A frontend never has to match on error text: a daemon that knows the cause
/// sets the kind, and this one function turns it into the displayed class.
pub fn classify_error_kind(kind: ErrorKind) -> ErrorClass {
    match kind {
        ErrorKind::NotFound | ErrorKind::InvalidInput | ErrorKind::Unsupported => ErrorClass::User,
        ErrorKind::InvalidSignature => ErrorClass::Security,
        ErrorKind::Network | ErrorKind::Timeout | ErrorKind::NotConnected => {
            ErrorClass::Operational
        }
        ErrorKind::Internal => ErrorClass::Bug,
    }
}

impl IpcError {
    /// The taxonomy class for this error.
    pub fn class(&self) -> ErrorClass {
        classify_error_kind(self.kind)
    }
}

impl From<std::io::Error> for IpcError {
    fn from(error: std::io::Error) -> Self {
        Self::new(ErrorKind::Internal, error.to_string())
    }
}

impl From<ovvc_core::CoreError> for IpcError {
    fn from(error: ovvc_core::CoreError) -> Self {
        use ovvc_core::CoreError;
        let kind = match &error {
            CoreError::NotFound(_) => ErrorKind::NotFound,
            CoreError::InvalidInput(_) | CoreError::InvalidId(_) => ErrorKind::InvalidInput,
            CoreError::InvalidSignature | CoreError::Signature(_) => ErrorKind::InvalidSignature,
            CoreError::Io(_) => ErrorKind::Internal,
            _ => ErrorKind::Internal,
        };
        Self::new(kind, error.to_string())
    }
}

/// What the client last learned about its connection to the daemon.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConnectionState {
    pub connected: bool,
    pub daemon: Option<Welcome>,
    /// The daemon's advertised capability names, empty until a handshake
    /// completes. Kept here as well as in `daemon` so a caller can check
    /// support without unwrapping the welcome.
    pub capabilities: Vec<String>,
    /// The daemon's advertised frame cap, `0` until a handshake completes.
    pub max_frame_bytes: u32,
    pub last_error: Option<String>,
    pub reconnect_attempts: u32,
    /// The daemon gave a definitive answer that retrying this process cannot
    /// change, such as a rejected handshake or a protocol major mismatch.
    /// `wait_connected` fails immediately with `last_error` instead of waiting
    /// for the timeout, and the supervisor stops reconnecting.
    pub terminal: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovvc_core::CoreError;

    fn roundtrip<T>(value: &T) -> T
    where
        T: serde::Serialize + for<'de> serde::Deserialize<'de>,
    {
        postcard::from_bytes(&postcard::to_allocvec(value).unwrap()).unwrap()
    }

    #[test]
    fn unknown_capability_names_are_reported() {
        let hello = Hello::with_capabilities("tui", &[CAP_VOICE, CAP_POLICY]);
        assert!(unknown_capabilities(&hello.capabilities, CLIENT_CAPABILITIES).is_empty());

        let typo = Hello::with_capabilities("tui", &["voice_audio"]);
        assert_eq!(
            unknown_capabilities(&typo.capabilities, CLIENT_CAPABILITIES),
            vec!["voice_audio"]
        );
    }

    #[test]
    fn hello_carries_the_protocol_and_package_versions() {
        let hello = Hello::new("frontend");
        assert_eq!(hello.protocol, IPC_PROTOCOL);
        assert_eq!(hello.client_name, "frontend");
        assert_eq!(hello.client_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(
            hello.capabilities,
            CLIENT_CAPABILITIES
                .iter()
                .map(|capability| (*capability).to_string())
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn hello_capabilities_can_be_narrowed() {
        let hello = Hello::with_capabilities("headless", &[CAP_POLICY, CAP_DM]);
        assert_eq!(hello.protocol, IPC_PROTOCOL);
        assert_eq!(hello.capabilities, vec![CAP_POLICY, CAP_DM]);
    }

    #[test]
    fn welcome_for_daemon_advertises_the_registry_and_frame_cap() {
        let welcome = Welcome::for_daemon(
            "0.1.0",
            AuthorId([7u8; 32]),
            "00",
            None,
            "/tmp/ovvc",
            Endpoint::Unix("/tmp/ovvc/daemon.sock".into()),
        );
        assert_eq!(welcome.protocol, IPC_PROTOCOL);
        assert_eq!(
            welcome.capabilities,
            DAEMON_CAPABILITIES
                .iter()
                .map(|capability| (*capability).to_string())
                .collect::<Vec<_>>()
        );
        assert_eq!(welcome.max_frame_bytes as usize, MAX_FRAME_BYTES);
        assert!(welcome.max_frame_bytes > MAX_HANDSHAKE_BYTES as u32);
    }

    #[test]
    fn the_current_wire_shape_is_fenced_from_every_older_major() {
        assert_eq!(IPC_PROTOCOL, "0.5");
        assert_eq!(IPC_VERSION, 5);
        assert_eq!(protocol_major(IPC_PROTOCOL), Some(0));
        // The 0.5 line is a fresh baseline: every 11.x peer is fenced at the
        // handshake, and so is every older major.
        for older in [
            "11.13", "11.12", "11.11", "11.9", "11.0", "10.5", "10.0", "9.5", "9.4", "9.3", "9.0",
            "8.0", "7.0", "6.0", "5.0", "4.0", "3.1", "2.0", "1.0",
        ] {
            assert_ne!(
                protocol_major(older),
                protocol_major(IPC_PROTOCOL),
                "{older} must be fenced"
            );
        }
        // A 0.5 client and a 0.6 daemon share a major and keep talking.
        assert_eq!(protocol_major("0.6"), protocol_major(IPC_PROTOCOL));
    }

    #[test]
    fn the_wire_version_tracks_the_build_version() {
        assert_eq!(
            IPC_PROTOCOL,
            concat!(
                env!("CARGO_PKG_VERSION_MAJOR"),
                ".",
                env!("CARGO_PKG_VERSION_MINOR")
            )
        );
        let major: u16 = env!("CARGO_PKG_VERSION_MAJOR").parse().expect("major");
        let minor: u16 = env!("CARGO_PKG_VERSION_MINOR").parse().expect("minor");
        assert_eq!(IPC_VERSION, major * 10 + minor);
    }

    #[test]
    fn the_audio_device_ops_and_reply_roundtrip() {
        let request = Op::ListAudioDevices;
        assert_eq!(roundtrip(&request), request);

        let set = Op::SetAudioDevices {
            capture_device: "plughw:1,0".to_string(),
            playback_device: "default".to_string(),
        };
        assert_eq!(roundtrip(&set), set);

        let reply = Reply::AudioDevices {
            devices: vec![
                AudioDeviceDto {
                    name: "default".to_string(),
                    description: "Default device".to_string(),
                    input: true,
                    output: true,
                },
                AudioDeviceDto {
                    name: "plughw:0,0".to_string(),
                    description: "Built-in audio".to_string(),
                    input: false,
                    output: true,
                },
            ],
            capture_device: "default".to_string(),
            playback_device: "plughw:0,0".to_string(),
        };
        assert_eq!(roundtrip(&reply), reply);
    }

    #[test]
    fn the_audio_devices_capability_is_advertised_by_the_daemon() {
        assert!(DAEMON_CAPABILITIES.contains(&CAP_AUDIO_DEVICES));
        let welcome = Welcome::for_daemon(
            "0.1.0",
            AuthorId([1u8; 32]),
            "00",
            None,
            "/d",
            Endpoint::Unix("/s".into()),
        );
        assert!(
            welcome
                .capabilities
                .iter()
                .any(|name| name == CAP_AUDIO_DEVICES)
        );
    }

    #[test]
    fn the_pq_hybrid_capability_is_advertised_by_the_daemon() {
        assert!(DAEMON_CAPABILITIES.contains(&CAP_PQ_HYBRID));
        let welcome = Welcome::for_daemon(
            "0.1.0",
            AuthorId([1u8; 32]),
            "00",
            None,
            "/d",
            Endpoint::Unix("/s".into()),
        );
        assert!(
            welcome
                .capabilities
                .iter()
                .any(|name| name == CAP_PQ_HYBRID)
        );
    }

    #[test]
    fn every_wire_error_kind_maps_to_one_taxonomy_class() {
        let table = [
            (ErrorKind::NotFound, ErrorClass::User),
            (ErrorKind::InvalidInput, ErrorClass::User),
            (ErrorKind::Unsupported, ErrorClass::User),
            (ErrorKind::InvalidSignature, ErrorClass::Security),
            (ErrorKind::Network, ErrorClass::Operational),
            (ErrorKind::Timeout, ErrorClass::Operational),
            (ErrorKind::NotConnected, ErrorClass::Operational),
            (ErrorKind::Internal, ErrorClass::Bug),
        ];
        // The table covers every variant, so a new error kind must be added
        // here and to `classify_error_kind` together.
        for (kind, expected) in table {
            assert_eq!(classify_error_kind(kind), expected, "{kind:?}");
            assert_eq!(IpcError::new(kind, "x").class(), expected);
        }
    }

    #[test]
    fn a_diagnostic_event_and_status_log_path_roundtrip() {
        let diagnostic = Diagnostic::bug("impossible state")
            .with_guild(Some(GuildId([9u8; 32])))
            .with_context("test")
            .with_log_path("/tmp/ovvc/daemon.log")
            .with_hint("report this bug");
        let event = DaemonEvent::Diagnostic(diagnostic.clone());
        assert_eq!(roundtrip(&event), event);
        assert_eq!(diagnostic.class, ErrorClass::Bug);

        let status = DaemonStatusDto {
            version: "0.1.0".to_string(),
            pid: 7,
            data_dir: "/tmp/ovvc".to_string(),
            socket: "/tmp/ovvc.sock".to_string(),
            started_at: 1,
            uptime_secs: 2,
            author_id: AuthorId([1u8; 32]),
            connected_guilds: vec![GuildId([2u8; 32])],
            log_path: "/tmp/ovvc/daemon.log".to_string(),
        };
        assert_eq!(
            roundtrip(&Reply::Status(status.clone())),
            Reply::Status(status)
        );
    }

    #[test]
    fn the_runtime_capability_report_roundtrips() {
        let caps = DaemonCapabilities {
            audio_backends_compiled: vec!["null".to_string(), "pipewire".to_string()],
            audio_backend_selected: "pipewire".to_string(),
            audio_codecs: vec!["opus".to_string()],
            media_transports_compiled: vec!["webrtc".to_string(), "libp2p".to_string()],
            media_transport_selected: "webrtc".to_string(),
            features: vec![
                "notify".to_string(),
                "tray".to_string(),
                "live-audio".to_string(),
                "e2ee".to_string(),
            ],
            firewall: "firewall: none detected".to_string(),
            video_descriptor_only: true,
        };
        assert_eq!(roundtrip(&Op::Capabilities), Op::Capabilities);
        assert_eq!(
            roundtrip(&Reply::Capabilities(caps.clone())),
            Reply::Capabilities(caps)
        );
    }

    #[test]
    fn the_capability_name_is_advertised_by_the_daemon_only() {
        // A new client must still be accepted by an older daemon, which
        // rejects unknown client capability names, so `capabilities` is not
        // in the client registry.
        assert!(DAEMON_CAPABILITIES.contains(&CAP_CAPABILITIES));
        assert!(!CLIENT_CAPABILITIES.contains(&CAP_CAPABILITIES));
        let welcome = Welcome::for_daemon(
            "0.1.0",
            AuthorId([1u8; 32]),
            "00",
            None,
            "/d",
            Endpoint::Unix("/s".into()),
        );
        assert!(
            welcome
                .capabilities
                .iter()
                .any(|name| name == CAP_CAPABILITIES)
        );
    }

    #[test]
    fn protocol_major_accepts_a_tagged_pair_only() {
        assert_eq!(protocol_major("1.0"), Some(1));
        assert_eq!(protocol_major("1.7"), Some(1));
        assert_eq!(protocol_major("2.0"), Some(2));
        assert_eq!(protocol_major("1"), None);
        assert_eq!(protocol_major("1."), None);
        assert_eq!(protocol_major(".0"), None);
        assert_eq!(protocol_major("1.0.1"), None);
        assert_eq!(protocol_major("one.zero"), None);
        assert_eq!(protocol_major("+1.0"), None);
        assert_eq!(protocol_major("1.-0"), None);
        assert_eq!(protocol_major(""), None);
    }

    #[test]
    fn capability_checks_require_every_named_capability() {
        let have = vec![CAP_POLICY.to_string(), CAP_DM.to_string()];
        assert!(capabilities_ok(&have, &[CAP_POLICY]));
        assert!(capabilities_ok(&have, &[CAP_POLICY, CAP_DM]));
        assert!(capabilities_ok(&have, &[]));
        assert!(!capabilities_ok(&have, &[CAP_VOICE]));
        assert!(!capabilities_ok(&[], &[CAP_POLICY]));
        // Exact matching: a prefix is not the capability.
        assert!(!capabilities_ok(&have, &["pol"]));
    }

    #[test]
    fn the_policy_read_model_roundtrips_with_its_ops() {
        let guild = GuildPolicy::standard();
        let client_floor = ClientPolicyFloor {
            transport: Some(ovvc_core::TransportPolicy::Tor),
            ..ClientPolicyFloor::default()
        };
        let view = PolicyView {
            effective: guild.with_client_floor(&client_floor),
            guild,
            client_floor,
            raised_by_client: vec!["transport".to_string()],
        };
        assert_eq!(roundtrip(&view), view);
        assert_eq!(roundtrip(&Reply::Policy(view.clone())), Reply::Policy(view));

        let op = Op::Policy {
            guild_id: GuildId([4u8; 32]),
        };
        assert_eq!(roundtrip(&op), op);
    }

    #[test]
    fn a_control_snapshot_roundtrips_after_the_shape_change() {
        use ovvc_control::{ControlSession, ElectionConfig};

        let guild = GuildId([4u8; 32]);
        let snapshot = ControlSession::new(
            guild,
            SessionId::for_guild(guild),
            ElectionConfig::default(),
            [],
        )
        .snapshot(0);

        let reply = Reply::Control(snapshot.clone());
        assert_eq!(roundtrip(&reply), reply);
        let event = DaemonEvent::ControlState {
            guild_id: guild,
            snapshot,
        };
        assert_eq!(roundtrip(&event), event);
    }

    #[test]
    fn a_rejected_handshake_roundtrips() {
        let frame = Frame::Rejected {
            protocol: "1.0".to_string(),
            reason: "missing capability policy".to_string(),
        };
        assert_eq!(roundtrip(&frame), frame);
    }

    #[test]
    fn errors_expose_their_kind_and_message() {
        let cases = [
            (IpcError::not_found("missing"), ErrorKind::NotFound),
            (IpcError::invalid("bad"), ErrorKind::InvalidInput),
            (IpcError::network("offline"), ErrorKind::Network),
            (IpcError::timeout("slow"), ErrorKind::Timeout),
            (IpcError::not_connected("gone"), ErrorKind::NotConnected),
            (IpcError::unsupported("no"), ErrorKind::Unsupported),
            (IpcError::internal("bug"), ErrorKind::Internal),
            (
                IpcError::new(ErrorKind::InvalidSignature, "sig"),
                ErrorKind::InvalidSignature,
            ),
        ];
        for (error, kind) in cases {
            assert_eq!(error.kind, kind);
            assert_eq!(error.to_string(), error.message);
        }
    }

    #[test]
    fn io_errors_become_internal_errors() {
        let error: IpcError = std::io::Error::other("disk").into();
        assert_eq!(error.kind, ErrorKind::Internal);
        assert!(error.message.contains("disk"));
    }

    #[test]
    fn core_errors_map_to_the_wire_kind() {
        let cases = [
            (
                CoreError::NotFound("guild".to_string()),
                ErrorKind::NotFound,
            ),
            (
                CoreError::InvalidInput("bad".to_string()),
                ErrorKind::InvalidInput,
            ),
            (
                CoreError::InvalidId("id".to_string()),
                ErrorKind::InvalidInput,
            ),
            (CoreError::InvalidSignature, ErrorKind::InvalidSignature),
            (CoreError::InvalidEventId, ErrorKind::Internal),
            (CoreError::EventTooLarge(9), ErrorKind::Internal),
            (CoreError::Backend("db".to_string()), ErrorKind::Internal),
        ];
        for (core, kind) in cases {
            let error: IpcError = core.into();
            assert_eq!(error.kind, kind);
        }
        let io: IpcError = CoreError::Io(std::io::Error::other("io")).into();
        assert_eq!(io.kind, ErrorKind::Internal);
    }

    #[test]
    fn connection_state_starts_disconnected() {
        let state = ConnectionState::default();
        assert!(!state.connected);
        assert!(state.daemon.is_none());
        assert!(state.capabilities.is_empty());
        assert_eq!(state.max_frame_bytes, 0);
        assert!(state.last_error.is_none());
        assert_eq!(state.reconnect_attempts, 0);
    }

    #[test]
    fn a_connection_state_with_a_nat_profile_roundtrips() {
        let dto = ConnectionStateDto {
            guild_id: GuildId([1; 32]),
            connected: true,
            peer_id: Some("12D3KooWexample".to_string()),
            listen_addresses: vec!["/ip4/0.0.0.0/tcp/41000".to_string()],
            external_addresses: Vec::new(),
            peers: Vec::new(),
            nat: Some(NatProfileDto {
                mapping: "endpoint-independent".to_string(),
                allocation: "incremental".to_string(),
                observations: 3,
            }),
        };
        assert_eq!(roundtrip(&dto), dto);
    }

    #[test]
    fn frames_roundtrip_with_requests_and_results() {
        let hello = Frame::Hello(Hello::new(CLIENT_NAME));
        assert_eq!(roundtrip(&hello), hello);

        let request = Frame::Request {
            id: 7,
            op: Op::GetGuild {
                guild_id: GuildId([1u8; 32]),
            },
        };
        assert_eq!(roundtrip(&request), request);

        let response = Frame::Response {
            id: 8,
            result: Err(IpcError::not_connected("daemon down")),
        };
        assert_eq!(roundtrip(&response), response);

        let ok = Frame::Response {
            id: 9,
            result: Ok(Reply::Bool(true)),
        };
        assert_eq!(roundtrip(&ok), ok);
    }

    #[test]
    fn ops_with_optional_and_collection_fields_roundtrip() {
        let ops = vec![
            Op::Status,
            Op::CreateChannelIn {
                guild_id: GuildId([2u8; 32]),
                name: "voice".to_string(),
                kind: ChannelKind::Voice,
                parent: Some(ChannelId([3u8; 16])),
            },
            Op::MoveChannel {
                guild_id: GuildId([2u8; 32]),
                channel_id: ChannelId([3u8; 16]),
                parent: None,
            },
            Op::PutBlob {
                bytes: vec![1, 2, 3],
            },
            Op::SetProfile {
                guild_id: GuildId([2u8; 32]),
                about: "hi".to_string(),
                pronouns: "they".to_string(),
                links: vec!["https://example.com".to_string()],
                avatar: None,
            },
        ];
        for op in ops {
            assert_eq!(roundtrip(&op), op);
        }
    }

    #[test]
    fn the_audio_profile_fields_are_in_the_current_protocol() {
        assert_eq!(IPC_PROTOCOL, "0.5");
        assert_eq!(IPC_VERSION, 5);
    }

    #[test]
    fn the_voice_input_ops_roundtrip() {
        let settings = VoiceInputSettings {
            mode: VoiceInputMode::VoiceActivity,
            sensitivity_percent: 70,
            noise_gate: true,
            agc: true,
            echo_cancellation: true,
            push_to_mute: false,
            priority_speaker: true,
        };
        let get = Op::GetVoiceInput;
        assert_eq!(roundtrip(&get), get);
        let set = Op::SetVoiceInput {
            settings: settings.clone(),
        };
        assert_eq!(roundtrip(&set), set);
        let reply = Reply::VoiceInput(settings.clone());
        assert_eq!(roundtrip(&reply), reply);
        assert_eq!(settings.validate(), Ok(()));
    }

    #[test]
    fn voice_input_mode_names_round_trip() {
        for mode in VoiceInputMode::ALL {
            assert_eq!(VoiceInputMode::parse(mode.name()), Some(mode));
        }
        assert_eq!(
            VoiceInputMode::parse("VAD"),
            Some(VoiceInputMode::VoiceActivity)
        );
        assert!(VoiceInputMode::parse("whistle").is_none());
        assert_eq!(
            VoiceInputSettings {
                sensitivity_percent: 101,
                ..VoiceInputSettings::default()
            }
            .validate(),
            Err("voice input sensitivity must be 0-100%, got 101".to_string())
        );
    }

    #[test]
    fn the_output_volume_ops_roundtrip() {
        let master = Op::SetOutputVolume {
            guild_id: GuildId([3u8; 32]),
            channel_id: ChannelId([4u8; 16]),
            volume_percent: 150,
        };
        assert_eq!(roundtrip(&master), master);

        let per_user = Op::SetUserVolume {
            guild_id: GuildId([3u8; 32]),
            channel_id: ChannelId([4u8; 16]),
            author: AuthorId([9u8; 32]),
            volume_percent: 50,
        };
        assert_eq!(roundtrip(&per_user), per_user);

        let mic_test = Op::SetMicTest {
            guild_id: GuildId([3u8; 32]),
            channel_id: ChannelId([4u8; 16]),
            enabled: true,
        };
        assert_eq!(roundtrip(&mic_test), mic_test);
    }

    #[test]
    fn resync_is_a_known_daemon_event() {
        let event = DaemonEvent::Resync { skipped: 7 };
        assert_eq!(roundtrip(&event), event);
        assert!(
            serde_json::to_string(&event)
                .expect("resync serialises")
                .contains("Resync")
        );
    }

    #[test]
    fn the_adopt_roster_op_and_optional_event_reply_roundtrip() {
        let request = Op::AdoptRoster {
            guild_id: GuildId([5u8; 32]),
        };
        assert_eq!(roundtrip(&request), request);

        let identity = ovvc_core::Identity::from_seed([6u8; 32]);
        let marker = identity
            .sign_body(ovvc_core::EventBody {
                version: ovvc_core::EVENT_VERSION,
                guild_id: GuildId([5u8; 32]),
                channel_id: None,
                author: identity.author_id(),
                seq: 0,
                lamport: 1,
                timestamp: ovvc_core::now_unix(),
                prev: None,
                kind: ovvc_core::EventKind::Unknown {
                    tag: ovvc_core::ROSTER_ADOPTED_KIND_TAG,
                    payload: Vec::new(),
                },
            })
            .expect("sign marker");

        // `Some` is the marker that was written; `None` is the idempotent
        // answer when the roster was already adopted.
        let written = Reply::OptionalEvent(Some(marker));
        assert_eq!(roundtrip(&written), written);
        let already = Reply::OptionalEvent(None);
        assert_eq!(roundtrip(&already), already);
    }

    #[test]
    fn every_role_write_variant_and_reply_roundtrips() {
        let guild_id = GuildId([11u8; 32]);
        let role_id = ovvc_core::RoleId([12u8; 16]);
        let target = AuthorId([13u8; 32]);
        let target_channel = ChannelId([14u8; 16]);

        let writes = [
            RoleWrite::Create {
                name: "Moderators".to_string(),
                colour: 0x0011_2233,
                position: 7,
                permissions: ovvc_core::Permission::MANAGE_ROLES
                    | ovvc_core::Permission::VIEW_CHANNEL,
            },
            RoleWrite::Update {
                role_id,
                name: "Mods".to_string(),
                colour: 0,
                position: 8,
                permissions: ovvc_core::Permission::VIEW_CHANNEL,
            },
            RoleWrite::Delete { role_id },
            RoleWrite::Assign { role_id, target },
            RoleWrite::Revoke { role_id, target },
            RoleWrite::OverrideSet {
                role_id,
                target_channel,
                allow: ovvc_core::Permission::VIEW_CHANNEL,
                deny: ovvc_core::Permission::SEND_MESSAGES,
            },
            RoleWrite::OverrideClear {
                role_id,
                target_channel,
            },
        ];
        for write in writes {
            let request = Op::RoleWrite {
                guild_id,
                write: write.clone(),
            };
            assert_eq!(roundtrip(&request), request);
        }

        let identity = ovvc_core::Identity::from_seed([15u8; 32]);
        let event = identity
            .sign_body(ovvc_core::EventBody {
                version: ovvc_core::EVENT_VERSION,
                guild_id,
                channel_id: None,
                author: identity.author_id(),
                seq: 0,
                lamport: 1,
                timestamp: ovvc_core::now_unix(),
                prev: None,
                kind: ovvc_core::EventKind::RoleCreated {
                    role_id,
                    name: "Moderators".to_string(),
                    colour: 0,
                    position: 7,
                    permissions: ovvc_core::Permission::VIEW_CHANNEL,
                    hoist: false,
                },
            })
            .expect("sign role event");
        let written = Reply::Event(event);
        assert_eq!(roundtrip(&written), written);
        // A clear answers with a bare unit, not a new reply variant.
        let cleared = Reply::Unit;
        assert_eq!(roundtrip(&cleared), cleared);
    }

    #[test]
    fn every_moderation_action_and_reply_roundtrips() {
        let guild_id = GuildId([21u8; 32]);
        let target = AuthorId([22u8; 32]);
        let message_id = EventId([23u8; 32]);

        let actions = [
            ModerationAction::Kick {
                target,
                reason: "spam".to_string(),
            },
            ModerationAction::Ban {
                target,
                until: None,
                reason: "raid".to_string(),
            },
            ModerationAction::Ban {
                target,
                until: Some(1_700_000_000),
                reason: "cool off".to_string(),
            },
            ModerationAction::Timeout {
                target,
                until: 1_700_000_000,
                reason: "slow down".to_string(),
            },
            ModerationAction::Purge {
                target: message_id,
                reason: "off topic".to_string(),
            },
        ];
        for action in actions {
            let request = Op::Moderation {
                guild_id,
                action: action.clone(),
            };
            assert_eq!(roundtrip(&request), request);
        }

        let state_request = Op::ModerationState { guild_id };
        assert_eq!(roundtrip(&state_request), state_request);

        let identity = ovvc_core::Identity::from_seed([24u8; 32]);
        let event = identity
            .sign_body(ovvc_core::EventBody {
                version: ovvc_core::EVENT_VERSION,
                guild_id,
                channel_id: None,
                author: identity.author_id(),
                seq: 0,
                lamport: 1,
                timestamp: ovvc_core::now_unix(),
                prev: None,
                kind: ovvc_core::EventKind::MemberKicked {
                    target,
                    reason: "spam".to_string(),
                },
            })
            .expect("sign moderation event");
        let written = Reply::Event(event);
        assert_eq!(roundtrip(&written), written);

        let empty = Reply::ModerationState(ModerationState::default());
        assert_eq!(roundtrip(&empty), empty);
        let active = Reply::ModerationState(ModerationState {
            ban: Some(ovvc_core::BanStatus {
                until: None,
                reason: "raid".to_string(),
            }),
            timeout: Some(ovvc_core::TimeoutStatus {
                until: 1_700_000_000,
                reason: "slow down".to_string(),
            }),
        });
        assert_eq!(roundtrip(&active), active);
    }

    #[test]
    fn every_emoji_write_variant_and_reply_roundtrips() {
        let guild_id = GuildId([31u8; 32]);
        let image = AttachmentId([32u8; 32]);

        let writes = [
            EmojiWrite::Create {
                name: "party".to_string(),
                image,
                animated: true,
                kind: ovvc_core::EmojiKind::Sticker,
            },
            EmojiWrite::Delete {
                name: "party".to_string(),
            },
        ];
        for write in writes {
            let request = Op::EmojiWrite {
                guild_id,
                write: write.clone(),
            };
            assert_eq!(roundtrip(&request), request);
        }

        let list = Op::EmojiList { guild_id };
        assert_eq!(roundtrip(&list), list);

        let emoji = CustomEmoji {
            guild_id,
            name: "party".to_string(),
            image,
            animated: false,
            kind: ovvc_core::EmojiKind::Emoji,
            lamport: 7,
            event_id: EventId([33u8; 32]),
        };
        let reply = Reply::Emojis(vec![emoji]);
        assert_eq!(roundtrip(&reply), reply);
    }

    #[test]
    fn the_emoji_capability_is_advertised_by_the_daemon_only() {
        assert!(DAEMON_CAPABILITIES.contains(&CAP_EMOJI));
        assert!(!CLIENT_CAPABILITIES.contains(&CAP_EMOJI));
    }

    #[test]
    fn the_video_option_ops_and_reply_roundtrip() {
        let get = Op::GetVideoOptions;
        assert_eq!(roundtrip(&get), get);

        let options = VideoOptions {
            camera_index: 2,
            camera_width: 1280,
            camera_height: 720,
            camera_fps: 30,
            hardware_accel: true,
            bitrate_kbps: 2000,
            screen_width: 1280,
            screen_height: 720,
            screen_fps: 30,
            screen_cursor: false,
            screen_quality: 28,
            screen_audio: true,
        };
        let set = Op::SetVideoOptions {
            options: options.clone(),
        };
        assert_eq!(roundtrip(&set), set);

        let reply = Reply::VideoOptions(options);
        assert_eq!(roundtrip(&reply), reply);

        let status = VideoStatus {
            encoder: "ffmpeg libvpx-vp9".to_string(),
            width: 1280,
            height: 720,
            frame_rate_num: 30,
            frame_rate_den: 1,
        };
        let get = Op::GetVideoStatus {
            guild_id: GuildId([3u8; 32]),
            channel_id: ChannelId([4u8; 16]),
        };
        assert_eq!(roundtrip(&get), get);
        let reply = Reply::VideoStatus(Some(status));
        assert_eq!(roundtrip(&reply), reply);

        let push_to_mute = Op::SetPushToMuteHeld {
            guild_id: GuildId([3u8; 32]),
            channel_id: ChannelId([4u8; 16]),
            held: true,
        };
        assert_eq!(roundtrip(&push_to_mute), push_to_mute);
    }

    #[test]
    fn video_options_validation_rejects_bad_values() {
        VideoOptions::default()
            .validate()
            .expect("the defaults are valid");

        let mut options = VideoOptions {
            screen_width: 1281,
            ..VideoOptions::default()
        };
        assert!(options.validate().is_err(), "odd width accepted");
        options.screen_width = 0;
        assert!(options.validate().is_err(), "zero width accepted");
        options = VideoOptions {
            screen_height: 1081,
            ..VideoOptions::default()
        };
        assert!(options.validate().is_err(), "odd height accepted");
        options = VideoOptions {
            screen_fps: 0,
            ..VideoOptions::default()
        };
        assert!(options.validate().is_err(), "zero fps accepted");
        options = VideoOptions {
            camera_width: 641,
            ..VideoOptions::default()
        };
        assert!(options.validate().is_err(), "odd camera width accepted");
        options = VideoOptions {
            camera_fps: 0,
            ..VideoOptions::default()
        };
        assert!(options.validate().is_err(), "zero camera fps accepted");
        options = VideoOptions {
            screen_quality: VIDEO_QUALITY_MIN - 1,
            ..VideoOptions::default()
        };
        assert!(
            options.validate().is_err(),
            "quality below the range accepted"
        );
        options.screen_quality = VIDEO_QUALITY_MAX + 1;
        assert!(
            options.validate().is_err(),
            "quality above the range accepted"
        );
        options.screen_quality = VIDEO_QUALITY_MIN;
        assert!(options.validate().is_ok());
        options.screen_quality = VIDEO_QUALITY_MAX;
        assert!(options.validate().is_ok());
    }

    #[test]
    fn the_video_options_capability_is_advertised_by_the_daemon_only() {
        assert!(DAEMON_CAPABILITIES.contains(&CAP_VIDEO_OPTIONS));
        assert!(!CLIENT_CAPABILITIES.contains(&CAP_VIDEO_OPTIONS));
    }

    #[test]
    fn the_moderation_capability_is_advertised_by_the_daemon() {
        assert!(DAEMON_CAPABILITIES.contains(&CAP_MODERATION));
        assert!(!CLIENT_CAPABILITIES.contains(&CAP_MODERATION));
        let welcome = Welcome::for_daemon(
            "0.1.0",
            AuthorId([1u8; 32]),
            "00",
            None,
            "/d",
            Endpoint::Unix("/s".into()),
        );
        assert!(
            welcome
                .capabilities
                .iter()
                .any(|name| name == CAP_MODERATION)
        );
    }

    #[test]
    fn the_role_write_capability_is_advertised_by_the_daemon() {
        assert!(DAEMON_CAPABILITIES.contains(&CAP_ROLE_WRITE));
        assert!(!CLIENT_CAPABILITIES.contains(&CAP_ROLE_WRITE));
        let welcome = Welcome::for_daemon(
            "0.1.0",
            AuthorId([1u8; 32]),
            "00",
            None,
            "/d",
            Endpoint::Unix("/s".into()),
        );
        assert!(
            welcome
                .capabilities
                .iter()
                .any(|name| name == CAP_ROLE_WRITE)
        );
    }

    #[test]
    fn the_forward_read_and_permission_ops_roundtrip() {
        let guild_id = GuildId([7u8; 32]);
        let channel_id = ChannelId([8u8; 16]);
        let cursor = SyncCursor {
            lamport: 42,
            event_id: Some(EventId([9u8; 32])),
        };

        for op in [
            Op::EventsAfter {
                guild_id,
                cursor: None,
                limit: 50,
            },
            Op::EventsAfter {
                guild_id,
                cursor: Some(cursor),
                limit: 50,
            },
            Op::ChannelEventsAfter {
                guild_id,
                channel_id,
                cursor: Some(cursor),
                limit: 50,
            },
            Op::ReadCursor {
                guild_id,
                channel_id,
            },
            Op::Permissions {
                guild_id,
                channel_id,
            },
        ] {
            assert_eq!(roundtrip(&op), op);
        }

        let read = Reply::ReadCursor { cursor };
        assert_eq!(roundtrip(&read), read);
        let start = Reply::ReadCursor {
            cursor: SyncCursor::start(),
        };
        assert_eq!(roundtrip(&start), start);

        let permissions = Reply::Permissions { bits: u64::MAX };
        assert_eq!(roundtrip(&permissions), permissions);
        let limited = Reply::Permissions {
            bits: ovvc_core::Permission::VIEW_CHANNEL,
        };
        assert_eq!(roundtrip(&limited), limited);
    }

    #[test]
    fn the_thread_ops_and_reply_roundtrip() {
        let guild_id = GuildId([7u8; 32]);
        let channel_id = ChannelId([8u8; 16]);
        let thread_id = ChannelId([9u8; 16]);
        let parent_message = EventId([10u8; 32]);

        for op in [
            Op::CreateThread {
                guild_id,
                name: "follow-up".to_string(),
                parent_message,
            },
            Op::ListThreads {
                guild_id,
                parent_channel: channel_id,
                parent_message: Some(parent_message),
            },
            Op::ListThreads {
                guild_id,
                parent_channel: channel_id,
                parent_message: None,
            },
        ] {
            assert_eq!(roundtrip(&op), op);
        }

        let view = ChannelView {
            id: thread_id,
            guild_id,
            name: "follow-up".to_string(),
            created_by: AuthorId([11u8; 32]),
            created_at: 12,
            kind: ChannelKind::Thread,
            parent: None,
        };
        let threads = Reply::Threads(vec![ThreadView {
            channel: view,
            parent_channel: channel_id,
            parent_message,
        }]);
        assert_eq!(roundtrip(&threads), threads);
    }

    #[test]
    fn threads_is_a_daemon_only_capability() {
        assert!(DAEMON_CAPABILITIES.contains(&CAP_THREADS));
        assert!(!CLIENT_CAPABILITIES.contains(&CAP_THREADS));
    }

    #[test]
    fn the_social_ops_and_replies_roundtrip() {
        let guild_id = GuildId([41u8; 32]);
        let peer = AuthorId([42u8; 32]);
        for op in [
            Op::ListFriends,
            Op::GetSocialSettings,
            Op::SetSocialSettings {
                settings: SocialSettings::default(),
            },
            Op::SendFriendRequest { guild_id, peer },
            Op::RespondFriendRequest {
                guild_id,
                peer,
                accepted: true,
            },
            Op::BlockPeer { peer },
            Op::UnblockPeer { peer },
        ] {
            assert_eq!(roundtrip(&op), op);
        }

        let settings = SocialSettings {
            allow_non_friend_dms: true,
            requests: RequestPolicy::FriendsOfFriends,
            presence: PresencePolicy::Nobody,
        };
        assert_eq!(roundtrip(&settings), settings);

        let entry = FriendEntry {
            author: peer,
            state: FriendState::Incoming,
            last_event: Some(EventId([43u8; 32])),
            last_lamport: 9,
        };
        let friends = Reply::Friends(vec![entry.clone()]);
        assert_eq!(roundtrip(&friends), friends);
        let settings_reply = Reply::SocialSettings(settings.clone());
        assert_eq!(roundtrip(&settings_reply), settings_reply);
        let event = DaemonEvent::FriendsChanged {
            friends: vec![entry],
        };
        assert_eq!(roundtrip(&event), event);
    }

    #[test]
    fn social_is_a_daemon_only_capability_with_stable_refusal_tokens() {
        assert!(DAEMON_CAPABILITIES.contains(&CAP_SOCIAL));
        assert!(CLIENT_CAPABILITIES.contains(&CAP_SOCIAL));
        assert!(DAEMON_CAPABILITIES.contains(&CAP_COMMUNE_DELETE));
        assert!(!CLIENT_CAPABILITIES.contains(&CAP_COMMUNE_DELETE));
        assert_eq!(DM_FRIENDS_ONLY, "DM_FRIENDS_ONLY");
        assert_eq!(PEER_BLOCKED, "PEER_BLOCKED");
    }
}
