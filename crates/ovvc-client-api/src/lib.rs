//! Shared frontend-facing types for the local and daemon-backed clients.
//!
//! This crate holds the event stream, the error type, the network options and
//! the [`Frontend`] trait. `ovvc-remote` uses it without depending on the
//! local client crate, its network node or its store.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use ovvc_control::{PresenceStatus, SessionId, VoiceMemberState, VoiceSnapshot};
use ovvc_core::{
    Attachment, AttachmentId, AuthorId, CategoryMeta, ChannelId, ChannelKind, ChannelMeta,
    ChannelView, CoreError, Diagnostic, DirectConversation, ErrorClass, EventId, EventPage,
    FriendEntry, GuildId, GuildMeta, Invite, MemberInfo, MemberProfile, NotificationSettings,
    QuietHours, SignedEvent, SocialSettings, SyncCursor,
};
use ovvc_ipc::{AudioDeviceDto, DaemonStatusDto, PolicyView};
use ovvc_media::VoiceAudioStats;
use tokio::sync::broadcast;

pub use libp2p_identity::PeerId;
pub use multiaddr::Multiaddr;

/// The libp2p peer id this author's public key names, when it is ed25519.
pub fn peer_id_for_author(author: AuthorId) -> Option<PeerId> {
    let key = libp2p_identity::ed25519::PublicKey::try_from_bytes(author.as_bytes()).ok()?;
    Some(libp2p_identity::PublicKey::from(key).to_peer_id())
}

/// Errors produced by the client facade.
///
/// Storage and protocol failures keep their original error type so a frontend
/// can distinguish "the user asked for something that does not exist" from
/// "the network is down".
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error(transparent)]
    Core(#[from] CoreError),
    #[error(transparent)]
    Network(#[from] anyhow::Error),
    #[error("commune {0} is not connected")]
    NotConnected(GuildId),
    #[error("timed out after {0:?}")]
    Timeout(Duration),
}

impl ClientError {
    /// The taxonomy class for this facade error.
    ///
    /// A storage or protocol failure keeps its core class; a network,
    /// disconnected or timeout failure is an operational condition.
    pub fn class(&self) -> ErrorClass {
        match self {
            ClientError::Core(error) => ErrorClass::from_core_error(error),
            ClientError::Network(_) | ClientError::NotConnected(_) | ClientError::Timeout(_) => {
                ErrorClass::Operational
            }
        }
    }
}

pub type ClientResult<T> = std::result::Result<T, ClientError>;
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// How a client should listen and which peers it should dial first.
#[derive(Debug, Clone, Default)]
pub struct NetworkOptions {
    /// Addresses to listen on. Empty means the node's default wildcard bind.
    pub listen: Vec<Multiaddr>,
    /// Peers to dial immediately. An address enters the DHT routing table only
    /// after a Hello proves the peer serves this guild, so a wrong invite
    /// cannot turn into a dial loop.
    pub dial: Vec<Multiaddr>,
    /// Relay address used for NAT traversal and hole punching.
    pub relay: Option<Multiaddr>,
    /// Ask the router for a port mapping over UPnP IGD.
    pub upnp: bool,
    /// Ask the router for a port mapping over NAT-PMP.
    pub natpmp: bool,
    /// STUN endpoints used to classify this machine's NAT. Empty leaves the
    /// profile unset and sends no classification traffic.
    pub stun_servers: Vec<String>,
}

/// The device list and the capture and playback names currently selected.
///
/// Both audio device requests return this, so the terminal can show the
/// refreshed state after a set without a second round trip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceState {
    pub devices: Vec<AudioDeviceDto>,
    pub capture_device: String,
    pub playback_device: String,
}

