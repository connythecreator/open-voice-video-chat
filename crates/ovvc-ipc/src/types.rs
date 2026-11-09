use std::collections::HashMap;

use ovvc_control::{ControlFrame, ControlSnapshot, SessionId};
use ovvc_core::{
    AuthorId, ChannelId, ChannelMeta, EventId, GuildId, GuildMeta, Invite, MemberInfo, SignedEvent,
};
use serde::{Deserialize, Serialize};

/// Bumped whenever a frame's meaning changes. A daemon and a client that
/// disagree refuse the handshake instead of misreading a request.
pub const IPC_VERSION: u16 = 1;
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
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
    ListMembers {
        guild_id: GuildId,
    },
    SetDisplayName {
        guild_id: GuildId,
        display_name: String,
    },
    LeaveGuild {
        guild_id: GuildId,
    },
    History {
        guild_id: GuildId,
        channel_id: ChannelId,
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
    Members(Vec<MemberInfo>),
    Event(SignedEvent),
    Events(Vec<SignedEvent>),
    OptionalEvent(Option<SignedEvent>),
    Invite(Invite),
    Connection(ConnectionStateDto),
    Peers(Vec<PeerSnapshot>),
    Unread(HashMap<ChannelId, usize>),
    Search(Vec<SearchHit>),
    Control(ControlSnapshot),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    Control {
        guild_id: GuildId,
        session_id: SessionId,
        frame: ControlFrame,
    },
    ControlState {
        guild_id: GuildId,
        snapshot: ControlSnapshot,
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
