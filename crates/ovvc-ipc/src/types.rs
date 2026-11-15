use std::collections::HashMap;

use ovvc_control::{ControlFrame, ControlSnapshot, SessionId};
use ovvc_core::{
    Attachment, AttachmentId, AuthorId, CategoryMeta, ChannelId, ChannelKind, ChannelMeta,
    ChannelView, DirectConversation, EventId, EventPage, GuildId, GuildMeta, Invite,
    MAX_ATTACHMENT_BYTES, MemberInfo, MemberProfile, SignedEvent, SyncCursor,
};
use serde::{Deserialize, Serialize};

/// Bumped whenever a frame's meaning changes. A daemon and a client that
/// disagree refuse the handshake instead of misreading a request.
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
pub const IPC_VERSION: u16 = 9;
/// Frames larger than this are refused before allocation. It has to clear one
/// whole attachment plus op overhead, because `PutBlob` carries the file in a
/// single frame rather than teaching both ends a chunked upload protocol.
pub const MAX_FRAME_BYTES: usize = MAX_ATTACHMENT_BYTES as usize + 1024 * 1024;
pub const EVENT_CHANNEL_CAPACITY: usize = 512;
pub const CLIENT_NAME: &str = "ovvc-client";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub version: u16,
    pub client_name: String,
    pub client_version: String,
}

impl Hello {
    pub fn new(client_name: impl Into<String>) -> Self {
        Self {
            version: IPC_VERSION,
            client_name: client_name.into(),
            client_version: env!("CARGO_PKG_VERSION").to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    pub version: u16,
    pub daemon_version: String,
    pub author_id: AuthorId,
    pub public_key_hex: String,
    pub peer_id: Option<String>,
    pub data_dir: String,
    pub socket: String,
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
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionStateDto {
    pub guild_id: GuildId,
    pub connected: bool,
    pub peer_id: Option<String>,
    pub listen_addresses: Vec<String>,
    pub external_addresses: Vec<String>,
    pub peers: Vec<PeerSnapshot>,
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
}

/// A guild's sidebar: categories plus every channel with its kind resolved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelTreeDto {
    pub categories: Vec<CategoryMeta>,
    pub channels: Vec<ChannelView>,
}

pub use ovvc_core::{NotificationSettings, QuietHours};

/// Counters for the local member's audio engine in one call.
///
/// The definition lives in `ovvc-media` so the client event surface can name
/// it without the frontend SDK depending on the local daemon protocol.
pub use ovvc_control::VoiceAudioStats;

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
    ShutdownDaemon,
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
    Error {
        guild_id: Option<GuildId>,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Frame {
    Hello(Hello),
    Welcome(Welcome),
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
    pub last_error: Option<String>,
    pub reconnect_attempts: u32,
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
    fn hello_carries_the_protocol_and_package_versions() {
        let hello = Hello::new("frontend");
        assert_eq!(hello.version, IPC_VERSION);
        assert_eq!(hello.client_name, "frontend");
        assert_eq!(hello.client_version, env!("CARGO_PKG_VERSION"));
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
        assert!(state.last_error.is_none());
        assert_eq!(state.reconnect_attempts, 0);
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
            },
        ];
        for op in ops {
            assert_eq!(roundtrip(&op), op);
        }
    }
}