/// Events emitted by a connected client.
///
/// One stream covers every connected guild; each variant carries the guild it
/// belongs to. Events are best-effort: a slow subscriber may lag behind, which
/// it learns from `broadcast::error::RecvError::Lagged`.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ClientEvent {
    Listening {
        guild_id: GuildId,
        address: Multiaddr,
    },
    ExternalAddr {
        guild_id: GuildId,
        address: Multiaddr,
    },
    ExternalAddrRemoved {
        guild_id: GuildId,
        address: Multiaddr,
    },
    PeerConnected {
        guild_id: GuildId,
        peer: PeerId,
    },
    PeerDisconnected {
        guild_id: GuildId,
        peer: PeerId,
    },
    HolePunch {
        guild_id: GuildId,
        peer: PeerId,
        success: bool,
    },
    /// A peer finished sending us their history for this guild.
    Synced {
        guild_id: GuildId,
        peer: PeerId,
    },
    /// An event that was newly imported from the network.
    ///
    /// This is every event kind, not only chat messages: member, channel, and
    /// guild metadata events arrive here too so a frontend can keep its
    /// roster and channel list in sync without polling storage.
    Event {
        guild_id: GuildId,
        event: SignedEvent,
    },
    /// A verified, ephemeral control frame from a peer.
    Control {
        guild_id: GuildId,
        frame: ovvc_control::ControlFrame,
    },
    /// One media frame from a peer in a voice call.
    ///
    /// The network layer supplies the authenticated source peer, and this
    /// facade checks the packet's `author` against the key that peer id pins
    /// before forwarding it. A daemon-backed frontend gets the same check from
    /// the daemon's roster. `from` is the source peer id.
    Media {
        guild_id: GuildId,
        channel_id: ChannelId,
        packet: ovvc_media::MediaPacket,
        from: String,
    },
    /// An ephemeral presence change that did not arrive as a control frame.
    ///
    /// The daemon emits this when a presence lease expires, and for a frame
    /// it applied locally on a frontend's behalf. Without it a frontend only
    /// learns about presence from control frames, so a member whose lease ran
    /// out would stay painted with their last status forever.
    Presence {
        guild_id: GuildId,
        author: AuthorId,
        status: ovvc_control::PresenceStatus,
    },
    /// A typing marker that changed or expired on the daemon.
    Typing {
        guild_id: GuildId,
        channel_id: ChannelId,
        author: AuthorId,
        until_ms: u64,
    },
    /// A typing marker that expired or was cleared.
    TypingEnded {
        guild_id: GuildId,
        channel_id: ChannelId,
        author: AuthorId,
    },
    /// A voice call changed. The snapshot is the call after the change, and is
    /// present even when its member list is empty so a frontend can clear the
    /// channel's call state.
    Voice {
        guild_id: GuildId,
        channel_id: ChannelId,
        change: ovvc_control::VoiceChange,
        snapshot: Option<ovvc_control::VoiceSnapshot>,
    },
    /// The local audio engine's counters for a call, sampled once a second
    /// while the daemon's audio service runs.
    ///
    /// These describe the audio device owned by the daemon, not a peer's
    /// stream, so a frontend can show capture, playback and device health
    /// without opening a device of its own.
    VoiceAudio {
        guild_id: GuildId,
        channel_id: ChannelId,
        stats: ovvc_media::VoiceAudioStats,
    },
    /// One complete encoded camera or screen frame for a call.
    ///
    /// The daemon reassembles the fragments before emitting this, so a frontend
    /// only deals with whole access units. `kind` is `Video` for a camera and
    /// `Screen` for a screen share.
    VideoFrame {
        guild_id: GuildId,
        channel_id: ChannelId,
        author: AuthorId,
        kind: ovvc_media::MediaKind,
        timestamp_ms: u64,
        width: u32,
        height: u32,
        keyframe: bool,
        payload: Vec<u8>,
    },
    LookingUp {
        guild_id: GuildId,
        author: AuthorId,
    },
    PeerFound {
        guild_id: GuildId,
        author: AuthorId,
        addresses: Vec<Multiaddr>,
    },
    LookupFailed {
        guild_id: GuildId,
        author: AuthorId,
        reason: String,
    },
    /// An unclassified error from the local node, or from a daemon older than
    /// the classified diagnostic event.
    Error {
        guild_id: Option<GuildId>,
        message: String,
    },
    /// A classified diagnostic forwarded from the daemon, including the log
    /// path for a bug. A frontend colours and retains each class differently.
    Diagnostic(Diagnostic),
    /// The daemon connection came up.
    Connected {
        daemon_version: String,
        author_id: AuthorId,
    },
    /// The daemon connection ended. A frontend should treat the client as
    /// offline until it reconnects.
    Disconnected {
        reason: String,
    },
    /// A fresh control-session snapshot for a guild.
    ControlState {
        guild_id: GuildId,
        snapshot: ovvc_control::ControlSnapshot,
    },
    /// A remote message the daemon decided was worth notifying the user
    /// about. The daemon deduplicates by `event_id`.
    Notification {
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
        author: AuthorId,
        body: String,
        kind: NotificationKind,
    },
    /// Events were dropped between the daemon and this client, so any cached
    /// history or control state may be stale. `skipped` names how many events
    /// were lost before the signal. A frontend reloads from storage instead of
    /// treating the gap as an ordinary quiet period.
    Resync {
        skipped: u64,
    },
}

/// Why a [`ClientEvent::Notification`] was raised.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum NotificationKind {
    /// The message mentions the local author.
    Mention,
    /// The message replies to one of the local author's messages.
    Reply,
}

///
/// Calls are synchronous because the TUI's input and draw code is synchronous;
/// the daemon-backed implementation runs each request on a private runtime.
pub trait Frontend: Send + Sync + 'static {
    fn author_id(&self) -> AuthorId;
    /// The daemon's version and process details, for the status line.
    fn daemon_status(&self) -> ClientResult<DaemonStatusDto>;
    fn list_guilds(&self) -> ClientResult<Vec<GuildMeta>>;
    fn find_guild(&self, needle: &str) -> ClientResult<GuildMeta>;
    fn create_guild(&self, name: &str) -> ClientResult<GuildMeta>;
    fn create_channel(&self, guild_id: GuildId, name: &str) -> ClientResult<ChannelMeta>;
    /// Create a channel with a kind and an optional parent category.
    fn create_channel_in(
        &self,
        guild_id: GuildId,
        name: &str,
        kind: ChannelKind,
        parent: Option<ChannelId>,
    ) -> ClientResult<ChannelMeta>;
    fn create_category(&self, guild_id: GuildId, name: &str) -> ClientResult<CategoryMeta>;
    fn rename_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        name: &str,
    ) -> ClientResult<()>;
    fn move_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        parent: Option<ChannelId>,
    ) -> ClientResult<()>;
    fn list_categories(&self, guild_id: GuildId) -> ClientResult<Vec<CategoryMeta>>;
    /// Channels with their kind and category resolved, in sidebar order.
    fn list_channel_views(&self, guild_id: GuildId) -> ClientResult<Vec<ChannelView>>;
    /// Full-text search across the guild's messages.
    fn search(
        &self,
        guild_id: GuildId,
        query: &str,
        limit: usize,
    ) -> ClientResult<Vec<ovvc_ipc::SearchHit>>;
    /// Join the guild's control session, which puts this identity in the
    /// roster with a display name and starts the presence lease.
    fn control_join(
        &self,
        guild_id: GuildId,
        session_id: SessionId,
        display_name: &str,
    ) -> ClientResult<()>;
    /// Publish this identity's presence to the guild's control session.
    fn set_presence(&self, guild_id: GuildId, status: PresenceStatus) -> ClientResult<()>;
    /// Join the voice call on `channel` and return the call after the join.
    fn voice_join(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
    ) -> ClientResult<VoiceSnapshot>;
    /// Leave a voice call, returning the call after the departure (`None` when
    /// the person who left was the last member).
    fn voice_leave(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<VoiceSnapshot>>;
    /// Publish this identity's audio/video flags in a call.
    fn set_voice_state(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        state: VoiceMemberState,
    ) -> ClientResult<VoiceSnapshot>;
    /// Tell the local audio service whether the push-to-talk key is held.
    fn set_push_to_talk_held(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        held: bool,
    ) -> ClientResult<()>;
    /// The current call, or `None` when nobody is in the channel.
    fn voice_snapshot(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<VoiceSnapshot>>;
    /// The local audio engine's counters for this daemon's call on `channel`,
    /// or `None` when no audio service is running for it. Only the daemon can
    /// answer this, because only it owns the device.
    fn voice_audio(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<VoiceAudioStats>>;
    /// Start camera or screen capture through the daemon's video service.
    fn start_video(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        source: ovvc_ipc::VideoSourceKind,
    ) -> ClientResult<()>;
    /// Stop the daemon's video capture for a call.
    fn stop_video(&self, guild_id: GuildId, channel_id: ChannelId) -> ClientResult<()>;
    /// The guild policy read model: what the guild published, this client's
    /// floor, the effective axes and which axes the floor raised.
    ///
    /// This is a read model only. Policy enforcement, signed policy events and
    /// policy-driven media keys are not implemented yet.
    fn policy(&self, guild_id: GuildId) -> ClientResult<PolicyView>;
    fn notification_settings(&self) -> ClientResult<NotificationSettings>;
    /// Change one preference through the daemon, so another frontend's save
    /// cannot replace the rest of the file with a stale copy.
    fn set_desktop_notifications(&self, enabled: bool) -> ClientResult<()>;
    fn set_do_not_disturb(&self, enabled: bool) -> ClientResult<()>;
    fn set_quiet_hours(&self, quiet_hours: Option<QuietHours>) -> ClientResult<()>;
    fn set_channel_muted(&self, channel_id: ChannelId, muted: bool) -> ClientResult<()>;
    fn set_guild_muted(&self, guild_id: GuildId, muted: bool) -> ClientResult<()>;
    fn list_channels(&self, guild_id: GuildId) -> ClientResult<Vec<ChannelMeta>>;
    fn find_channel(&self, guild_id: GuildId, needle: &str) -> ClientResult<ChannelMeta>;
    fn default_channel(&self, guild_id: GuildId) -> ClientResult<ChannelMeta>;
    fn list_members(&self, guild_id: GuildId) -> ClientResult<Vec<MemberInfo>>;
    /// One channel by id, or `None` when it does not exist in the guild.
    fn get_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<ChannelMeta>>;
    /// One roster member by author id, or `None` when they never joined.
    fn get_member(&self, guild_id: GuildId, author: AuthorId) -> ClientResult<Option<MemberInfo>>;
    fn set_display_name(&self, guild_id: GuildId, display_name: &str) -> ClientResult<()>;
    /// Publish this identity's profile fields and return the signed event.
    fn set_profile(
        &self,
        guild_id: GuildId,
        about: &str,
        pronouns: &str,
        links: &[String],
        avatar: Option<AttachmentId>,
    ) -> ClientResult<SignedEvent>;
    /// One member's profile plus the counts derived from the guild log.
    fn member_profile(&self, guild_id: GuildId, author: AuthorId) -> ClientResult<MemberProfile>;
    /// The other author when `guild_id` is a direct conversation, else `None`.
    fn direct_peer(&self, guild_id: GuildId) -> ClientResult<Option<AuthorId>>;
    /// Every direct conversation visible in the local store, newest first.
    fn list_direct_messages(&self) -> ClientResult<Vec<DirectConversation>>;
    /// Open or reopen the direct conversation with `peer` from `context`.
    fn open_direct_message(&self, context: GuildId, peer: AuthorId) -> ClientResult<GuildMeta>;
    /// Every friendship the daemon's local graph holds, sorted by author.
    fn list_friends(&self) -> ClientResult<Vec<FriendEntry>> {
        Err(ClientError::Network(anyhow::anyhow!(
            "this client has no friendship view; use a daemon-backed client"
        )))
    }
    /// The local privacy settings.
    fn social_settings(&self) -> ClientResult<SocialSettings> {
        Err(ClientError::Network(anyhow::anyhow!(
            "this client has no social settings; use a daemon-backed client"
        )))
    }
    /// Replace the local privacy settings.
    fn set_social_settings(&self, settings: SocialSettings) -> ClientResult<SocialSettings> {
        let _ = settings;
        Err(ClientError::Network(anyhow::anyhow!(
            "this client has no social settings; use a daemon-backed client"
        )))
    }
    /// Ask `peer` to become a friend from the shared guild `guild_id`.
    fn send_friend_request(&self, guild_id: GuildId, peer: AuthorId) -> ClientResult<SignedEvent> {
        let _ = (guild_id, peer);
        Err(ClientError::Network(anyhow::anyhow!(
            "this client has no friendship write; use a daemon-backed client"
        )))
    }
    /// Answer `peer`'s friend request from the shared guild `guild_id`.
    fn respond_friend_request(
        &self,
        guild_id: GuildId,
        peer: AuthorId,
        accepted: bool,
    ) -> ClientResult<SignedEvent> {
        let _ = (guild_id, peer, accepted);
        Err(ClientError::Network(anyhow::anyhow!(
            "this client has no friendship write; use a daemon-backed client"
        )))
    }
    /// Locally block `peer` and return the refreshed list.
    fn block_peer(&self, peer: AuthorId) -> ClientResult<Vec<FriendEntry>> {
        let _ = peer;
        Err(ClientError::Network(anyhow::anyhow!(
            "this client has no block list; use a daemon-backed client"
        )))
    }
    /// Remove a local block and return the refreshed list.
    fn unblock_peer(&self, peer: AuthorId) -> ClientResult<Vec<FriendEntry>> {
        let _ = peer;
        Err(ClientError::Network(anyhow::anyhow!(
            "this client has no block list; use a daemon-backed client"
        )))
    }
    fn history(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: usize,
    ) -> ClientResult<Vec<SignedEvent>>;
    /// Older events of a channel, walking backwards from `cursor`.
    fn history_before(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<SyncCursor>,
        limit: usize,
    ) -> ClientResult<EventPage>;
    /// Record that this identity has read `channel_id` up to `event_id`.
    fn mark_read(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
    ) -> ClientResult<()>;
    /// Unread message counts per channel, from the signed read markers.
    fn unread_counts(&self, guild_id: GuildId) -> ClientResult<HashMap<ChannelId, usize>>;
    fn post_message_full(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
    ) -> ClientResult<SignedEvent>;
    /// Post a message with files attached. Every attachment must already be
    /// in the store, which [`Self::put_blob`] does.
    fn post_message_rich(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
        attachments: &[Attachment],
    ) -> ClientResult<SignedEvent>;
    /// Replace the body of a message this identity wrote.
    fn edit_message(
        &self,
        guild_id: GuildId,
        target: EventId,
        body: &str,
    ) -> ClientResult<SignedEvent>;
    /// Tombstone a message this identity wrote.
    fn delete_message(&self, guild_id: GuildId, target: EventId) -> ClientResult<SignedEvent>;
    /// Add this identity's reaction to a message.
    fn add_reaction(
        &self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
    ) -> ClientResult<SignedEvent>;
    /// Remove this identity's own reaction from a message.
    fn remove_reaction(
        &self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
    ) -> ClientResult<SignedEvent>;
    /// Store bytes under the id their hash names and return that id.
    fn put_blob(&self, bytes: &[u8]) -> ClientResult<AttachmentId>;
    /// Read a local blob, or `None` when it has not been downloaded.
    fn get_blob(&self, id: AttachmentId) -> ClientResult<Option<Vec<u8>>>;
    /// Whether a blob is already local.
    fn has_blob(&self, id: AttachmentId) -> ClientResult<bool>;
    /// Fetch a blob from the guild's peers, or return the local copy.
    ///
    /// This blocks for the length of the download. A terminal frontend that
    /// calls it should say so on its status line first, because the loop cannot
    /// redraw until the bytes are here.
    fn fetch_blob(&self, guild_id: GuildId, id: AttachmentId) -> ClientResult<Vec<u8>>;
    fn create_invite(
        &self,
        guild_id: GuildId,
        peers: Vec<String>,
        expires_in_secs: Option<u64>,
    ) -> ClientResult<Invite>;
    fn peer_id(&self, guild_id: GuildId) -> Option<PeerId>;
    fn subscribe(&self) -> broadcast::Receiver<ClientEvent>;
    fn connect<'a>(
        &'a self,
        guild_id: GuildId,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<()>>;
    fn join_guild<'a>(
        &'a self,
        invite: &'a Invite,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<GuildMeta>>;
    fn disconnect(&self, guild_id: GuildId);
    /// List the audio devices a picker can offer and the current selection.
    fn audio_devices(&self) -> ClientResult<AudioDeviceState>;
    /// Choose the capture and playback devices, returning the refreshed list.
    fn set_audio_devices(
        &self,
        capture_device: &str,
        playback_device: &str,
    ) -> ClientResult<AudioDeviceState>;
}

/// Resolve a guild from a list a caller already fetched.
///
/// Mirrors the name and hex-prefix rules of the storage layer's `find_guild`. The exact
/// hex-id lookup stays with the caller, because a remote caller can ask for
/// one guild without listing them all.
pub fn find_guild_among(
    guilds: &[GuildMeta],
    needle: &str,
) -> std::result::Result<GuildMeta, CoreError> {
    let needle = needle.trim();
    let matches: Vec<GuildMeta> = guilds
        .iter()
        .filter(|guild| guild.name == needle || guild.id.to_hex().starts_with(needle))
        .cloned()
        .collect();
    choose_one(matches, "commune", needle)
}

/// Resolve a channel from a list a caller already fetched.
///
/// Mirrors the name and hex-prefix rules of [`Storage::find_channel`].
pub fn find_channel_among(
    channels: &[ChannelMeta],
    needle: &str,
) -> std::result::Result<ChannelMeta, CoreError> {
    let needle = needle.trim().trim_start_matches('#');
    if let Some(channel) = channels.iter().find(|channel| channel.name == needle) {
        return Ok(channel.clone());
    }
    let matches: Vec<ChannelMeta> = channels
        .iter()
        .filter(|channel| channel.id.to_hex().starts_with(needle))
        .cloned()
        .collect();
    choose_one(matches, "channel", needle)
}

/// The `#general` channel if present, otherwise the first channel.
pub fn default_channel_among(
    channels: &[ChannelMeta],
    guild_id: GuildId,
) -> std::result::Result<ChannelMeta, CoreError> {
    channels
        .iter()
        .find(|channel| channel.name == "general")
        .or_else(|| channels.first())
        .cloned()
        .ok_or_else(|| CoreError::NotFound(format!("channel in commune {guild_id}")))
}

/// The other author of `guild_id` when the conversation list names it.
pub fn direct_peer_among(
    conversations: &[DirectConversation],
    guild_id: GuildId,
) -> Option<AuthorId> {
    conversations
        .iter()
        .find(|conversation| conversation.guild.id == guild_id)
        .map(|conversation| conversation.peer.author)
}

fn choose_one<T>(matches: Vec<T>, kind: &str, needle: &str) -> std::result::Result<T, CoreError> {
    match matches.len() {
        0 => Err(CoreError::NotFound(format!("{kind} '{needle}'"))),
        1 => Ok(matches.into_iter().next().expect("one match")),
        _ => Err(CoreError::InvalidInput(format!(
            "{kind} '{needle}' is ambiguous"
        ))),
    }
}
