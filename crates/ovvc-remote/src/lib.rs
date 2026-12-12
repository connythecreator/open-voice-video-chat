//! A daemon-attached frontend client.
//!
//! [`RemoteClient`] mirrors the local client surface, but every call becomes
//! an [`ovvc_ipc::Op`] on the local transport. The daemon stays the only
//! process that opens redb, so several frontends (CLI, TUI, GUI) can share one
//! data directory without fighting over the store lock.
//!
//! [`Frontend`] is the small trait the terminal frontend programs against. The
//! local client implements it too, so the TUI's widget tests can keep using an
//! in-memory store while the real binary talks to the daemon. The trait and
//! its event, error and option types live in `ovvc-client-api`, which keeps
//! this crate free of the local client, its network node and its store.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::anyhow;
pub use ovvc_client_api::{
    AudioDeviceState, BoxFuture, ClientError, ClientEvent, ClientResult, Frontend, Multiaddr,
    NetworkOptions, NotificationKind, PeerId, peer_id_for_author,
};
use ovvc_control::{PresenceStatus, SessionId, VoiceMemberState, VoiceSnapshot};
use ovvc_core::{
    Attachment, AttachmentId, AuthorId, CategoryMeta, ChannelId, ChannelKind, ChannelMeta,
    ChannelView, CoreError, CustomEmoji, DirectConversation, EmojiWrite, EventId, EventPage,
    FriendEntry, GuildId, GuildMeta, Invite, MemberInfo, MemberProfile, ModerationAction,
    ModerationState, QuietHours, RoleWrite, SignedEvent, SocialSettings, SyncCursor, ThreadView,
};
use ovvc_ipc::{
    CAP_AUDIO_DEVICES, CAP_CAPABILITIES, CAP_CHANNEL_EVENTS_AFTER, CAP_COMMUNE_DELETE, CAP_EMOJI,
    CAP_EVENTS_AFTER, CAP_LOW_BANDWIDTH, CAP_MODERATION, CAP_PERMISSIONS, CAP_READ_CURSOR,
    CAP_ROLE_WRITE, DaemonCapabilities, DaemonClient, DaemonEvent, DaemonStatusDto, Endpoint,
    ErrorKind, IPC_PROTOCOL, NotificationReason, NotificationSettings, Op, PolicyView, Reply,
    VoiceAudioStats, endpoint_ready, protocol_major,
};
#[cfg(unix)]
use ovvc_ipc::{default_socket_path, read_daemon_info};
use tokio::sync::broadcast;
use tokio::task::JoinHandle;

/// Default deadline for one daemon request.
const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Blob ops move the whole attachment over the socket or a peer link, so they
/// get a much longer deadline than a control request.
const BLOB_CALL_TIMEOUT: Duration = Duration::from_secs(120);

impl Frontend for RemoteClient {
    fn author_id(&self) -> AuthorId {
        RemoteClient::author_id(self)
    }

    fn daemon_status(&self) -> ClientResult<DaemonStatusDto> {
        RemoteClient::daemon_status(self)
    }

    fn list_guilds(&self) -> ClientResult<Vec<GuildMeta>> {
        RemoteClient::list_guilds(self)
    }

    fn find_guild(&self, needle: &str) -> ClientResult<GuildMeta> {
        RemoteClient::find_guild(self, needle)
    }

    fn create_guild(&self, name: &str) -> ClientResult<GuildMeta> {
        RemoteClient::create_guild(self, name)
    }

    fn create_channel(&self, guild_id: GuildId, name: &str) -> ClientResult<ChannelMeta> {
        RemoteClient::create_channel(self, guild_id, name)
    }

    fn create_channel_in(
        &self,
        guild_id: GuildId,
        name: &str,
        kind: ChannelKind,
        parent: Option<ChannelId>,
    ) -> ClientResult<ChannelMeta> {
        RemoteClient::create_channel_in(self, guild_id, name, kind, parent)
    }

    fn create_category(&self, guild_id: GuildId, name: &str) -> ClientResult<CategoryMeta> {
        RemoteClient::create_category(self, guild_id, name)
    }

    fn rename_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        name: &str,
    ) -> ClientResult<()> {
        RemoteClient::rename_channel(self, guild_id, channel_id, name)
    }

    fn move_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        parent: Option<ChannelId>,
    ) -> ClientResult<()> {
        RemoteClient::move_channel(self, guild_id, channel_id, parent)
    }

    fn list_categories(&self, guild_id: GuildId) -> ClientResult<Vec<CategoryMeta>> {
        RemoteClient::list_categories(self, guild_id)
    }

    fn list_channel_views(&self, guild_id: GuildId) -> ClientResult<Vec<ChannelView>> {
        RemoteClient::list_channel_views(self, guild_id)
    }

    fn search(
        &self,
        guild_id: GuildId,
        query: &str,
        limit: usize,
    ) -> ClientResult<Vec<ovvc_ipc::SearchHit>> {
        RemoteClient::search(self, guild_id, query, limit)
    }

    fn control_join(
        &self,
        guild_id: GuildId,
        session_id: SessionId,
        display_name: &str,
    ) -> ClientResult<()> {
        RemoteClient::control_join(self, guild_id, session_id, display_name)
    }

    fn set_presence(&self, guild_id: GuildId, status: PresenceStatus) -> ClientResult<()> {
        RemoteClient::set_presence(self, guild_id, status)
    }

    fn voice_join(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
    ) -> ClientResult<VoiceSnapshot> {
        RemoteClient::voice_join(self, guild_id, channel_id, muted, deafened, push_to_talk)
    }

    fn voice_leave(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<VoiceSnapshot>> {
        RemoteClient::voice_leave(self, guild_id, channel_id)
    }

    fn set_voice_state(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        state: VoiceMemberState,
    ) -> ClientResult<VoiceSnapshot> {
        RemoteClient::set_voice_state(self, guild_id, channel_id, state)
    }

    fn set_push_to_talk_held(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        held: bool,
    ) -> ClientResult<()> {
        RemoteClient::set_push_to_talk_held(self, guild_id, channel_id, held)
    }

    fn voice_snapshot(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<VoiceSnapshot>> {
        RemoteClient::voice_snapshot(self, guild_id, channel_id)
    }

    fn voice_audio(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<VoiceAudioStats>> {
        RemoteClient::voice_audio(self, guild_id, channel_id)
    }

    fn start_video(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        source: ovvc_ipc::VideoSourceKind,
    ) -> ClientResult<()> {
        RemoteClient::start_video(self, guild_id, channel_id, source)
    }

    fn stop_video(&self, guild_id: GuildId, channel_id: ChannelId) -> ClientResult<()> {
        RemoteClient::stop_video(self, guild_id, channel_id)
    }

    fn policy(&self, guild_id: GuildId) -> ClientResult<PolicyView> {
        RemoteClient::policy(self, guild_id)
    }

    fn notification_settings(&self) -> ClientResult<NotificationSettings> {
        RemoteClient::notification_settings(self)
    }

    fn set_desktop_notifications(&self, enabled: bool) -> ClientResult<()> {
        RemoteClient::set_desktop_notifications(self, enabled)
    }

    fn set_do_not_disturb(&self, enabled: bool) -> ClientResult<()> {
        RemoteClient::set_do_not_disturb(self, enabled)
    }

    fn set_quiet_hours(&self, quiet_hours: Option<QuietHours>) -> ClientResult<()> {
        RemoteClient::set_quiet_hours(self, quiet_hours)
    }

    fn set_channel_muted(&self, channel_id: ChannelId, muted: bool) -> ClientResult<()> {
        RemoteClient::set_channel_muted(self, channel_id, muted)
    }

    fn set_guild_muted(&self, guild_id: GuildId, muted: bool) -> ClientResult<()> {
        RemoteClient::set_guild_muted(self, guild_id, muted)
    }

    fn list_channels(&self, guild_id: GuildId) -> ClientResult<Vec<ChannelMeta>> {
        RemoteClient::list_channels(self, guild_id)
    }

    fn find_channel(&self, guild_id: GuildId, needle: &str) -> ClientResult<ChannelMeta> {
        RemoteClient::find_channel(self, guild_id, needle)
    }

    fn default_channel(&self, guild_id: GuildId) -> ClientResult<ChannelMeta> {
        RemoteClient::default_channel(self, guild_id)
    }

    fn list_members(&self, guild_id: GuildId) -> ClientResult<Vec<MemberInfo>> {
        RemoteClient::list_members(self, guild_id)
    }

    fn get_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<ChannelMeta>> {
        RemoteClient::get_channel(self, guild_id, channel_id)
    }

    fn get_member(&self, guild_id: GuildId, author: AuthorId) -> ClientResult<Option<MemberInfo>> {
        RemoteClient::get_member(self, guild_id, author)
    }

    fn set_display_name(&self, guild_id: GuildId, display_name: &str) -> ClientResult<()> {
        RemoteClient::set_display_name(self, guild_id, display_name)
    }

    fn set_profile(
        &self,
        guild_id: GuildId,
        about: &str,
        pronouns: &str,
        links: &[String],
        avatar: Option<AttachmentId>,
    ) -> ClientResult<SignedEvent> {
        RemoteClient::set_profile(self, guild_id, about, pronouns, links, avatar)
    }

    fn member_profile(&self, guild_id: GuildId, author: AuthorId) -> ClientResult<MemberProfile> {
        RemoteClient::member_profile(self, guild_id, author)
    }

    fn direct_peer(&self, guild_id: GuildId) -> ClientResult<Option<AuthorId>> {
        RemoteClient::direct_peer(self, guild_id)
    }

    fn list_direct_messages(&self) -> ClientResult<Vec<DirectConversation>> {
        RemoteClient::list_direct_messages(self)
    }

    fn open_direct_message(&self, context: GuildId, peer: AuthorId) -> ClientResult<GuildMeta> {
        RemoteClient::open_direct_message(self, context, peer)
    }

    fn list_friends(&self) -> ClientResult<Vec<FriendEntry>> {
        RemoteClient::list_friends(self)
    }

    fn social_settings(&self) -> ClientResult<SocialSettings> {
        RemoteClient::social_settings(self)
    }

    fn set_social_settings(&self, settings: SocialSettings) -> ClientResult<SocialSettings> {
        RemoteClient::set_social_settings(self, settings)
    }

    fn send_friend_request(&self, guild_id: GuildId, peer: AuthorId) -> ClientResult<SignedEvent> {
        RemoteClient::send_friend_request(self, guild_id, peer)
    }

    fn respond_friend_request(
        &self,
        guild_id: GuildId,
        peer: AuthorId,
        accepted: bool,
    ) -> ClientResult<SignedEvent> {
        RemoteClient::respond_friend_request(self, guild_id, peer, accepted)
    }

    fn block_peer(&self, peer: AuthorId) -> ClientResult<Vec<FriendEntry>> {
        RemoteClient::block_peer(self, peer)
    }

    fn unblock_peer(&self, peer: AuthorId) -> ClientResult<Vec<FriendEntry>> {
        RemoteClient::unblock_peer(self, peer)
    }

    fn history(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: usize,
    ) -> ClientResult<Vec<SignedEvent>> {
        RemoteClient::history(self, guild_id, channel_id, limit)
    }

    fn history_before(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<SyncCursor>,
        limit: usize,
    ) -> ClientResult<EventPage> {
        RemoteClient::history_before(self, guild_id, channel_id, cursor, limit)
    }

    fn mark_read(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
    ) -> ClientResult<()> {
        RemoteClient::mark_read(self, guild_id, channel_id, event_id)
    }

    fn unread_counts(&self, guild_id: GuildId) -> ClientResult<HashMap<ChannelId, usize>> {
        RemoteClient::unread_counts(self, guild_id)
    }

    fn post_message_full(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
    ) -> ClientResult<SignedEvent> {
        RemoteClient::post_message_full(self, guild_id, channel_id, body, reply_to, mentions)
    }

    fn post_message_rich(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
        attachments: &[Attachment],
    ) -> ClientResult<SignedEvent> {
        RemoteClient::post_message_rich(
            self,
            guild_id,
            channel_id,
            body,
            reply_to,
            mentions,
            attachments,
        )
    }

    fn edit_message(
        &self,
        guild_id: GuildId,
        target: EventId,
        body: &str,
    ) -> ClientResult<SignedEvent> {
        RemoteClient::edit_message(self, guild_id, target, body)
    }

    fn delete_message(&self, guild_id: GuildId, target: EventId) -> ClientResult<SignedEvent> {
        RemoteClient::delete_message(self, guild_id, target)
    }

    fn add_reaction(
        &self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
    ) -> ClientResult<SignedEvent> {
        RemoteClient::add_reaction(self, guild_id, target, emoji)
    }

    fn remove_reaction(
        &self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
    ) -> ClientResult<SignedEvent> {
        RemoteClient::remove_reaction(self, guild_id, target, emoji)
    }

    fn put_blob(&self, bytes: &[u8]) -> ClientResult<AttachmentId> {
        RemoteClient::put_blob(self, bytes)
    }

    fn get_blob(&self, id: AttachmentId) -> ClientResult<Option<Vec<u8>>> {
        RemoteClient::get_blob(self, id)
    }

    fn has_blob(&self, id: AttachmentId) -> ClientResult<bool> {
        RemoteClient::has_blob(self, id)
    }

    fn fetch_blob(&self, guild_id: GuildId, id: AttachmentId) -> ClientResult<Vec<u8>> {
        RemoteClient::fetch_blob(self, guild_id, id)
    }

    fn create_invite(
        &self,
        guild_id: GuildId,
        peers: Vec<String>,
        expires_in_secs: Option<u64>,
    ) -> ClientResult<Invite> {
        RemoteClient::create_invite(self, guild_id, peers, expires_in_secs)
    }

    fn peer_id(&self, guild_id: GuildId) -> Option<PeerId> {
        RemoteClient::peer_id(self, guild_id)
    }

    fn subscribe(&self) -> broadcast::Receiver<ClientEvent> {
        RemoteClient::subscribe(self)
    }

    fn connect<'a>(
        &'a self,
        guild_id: GuildId,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<()>> {
        self.connect_async(guild_id, options)
    }

    fn join_guild<'a>(
        &'a self,
        invite: &'a Invite,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<GuildMeta>> {
        self.join_guild_async(invite, options)
    }

    fn disconnect(&self, guild_id: GuildId) {
        RemoteClient::disconnect(self, guild_id);
    }

    fn audio_devices(&self) -> ClientResult<AudioDeviceState> {
        RemoteClient::audio_devices(self)
    }

    fn set_audio_devices(
        &self,
        capture_device: &str,
        playback_device: &str,
    ) -> ClientResult<AudioDeviceState> {
        RemoteClient::set_audio_devices(self, capture_device, playback_device)
    }
}

/// How [`RemoteClient::connect`] reaches the daemon.
#[derive(Debug, Clone)]
pub struct ConnectOptions {
    /// Start `ovvc-daemon` when nothing is listening on the endpoint.
    pub spawn_daemon: bool,
    /// Ask a freshly spawned daemon to bring the peer network up (`--online`).
    /// Interactive frontends set this; a one-shot CLI command leaves it off,
    /// because `ovvc history` should not start listening for peers.
    pub online: bool,
    /// Override endpoint discovery. By default the record in `daemon.json` is
    /// used when this platform supports it, falling back to the per-user
    /// endpoint.
    pub endpoint: Option<Endpoint>,
    /// Unix socket override, kept as a path for existing frontends and tests.
    /// `endpoint` wins when both are set.
    pub socket: Option<PathBuf>,
    /// Configuration file handed to a daemon this frontend spawns. Without
    /// this, `--config` on the frontend would be lost the moment it started
    /// the daemon, and the daemon would read the user config instead.
    pub config: Option<PathBuf>,
    /// Named configuration profile handed to a spawned daemon, for the same
    /// reason as `config`.
    pub profile: Option<String>,
    /// How long to wait for the handshake.
    pub timeout: Duration,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            spawn_daemon: true,
            online: false,
            endpoint: None,
            socket: None,
            config: None,
            profile: None,
            timeout: Duration::from_secs(10),
        }
    }
}

/// A frontend client that talks to the local daemon over its transport.
pub struct RemoteClient {
    client: DaemonClient,
    events: broadcast::Sender<ClientEvent>,
    forwarder: JoinHandle<()>,
    author_id: AuthorId,
    public_key_hex: String,
    peer_id: Option<String>,
    data_dir: PathBuf,
    endpoint: Endpoint,
    /// Kept last so it is shut down after the handles above.
    runtime: Option<tokio::runtime::Runtime>,
}

impl RemoteClient {
    /// Attach to the daemon for `data_dir`, starting one if allowed and
    /// needed. Blocks until the handshake completes.
    pub fn attach(data_dir: impl AsRef<Path>, options: ConnectOptions) -> ClientResult<Self> {
        let data_dir = data_dir.as_ref().to_path_buf();
        let endpoint = ovvc_ipc::resolve_endpoint(
            &data_dir,
            options.endpoint.clone(),
            options.socket.as_deref(),
        );
        // Refuse the other platform's transport before spawning a daemon that
        // cannot bind it. Every frontend attaches through here, so this is the
        // one guard they all get.
        ovvc_ipc::require_supported(&endpoint)
            .map_err(|error| ClientError::Network(anyhow!(error)))?;

        if options.spawn_daemon && !endpoint_ready(&endpoint, Duration::from_millis(600)) {
            spawn_daemon(
                &data_dir,
                &endpoint,
                options.online,
                options.config.as_deref(),
                options.profile.as_deref(),
            )?;
        }

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("ovvc-remote")
            .build()
            .map_err(|error| {
                ClientError::Network(anyhow!("creating the frontend runtime: {error}"))
            })?;

        let client = {
            let _enter = runtime.enter();
            DaemonClient::new(endpoint.clone())
        };
        let connection = match drive(&runtime, client.wait_connected(options.timeout)) {
            Ok(connection) => connection,
            Err(error) => {
                // A rejected handshake and a protocol major mismatch both end
                // the connection before it is ever marked connected. Surface
                // the supervisor's last reason, which names what the daemon
                // refused, instead of a bare timeout.
                let state = client.state();
                let reason = state.last_error.unwrap_or(error.message);
                return Err(ClientError::Network(anyhow!(
                    "daemon at {endpoint} could not be attached: {reason}"
                )));
            }
        };
        let welcome = match connection.daemon {
            Some(welcome) => welcome,
            None => {
                return Err(ClientError::Network(anyhow!(
                    "daemon at {endpoint} did not send a welcome"
                )));
            }
        };
        if protocol_major(&welcome.protocol) != protocol_major(IPC_PROTOCOL) {
            return Err(ClientError::Network(anyhow!(
                "daemon at {endpoint} speaks IPC protocol {:?}, this client speaks {IPC_PROTOCOL}",
                welcome.protocol
            )));
        }

        let (events, _) = broadcast::channel(1024);
        let mut daemon_events = client.subscribe();
        let forward = events.clone();
        let forwarder = runtime.spawn(async move {
            loop {
                if !forward_client_event(&forward, daemon_events.recv().await) {
                    break;
                }
            }
        });

        Ok(Self {
            client,
            events,
            forwarder,
            author_id: welcome.author_id,
            public_key_hex: welcome.public_key_hex,
            peer_id: welcome.peer_id,
            data_dir,
            endpoint,
            runtime: Some(runtime),
        })
    }

    pub fn author_id(&self) -> AuthorId {
        self.author_id
    }

    /// The daemon's version and process details, for a frontend status line.
    pub fn daemon_status(&self) -> ClientResult<DaemonStatusDto> {
        match self.call(Op::Status)? {
            Reply::Status(status) => Ok(status),
            other => Err(unexpected(other)),
        }
    }

    /// What the daemon build compiled and selected, `None` when the daemon is
    /// older than the capability report and did not advertise it.
    ///
    /// The handshake decides this, so a new client never sends an op an older
    /// daemon cannot parse.
    pub fn daemon_capabilities(&self) -> ClientResult<Option<DaemonCapabilities>> {
        let supported = self
            .client
            .state()
            .capabilities
            .iter()
            .any(|name| name == CAP_CAPABILITIES);
        if !supported {
            return Ok(None);
        }
        match self.call(Op::Capabilities)? {
            Reply::Capabilities(capabilities) => Ok(Some(capabilities)),
            other => Err(unexpected(other)),
        }
    }

    /// The IPC protocol the daemon named in its `Welcome`, for a caller that
    /// wants to explain a version mismatch instead of only seeing the
    /// handshake refusal.
    pub fn daemon_protocol(&self) -> Option<String> {
        self.client.state().daemon.map(|welcome| welcome.protocol)
    }

    /// Every capability name the daemon advertised in its `Welcome`.
    ///
    /// The SDK derives its own bitmask from this list; it never sends a
    /// capability name of its own, because the daemon rejects unknown client
    /// names and the registry is closed.
    pub fn daemon_capability_names(&self) -> Vec<String> {
        self.client.state().capabilities
    }

    /// Whether the daemon advertised `capability` in its `Welcome`.
    fn supports(&self, capability: &str) -> bool {
        self.client
            .state()
            .capabilities
            .iter()
            .any(|name| name == capability)
    }

    /// Turn the daemon's low-bandwidth transport profile on or off.
    ///
    /// The flag only changes frames the daemon sends and caps media for calls
    /// it starts. It never changes event signatures: `signatures = "ed25519"`
    /// is a configuration-file choice that applies at daemon start, so a
    /// frontend cannot silently downgrade authenticity.
    pub fn set_low_bandwidth(&self, enabled: bool) -> ClientResult<()> {
        if !self.supports(CAP_LOW_BANDWIDTH) {
            return Err(ClientError::Network(anyhow!(
                "this daemon does not advertise the low-bandwidth capability; \
                 set [low_bandwidth] enabled = true in the configuration and restart it"
            )));
        }
        match self.call(Op::SetLowBandwidth { enabled })? {
            Reply::Unit => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    /// The audio devices and the current capture and playback choice.
    ///
    /// The handshake decides this, so a daemon that predates the picker is
    /// never sent an op it cannot decode.
    pub fn audio_devices(&self) -> ClientResult<AudioDeviceState> {
        if !self.supports(CAP_AUDIO_DEVICES) {
            return Err(ClientError::Network(anyhow!(
                "this daemon does not advertise the audio-devices capability"
            )));
        }
        match self.call(Op::ListAudioDevices)? {
            Reply::AudioDevices {
                devices,
                capture_device,
                playback_device,
            } => Ok(AudioDeviceState {
                devices,
                capture_device,
                playback_device,
            }),
            other => Err(unexpected(other)),
        }
    }

    /// Choose the capture and playback devices and return the refreshed state.
    pub fn set_audio_devices(
        &self,
        capture_device: &str,
        playback_device: &str,
    ) -> ClientResult<AudioDeviceState> {
        if !self.supports(CAP_AUDIO_DEVICES) {
            return Err(ClientError::Network(anyhow!(
                "this daemon does not advertise the audio-devices capability"
            )));
        }
        match self.call(Op::SetAudioDevices {
            capture_device: capture_device.to_string(),
            playback_device: playback_device.to_string(),
        })? {
            Reply::AudioDevices {
                devices,
                capture_device,
                playback_device,
            } => Ok(AudioDeviceState {
                devices,
                capture_device,
                playback_device,
            }),
            other => Err(unexpected(other)),
        }
    }

    pub fn public_key_hex(&self) -> &str {
        &self.public_key_hex
    }

    /// The daemon's transport peer id, as announced during the handshake.
    pub fn daemon_peer_id(&self) -> Option<&str> {
        self.peer_id.as_deref()
    }

    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// The transport this client attached to.
    pub fn endpoint(&self) -> &Endpoint {
        &self.endpoint
    }

    /// The Unix socket path, when the daemon uses the Unix transport.
    ///
    /// Kept for the existing Unix frontends and tests; new code should use
    /// [`Self::endpoint`] so it works on both transports.
    #[cfg(unix)]
    pub fn socket(&self) -> &Path {
        self.endpoint
            .as_path()
            .expect("a Unix remote client has a socket path")
    }

    pub fn list_guilds(&self) -> ClientResult<Vec<GuildMeta>> {
        match self.call(Op::ListGuilds)? {
            Reply::Guilds(guilds) => Ok(guilds),
            other => Err(unexpected(other)),
        }
    }

    pub fn get_guild(&self, guild_id: GuildId) -> ClientResult<Option<GuildMeta>> {
        match self.call(Op::GetGuild { guild_id })? {
            Reply::Guild(guild) => Ok(guild),
            other => Err(unexpected(other)),
        }
    }

    pub fn find_guild(&self, needle: &str) -> ClientResult<GuildMeta> {
        let needle = needle.trim();
        if let Ok(id) = needle.parse::<GuildId>()
            && let Some(guild) = self.get_guild(id)?
        {
            return Ok(guild);
        }
        ovvc_client_api::find_guild_among(&self.list_guilds()?, needle).map_err(ClientError::Core)
    }

    pub fn create_guild(&self, name: &str) -> ClientResult<GuildMeta> {
        match self.call(Op::CreateGuild {
            name: name.to_string(),
        })? {
            Reply::GuildCreated(guild) => Ok(guild),
            other => Err(unexpected(other)),
        }
    }

    pub fn list_channels(&self, guild_id: GuildId) -> ClientResult<Vec<ChannelMeta>> {
        match self.call(Op::ListChannels { guild_id })? {
            Reply::Channels(channels) => Ok(channels),
            other => Err(unexpected(other)),
        }
    }

    pub fn find_channel(&self, guild_id: GuildId, needle: &str) -> ClientResult<ChannelMeta> {
        ovvc_client_api::find_channel_among(&self.list_channels(guild_id)?, needle)
            .map_err(ClientError::Core)
    }

    pub fn default_channel(&self, guild_id: GuildId) -> ClientResult<ChannelMeta> {
        ovvc_client_api::default_channel_among(&self.list_channels(guild_id)?, guild_id)
            .map_err(ClientError::Core)
    }

    pub fn create_channel(&self, guild_id: GuildId, name: &str) -> ClientResult<ChannelMeta> {
        match self.call(Op::CreateChannel {
            guild_id,
            name: name.to_string(),
        })? {
            Reply::Channel(channel) => Ok(channel),
            other => Err(unexpected(other)),
        }
    }

    pub fn create_channel_in(
        &self,
        guild_id: GuildId,
        name: &str,
        kind: ChannelKind,
        parent: Option<ChannelId>,
    ) -> ClientResult<ChannelMeta> {
        match self.call(Op::CreateChannelIn {
            guild_id,
            name: name.to_string(),
            kind,
            parent,
        })? {
            Reply::Channel(channel) => Ok(channel),
            other => Err(unexpected(other)),
        }
    }

    pub fn create_thread(
        &self,
        guild_id: GuildId,
        name: &str,
        parent_message: EventId,
    ) -> ClientResult<ChannelMeta> {
        match self.call(Op::CreateThread {
            guild_id,
            name: name.to_string(),
            parent_message,
        })? {
            Reply::Channel(channel) => Ok(channel),
            other => Err(unexpected(other)),
        }
    }

    pub fn list_threads(
        &self,
        guild_id: GuildId,
        parent_channel: ChannelId,
        parent_message: Option<EventId>,
    ) -> ClientResult<Vec<ThreadView>> {
        match self.call(Op::ListThreads {
            guild_id,
            parent_channel,
            parent_message,
        })? {
            Reply::Threads(threads) => Ok(threads),
            other => Err(unexpected(other)),
        }
    }

    pub fn create_category(&self, guild_id: GuildId, name: &str) -> ClientResult<CategoryMeta> {
        match self.call(Op::CreateCategory {
            guild_id,
            name: name.to_string(),
        })? {
            Reply::Category(category) => Ok(category),
            other => Err(unexpected(other)),
        }
    }

    pub fn rename_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        name: &str,
    ) -> ClientResult<()> {
        self.expect_unit(Op::RenameChannel {
            guild_id,
            channel_id,
            name: name.to_string(),
        })
    }

    pub fn move_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        parent: Option<ChannelId>,
    ) -> ClientResult<()> {
        self.expect_unit(Op::MoveChannel {
            guild_id,
            channel_id,
            parent,
        })
    }

    pub fn list_categories(&self, guild_id: GuildId) -> ClientResult<Vec<CategoryMeta>> {
        match self.call(Op::ChannelTree { guild_id })? {
            Reply::ChannelTree(tree) => Ok(tree.categories),
            other => Err(unexpected(other)),
        }
    }

    pub fn list_channel_views(&self, guild_id: GuildId) -> ClientResult<Vec<ChannelView>> {
        match self.call(Op::ChannelTree { guild_id })? {
            Reply::ChannelTree(tree) => Ok(tree.channels),
            other => Err(unexpected(other)),
        }
    }

    /// Categories and channels in one round trip.
    pub fn channel_tree(
        &self,
        guild_id: GuildId,
    ) -> ClientResult<(Vec<CategoryMeta>, Vec<ChannelView>)> {
        match self.call(Op::ChannelTree { guild_id })? {
            Reply::ChannelTree(tree) => Ok((tree.categories, tree.channels)),
            other => Err(unexpected(other)),
        }
    }

    pub fn search(
        &self,
        guild_id: GuildId,
        query: &str,
        limit: usize,
    ) -> ClientResult<Vec<ovvc_ipc::SearchHit>> {
        match self.call(Op::Search {
            guild_id,
            query: query.to_string(),
            limit,
        })? {
            Reply::Search(hits) => Ok(hits),
            other => Err(unexpected(other)),
        }
    }

    pub fn control_join(
        &self,
        guild_id: GuildId,
        session_id: SessionId,
        display_name: &str,
    ) -> ClientResult<()> {
        match self.call(Op::ControlJoin {
            guild_id,
            session_id,
            display_name: display_name.to_string(),
        })? {
            Reply::Control(_) => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    pub fn control_snapshot(
        &self,
        guild_id: GuildId,
        session_id: SessionId,
    ) -> ClientResult<ovvc_control::ControlSnapshot> {
        match self.call(Op::ControlSnapshot {
            guild_id,
            session_id,
        })? {
            Reply::Control(snapshot) => Ok(snapshot),
            other => Err(unexpected(other)),
        }
    }

    pub fn set_presence(&self, guild_id: GuildId, status: PresenceStatus) -> ClientResult<()> {
        self.expect_unit(Op::SetPresence { guild_id, status })
    }

    /// Publish this author's typing state in one channel.
    ///
    /// The daemon signs a control frame with an absolute six-second expiry; a
    /// caller that stops early should send `typing = false` instead of relying
    /// on the expiry.
    pub fn set_typing(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        typing: bool,
    ) -> ClientResult<()> {
        self.expect_unit(Op::SetTyping {
            guild_id,
            channel_id,
            typing,
        })
    }

    /// Leave a control session and return the snapshot after the leave.
    pub fn control_leave(
        &self,
        guild_id: GuildId,
        session_id: SessionId,
    ) -> ClientResult<ovvc_control::ControlSnapshot> {
        match self.call(Op::ControlLeave {
            guild_id,
            session_id,
        })? {
            Reply::Control(snapshot) => Ok(snapshot),
            other => Err(unexpected(other)),
        }
    }

    pub fn voice_join(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
    ) -> ClientResult<VoiceSnapshot> {
        match self.call(Op::VoiceJoin {
            guild_id,
            channel_id,
            muted,
            deafened,
            push_to_talk,
        })? {
            Reply::Voice(Some(snapshot)) => Ok(snapshot),
            other => Err(unexpected(other)),
        }
    }

    pub fn voice_leave(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<VoiceSnapshot>> {
        match self.call(Op::VoiceLeave {
            guild_id,
            channel_id,
        })? {
            Reply::Voice(snapshot) => Ok(snapshot),
            other => Err(unexpected(other)),
        }
    }

    pub fn set_voice_state(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        state: VoiceMemberState,
    ) -> ClientResult<VoiceSnapshot> {
        match self.call(Op::SetVoiceState {
            guild_id,
            channel_id,
            muted: state.muted,
            deafened: state.deafened,
            push_to_talk: state.push_to_talk,
            speaking: state.speaking,
            video: state.video,
            screen_share: state.screen_share,
        })? {
            Reply::Voice(Some(snapshot)) => Ok(snapshot),
            other => Err(unexpected(other)),
        }
    }

    pub fn set_push_to_talk_held(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        held: bool,
    ) -> ClientResult<()> {
        self.expect_unit(Op::SetPushToTalkHeld {
            guild_id,
            channel_id,
            held,
        })
    }

    pub fn voice_snapshot(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<VoiceSnapshot>> {
        match self.call(Op::VoiceSnapshot {
            guild_id,
            channel_id,
        })? {
            Reply::Voice(snapshot) => Ok(snapshot),
            other => Err(unexpected(other)),
        }
    }

    pub fn voice_audio(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<VoiceAudioStats>> {
        match self.call(Op::VoiceAudio {
            guild_id,
            channel_id,
        })? {
            Reply::VoiceAudio(stats) => Ok(stats),
            other => Err(unexpected(other)),
        }
    }

    /// Start camera or screen capture for the local member's call.
    pub fn start_video(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        source: ovvc_ipc::VideoSourceKind,
    ) -> ClientResult<()> {
        self.expect_unit(Op::StartVideo {
            guild_id,
            channel_id,
            source,
        })
    }

    /// Stop the local member's video capture for a call.
    pub fn stop_video(&self, guild_id: GuildId, channel_id: ChannelId) -> ClientResult<()> {
        self.expect_unit(Op::StopVideo {
            guild_id,
            channel_id,
        })
    }

    /// The guild policy read model from the daemon.
    pub fn policy(&self, guild_id: GuildId) -> ClientResult<PolicyView> {
        match self.call(Op::Policy { guild_id })? {
            Reply::Policy(view) => Ok(view),
            other => Err(unexpected(other)),
        }
    }

    pub fn notification_settings(&self) -> ClientResult<NotificationSettings> {
        match self.call(Op::NotificationSettings)? {
            Reply::NotificationSettings(settings) => Ok(settings),
            other => Err(unexpected(other)),
        }
    }

    pub fn set_desktop_notifications(&self, enabled: bool) -> ClientResult<()> {
        self.expect_unit(Op::SetDesktopNotifications { enabled })
    }

    pub fn set_do_not_disturb(&self, enabled: bool) -> ClientResult<()> {
        self.expect_unit(Op::SetDoNotDisturb { enabled })
    }

    pub fn set_quiet_hours(&self, quiet_hours: Option<QuietHours>) -> ClientResult<()> {
        self.expect_unit(Op::SetQuietHours { quiet_hours })
    }

    pub fn set_channel_muted(&self, channel_id: ChannelId, muted: bool) -> ClientResult<()> {
        self.expect_unit(Op::SetChannelMuted { channel_id, muted })
    }

    pub fn set_guild_muted(&self, guild_id: GuildId, muted: bool) -> ClientResult<()> {
        self.expect_unit(Op::SetGuildMuted { guild_id, muted })
    }

    pub fn list_members(&self, guild_id: GuildId) -> ClientResult<Vec<MemberInfo>> {
        match self.call(Op::ListMembers { guild_id })? {
            Reply::Members(members) => Ok(members),
            other => Err(unexpected(other)),
        }
    }

    pub fn get_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<Option<ChannelMeta>> {
        // The daemon has no single-channel op, and a guild's channel list is
        // small enough that filtering it here costs less than another round
        // trip shape to keep in sync on both sides.
        Ok(self
            .list_channels(guild_id)?
            .into_iter()
            .find(|channel| channel.id == channel_id))
    }

    pub fn get_member(
        &self,
        guild_id: GuildId,
        author: AuthorId,
    ) -> ClientResult<Option<MemberInfo>> {
        Ok(self
            .list_members(guild_id)?
            .into_iter()
            .find(|member| member.author == author))
    }

    pub fn set_display_name(&self, guild_id: GuildId, display_name: &str) -> ClientResult<()> {
        self.expect_unit(Op::SetDisplayName {
            guild_id,
            display_name: display_name.to_string(),
        })
    }

    pub fn leave_guild(&self, guild_id: GuildId) -> ClientResult<()> {
        self.expect_unit(Op::LeaveGuild { guild_id })
    }

    /// Leave if needed, then delete this device's copy of a commune.
    pub fn delete_guild(&self, guild_id: GuildId) -> ClientResult<()> {
        if !self.supports(CAP_COMMUNE_DELETE) {
            return Err(ClientError::Network(anyhow!(
                "this daemon does not advertise the commune-delete capability"
            )));
        }
        self.expect_unit(Op::DeleteGuild { guild_id })
    }

    /// Freeze the current roster as the admitted set for an existing guild.
    ///
    /// `Some` is the signed marker the daemon wrote; `None` means the roster
    /// was already adopted with the same members. Only the founder may do it;
    /// anyone else gets the store's founder error.
    pub fn adopt_roster(&self, guild_id: GuildId) -> ClientResult<Option<SignedEvent>> {
        match self.call(Op::AdoptRoster { guild_id })? {
            Reply::OptionalEvent(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    pub fn set_profile(
        &self,
        guild_id: GuildId,
        about: &str,
        pronouns: &str,
        links: &[String],
        avatar: Option<AttachmentId>,
    ) -> ClientResult<SignedEvent> {
        match self.call(Op::SetProfile {
            guild_id,
            about: about.to_string(),
            pronouns: pronouns.to_string(),
            links: links.to_vec(),
            avatar,
        })? {
            Reply::Event(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    pub fn member_profile(
        &self,
        guild_id: GuildId,
        author: AuthorId,
    ) -> ClientResult<MemberProfile> {
        match self.call(Op::GetMember { guild_id, author })? {
            Reply::Member(profile) => Ok(profile),
            other => Err(unexpected(other)),
        }
    }

    pub fn direct_peer(&self, guild_id: GuildId) -> ClientResult<Option<AuthorId>> {
        // The daemon owns the announcement bookkeeping, so asking it for the
        // full conversation list is the faithful way to answer this remotely.
        Ok(ovvc_client_api::direct_peer_among(
            &self.list_direct_messages()?,
            guild_id,
        ))
    }

    pub fn list_direct_messages(&self) -> ClientResult<Vec<DirectConversation>> {
        match self.call(Op::ListDirectMessages)? {
            Reply::DirectMessages(conversations) => Ok(conversations),
            other => Err(unexpected(other)),
        }
    }

    pub fn open_direct_message(&self, context: GuildId, peer: AuthorId) -> ClientResult<GuildMeta> {
        match self.call(Op::OpenDirectMessage { context, peer })? {
            Reply::GuildCreated(guild) => Ok(guild),
            other => Err(unexpected(other)),
        }
    }

    pub fn list_friends(&self) -> ClientResult<Vec<FriendEntry>> {
        match self.call(Op::ListFriends)? {
            Reply::Friends(friends) => Ok(friends),
            other => Err(unexpected(other)),
        }
    }

    pub fn social_settings(&self) -> ClientResult<SocialSettings> {
        match self.call(Op::GetSocialSettings)? {
            Reply::SocialSettings(settings) => Ok(settings),
            other => Err(unexpected(other)),
        }
    }

    pub fn set_social_settings(&self, settings: SocialSettings) -> ClientResult<SocialSettings> {
        match self.call(Op::SetSocialSettings { settings })? {
            Reply::SocialSettings(settings) => Ok(settings),
            other => Err(unexpected(other)),
        }
    }

    pub fn send_friend_request(
        &self,
        guild_id: GuildId,
        peer: AuthorId,
    ) -> ClientResult<SignedEvent> {
        match self.call(Op::SendFriendRequest { guild_id, peer })? {
            Reply::Event(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    pub fn respond_friend_request(
        &self,
        guild_id: GuildId,
        peer: AuthorId,
        accepted: bool,
    ) -> ClientResult<SignedEvent> {
        match self.call(Op::RespondFriendRequest {
            guild_id,
            peer,
            accepted,
        })? {
            Reply::Event(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    pub fn block_peer(&self, peer: AuthorId) -> ClientResult<Vec<FriendEntry>> {
        match self.call(Op::BlockPeer { peer })? {
            Reply::Friends(friends) => Ok(friends),
            other => Err(unexpected(other)),
        }
    }

    pub fn unblock_peer(&self, peer: AuthorId) -> ClientResult<Vec<FriendEntry>> {
        match self.call(Op::UnblockPeer { peer })? {
            Reply::Friends(friends) => Ok(friends),
            other => Err(unexpected(other)),
        }
    }

    /// Start or join the one-to-one voice call in a direct-message guild.
    ///
    /// The daemon finds or creates the call channel and joins it through the
    /// same path as [`Self::voice_join`], so the returned snapshot is the call
    /// after the join. A frontend checks the `dm-call` capability first; the
    /// SDK does that on its own surface.
    pub fn start_dm_call(&self, guild_id: GuildId) -> ClientResult<(ChannelId, VoiceSnapshot)> {
        match self.call(Op::StartDmCall { guild_id })? {
            Reply::DmCall {
                channel_id,
                snapshot,
            } => Ok((channel_id, snapshot)),
            other => Err(unexpected(other)),
        }
    }

    pub fn history(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: usize,
    ) -> ClientResult<Vec<SignedEvent>> {
        match self.call(Op::History {
            guild_id,
            channel_id,
            limit,
        })? {
            Reply::Events(events) => Ok(events),
            other => Err(unexpected(other)),
        }
    }

    pub fn history_before(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<SyncCursor>,
        limit: usize,
    ) -> ClientResult<EventPage> {
        match self.call(Op::HistoryBefore {
            guild_id,
            channel_id,
            cursor,
            limit,
        })? {
            Reply::HistoryPage(page) => Ok(page),
            other => Err(unexpected(other)),
        }
    }

    /// One event by id, `None` when this daemon's store does not have it.
    pub fn get_event(
        &self,
        guild_id: GuildId,
        event_id: EventId,
    ) -> ClientResult<Option<SignedEvent>> {
        match self.call(Op::GetEvent { guild_id, event_id })? {
            Reply::OptionalEvent(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    /// Walk a guild's whole log forwards from `cursor`, oldest first.
    ///
    /// `None` starts at the beginning. The handshake decides this, so a daemon
    /// that predates the forward pages is never sent an op it cannot decode.
    pub fn events_after(
        &self,
        guild_id: GuildId,
        cursor: Option<SyncCursor>,
        limit: usize,
    ) -> ClientResult<EventPage> {
        if !self.supports(CAP_EVENTS_AFTER) {
            return Err(ClientError::Network(anyhow!(
                "this daemon does not advertise the events-after capability"
            )));
        }
        match self.call(Op::EventsAfter {
            guild_id,
            cursor,
            limit,
        })? {
            Reply::HistoryPage(page) => Ok(page),
            other => Err(unexpected(other)),
        }
    }

    /// Walk one channel's log forwards from `cursor`, oldest first.
    pub fn channel_events_after(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<SyncCursor>,
        limit: usize,
    ) -> ClientResult<EventPage> {
        if !self.supports(CAP_CHANNEL_EVENTS_AFTER) {
            return Err(ClientError::Network(anyhow!(
                "this daemon does not advertise the channel-events-after capability"
            )));
        }
        match self.call(Op::ChannelEventsAfter {
            guild_id,
            channel_id,
            cursor,
            limit,
        })? {
            Reply::HistoryPage(page) => Ok(page),
            other => Err(unexpected(other)),
        }
    }

    /// The stored read watermark for this client's author in one channel.
    ///
    /// It is [`SyncCursor::start`] when nothing was marked. Only the local
    /// author is read; the op carries no author id.
    pub fn read_cursor(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> ClientResult<SyncCursor> {
        if !self.supports(CAP_READ_CURSOR) {
            return Err(ClientError::Network(anyhow!(
                "this daemon does not advertise the read-cursor capability"
            )));
        }
        match self.call(Op::ReadCursor {
            guild_id,
            channel_id,
        })? {
            Reply::ReadCursor { cursor } => Ok(cursor),
            other => Err(unexpected(other)),
        }
    }

    /// Apply one durable role write on the daemon.
    ///
    /// `Some` is the signed event the daemon wrote. `None` is
    /// [`RoleWrite::OverrideClear`], whose reply is `Unit`; the clear still
    /// writes a `ChannelOverrideCleared` event, which arrives on the event
    /// stream like any other write. A daemon that predates the role-write op
    /// is refused before any request is sent.
    pub fn role_write(
        &self,
        guild_id: GuildId,
        write: RoleWrite,
    ) -> ClientResult<Option<SignedEvent>> {
        if !self.supports(CAP_ROLE_WRITE) {
            return Err(ClientError::Network(anyhow!(
                "this daemon does not advertise the role-write capability"
            )));
        }
        match self.call(Op::RoleWrite { guild_id, write })? {
            Reply::Event(event) => Ok(Some(event)),
            Reply::Unit => Ok(None),
            other => Err(unexpected(other)),
        }
    }

    /// Apply one durable custom-emoji write on the daemon.
    ///
    /// The daemon signs as its local identity and appends through the ordinary
    /// local gate, so the same `MANAGE_EXPRESSIONS` rule an imported event
    /// meets applies here. A daemon that predates the emoji op is refused
    /// before any request is sent.
    pub fn emoji_write(&self, guild_id: GuildId, write: EmojiWrite) -> ClientResult<SignedEvent> {
        if !self.supports(CAP_EMOJI) {
            return Err(ClientError::Network(anyhow!(
                "this daemon does not advertise the emoji capability"
            )));
        }
        match self.call(Op::EmojiWrite { guild_id, write })? {
            Reply::Event(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    /// Every live custom emoji and sticker in one guild.
    ///
    /// A daemon that predates the emoji read model refuses before any request
    /// is sent.
    pub fn list_emojis(&self, guild_id: GuildId) -> ClientResult<Vec<CustomEmoji>> {
        if !self.supports(CAP_EMOJI) {
            return Err(ClientError::Network(anyhow!(
                "this daemon does not advertise the emoji capability"
            )));
        }
        match self.call(Op::EmojiList { guild_id })? {
            Reply::Emojis(emojis) => Ok(emojis),
            other => Err(unexpected(other)),
        }
    }

    /// Apply one durable moderation action on the daemon.
    ///
    /// The signed event the daemon wrote is returned. A daemon that predates
    /// the moderation op is refused before any request is sent.
    pub fn moderation(
        &self,
        guild_id: GuildId,
        action: ModerationAction,
    ) -> ClientResult<SignedEvent> {
        if !self.supports(CAP_MODERATION) {
            return Err(ClientError::Network(anyhow!(
                "this daemon does not advertise the moderation capability"
            )));
        }
        match self.call(Op::Moderation { guild_id, action })? {
            Reply::Event(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    /// The local author's own active ban/timeout state on the daemon.
    ///
    /// An expired action is filtered out. A daemon that predates the
    /// moderation read model refuses before any request is sent.
    pub fn moderation_state(&self, guild_id: GuildId) -> ClientResult<ModerationState> {
        if !self.supports(CAP_MODERATION) {
            return Err(ClientError::Network(anyhow!(
                "this daemon does not advertise the moderation capability"
            )));
        }
        match self.call(Op::ModerationState { guild_id })? {
            Reply::ModerationState(state) => Ok(state),
            other => Err(unexpected(other)),
        }
    }

    /// The effective permission bits the local author holds in one channel.
    ///
    /// The founder and an administrator answer `u64::MAX`. A daemon that
    /// predates the roles read model refuses before any request is sent.
    pub fn permissions(&self, guild_id: GuildId, channel_id: ChannelId) -> ClientResult<u64> {
        if !self.supports(CAP_PERMISSIONS) {
            return Err(ClientError::Network(anyhow!(
                "this daemon does not advertise the permissions capability"
            )));
        }
        match self.call(Op::Permissions {
            guild_id,
            channel_id,
        })? {
            Reply::Permissions { bits } => Ok(bits),
            other => Err(unexpected(other)),
        }
    }

    pub fn mark_read(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
    ) -> ClientResult<()> {
        match self.call(Op::MarkRead {
            guild_id,
            channel_id,
            event_id,
        })? {
            // The daemon replies with the signed marker; the frontend only
            // needs to know it was accepted.
            Reply::Event(_) => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    pub fn unread_counts(&self, guild_id: GuildId) -> ClientResult<HashMap<ChannelId, usize>> {
        match self.call(Op::UnreadCounts { guild_id })? {
            Reply::Unread(counts) => Ok(counts),
            other => Err(unexpected(other)),
        }
    }

    pub fn post_message_full(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
    ) -> ClientResult<SignedEvent> {
        match self.call(Op::PostMessageFull {
            guild_id,
            channel_id,
            body: body.to_string(),
            reply_to,
            mentions: mentions.to_vec(),
        })? {
            Reply::Event(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    pub fn post_message_rich(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
        attachments: &[Attachment],
    ) -> ClientResult<SignedEvent> {
        match self.call(Op::PostMessageRich {
            guild_id,
            channel_id,
            body: body.to_string(),
            reply_to,
            mentions: mentions.to_vec(),
            attachments: attachments.to_vec(),
        })? {
            Reply::Event(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    pub fn put_blob(&self, bytes: &[u8]) -> ClientResult<AttachmentId> {
        match self.call_timeout(
            Op::PutBlob {
                bytes: bytes.to_vec(),
            },
            BLOB_CALL_TIMEOUT,
        )? {
            Reply::BlobId(id) => Ok(id),
            other => Err(unexpected(other)),
        }
    }

    pub fn get_blob(&self, id: AttachmentId) -> ClientResult<Option<Vec<u8>>> {
        match self.call_timeout(Op::GetBlob { hash: id }, BLOB_CALL_TIMEOUT)? {
            Reply::Blob(bytes) => Ok(bytes),
            other => Err(unexpected(other)),
        }
    }

    pub fn has_blob(&self, id: AttachmentId) -> ClientResult<bool> {
        match self.call(Op::HasBlob { hash: id })? {
            Reply::Bool(present) => Ok(present),
            other => Err(unexpected(other)),
        }
    }

    pub fn fetch_blob(&self, guild_id: GuildId, id: AttachmentId) -> ClientResult<Vec<u8>> {
        // The daemon holds the node, so the download happens there and only the
        // finished bytes cross the socket. See the trait doc for why this blocks.
        match self.call_timeout(Op::FetchBlob { guild_id, hash: id }, BLOB_CALL_TIMEOUT)? {
            Reply::Blob(Some(bytes)) => Ok(bytes),
            Reply::Blob(None) => Err(ClientError::Network(anyhow!(
                "the daemon returned no bytes for {id}"
            ))),
            other => Err(unexpected(other)),
        }
    }

    pub fn edit_message(
        &self,
        guild_id: GuildId,
        target: EventId,
        body: &str,
    ) -> ClientResult<SignedEvent> {
        match self.call(Op::EditMessage {
            guild_id,
            target,
            body: body.to_string(),
        })? {
            Reply::Event(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    pub fn delete_message(&self, guild_id: GuildId, target: EventId) -> ClientResult<SignedEvent> {
        match self.call(Op::DeleteMessage { guild_id, target })? {
            Reply::Event(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    pub fn add_reaction(
        &self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
    ) -> ClientResult<SignedEvent> {
        match self.call(Op::AddReaction {
            guild_id,
            target,
            emoji: emoji.to_string(),
        })? {
            Reply::Event(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    pub fn remove_reaction(
        &self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
    ) -> ClientResult<SignedEvent> {
        match self.call(Op::RemoveReaction {
            guild_id,
            target,
            emoji: emoji.to_string(),
        })? {
            Reply::Event(event) => Ok(event),
            other => Err(unexpected(other)),
        }
    }

    pub fn create_invite(
        &self,
        guild_id: GuildId,
        peers: Vec<String>,
        expires_in_secs: Option<u64>,
    ) -> ClientResult<Invite> {
        match self.call(Op::CreateInvite {
            guild_id,
            peers,
            expires_in_secs,
        })? {
            Reply::Invite(invite) => Ok(invite),
            other => Err(unexpected(other)),
        }
    }

    /// The daemon's peer id for a guild, or `None` while the guild has no
    /// running network node.
    pub fn peer_id(&self, guild_id: GuildId) -> Option<PeerId> {
        let reply = self.call(Op::ConnectionState { guild_id }).ok()?;
        match reply {
            Reply::Connection(state) => state.peer_id.and_then(|peer| peer.parse().ok()),
            _ => None,
        }
    }

    pub fn lookup(&self, guild_id: GuildId, author: AuthorId) -> ClientResult<()> {
        self.expect_unit(Op::Lookup { guild_id, author })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<ClientEvent> {
        self.events.subscribe()
    }

    /// Blocking form of [`RemoteClient::connect_async`].
    pub fn connect(&self, guild_id: GuildId, options: NetworkOptions) -> ClientResult<()> {
        let runtime = self
            .runtime
            .as_ref()
            .expect("remote client used after drop");
        drive(runtime, self.connect_async(guild_id, options))
    }

    /// Blocking form of [`RemoteClient::join_guild_async`].
    pub fn join_guild(&self, invite: &Invite, options: NetworkOptions) -> ClientResult<GuildMeta> {
        let runtime = self
            .runtime
            .as_ref()
            .expect("remote client used after drop");
        drive(runtime, self.join_guild_async(invite, options))
    }

    pub fn connect_async<'a>(
        &'a self,
        guild_id: GuildId,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<()>> {
        Box::pin(async move {
            match self
                .client
                .call(Op::Connect {
                    guild_id,
                    options: options_dto(&options),
                })
                .await
                .map_err(to_client_error)?
            {
                Reply::Unit => Ok(()),
                other => Err(unexpected(other)),
            }
        })
    }

    pub fn join_guild_async<'a>(
        &'a self,
        invite: &'a Invite,
        options: NetworkOptions,
    ) -> BoxFuture<'a, ClientResult<GuildMeta>> {
        Box::pin(async move {
            let encoded = invite.encode().map_err(ClientError::Core)?;
            let reply = self
                .client
                .call(Op::JoinGuild {
                    invite: encoded,
                    options: options_dto(&options),
                })
                .await
                .map_err(to_client_error)?;
            match reply {
                Reply::Guild(Some(guild)) => Ok(guild),
                other => Err(unexpected(other)),
            }
        })
    }

    pub fn disconnect(&self, guild_id: GuildId) {
        let _ = self.call(Op::Disconnect { guild_id });
    }

    fn expect_unit(&self, op: Op) -> ClientResult<()> {
        match self.call(op)? {
            Reply::Unit => Ok(()),
            other => Err(unexpected(other)),
        }
    }

    fn call(&self, op: Op) -> ClientResult<Reply> {
        self.call_timeout(op, DEFAULT_CALL_TIMEOUT)
    }

    /// Send one request with an explicit deadline.
    ///
    /// `DaemonClient::call_timeout` turns the deadline into
    /// [`ovvc_ipc::IpcError::timeout`], so a daemon that is stopped mid-call
    /// surfaces as an error instead of hanging the frontend forever.
    fn call_timeout(&self, op: Op, timeout: Duration) -> ClientResult<Reply> {
        let runtime = self
            .runtime
            .as_ref()
            .expect("remote client used after drop");
        drive(runtime, async {
            self.client.call_timeout(op, timeout).await
        })
        .map_err(to_client_error)
    }
}

impl Drop for RemoteClient {
    fn drop(&mut self) {
        self.forwarder.abort();
        if let Some(runtime) = self.runtime.take() {
            // The TUI holds this value inside its own async runtime, where
            // dropping a runtime would block or panic.
            runtime.shutdown_background();
        }
    }
}

/// Run `future` on a private runtime from synchronous code.
///
/// Inside an async context the current worker is released first; this assumes
/// a multi-threaded runtime, which every ovvc frontend uses.
fn drive<F: Future>(runtime: &tokio::runtime::Runtime, future: F) -> F::Output {
    match tokio::runtime::Handle::try_current() {
        Ok(_) => tokio::task::block_in_place(|| runtime.block_on(future)),
        Err(_) => runtime.block_on(future),
    }
}

fn to_client_error(error: ovvc_ipc::IpcError) -> ClientError {
    match error.kind {
        ErrorKind::NotFound => ClientError::Core(CoreError::NotFound(error.message)),
        ErrorKind::InvalidInput => ClientError::Core(CoreError::InvalidInput(error.message)),
        ErrorKind::NotConnected => ClientError::Network(anyhow!(
            "{}; run `ovvc-daemon --data-dir <dir>` or start a frontend that spawns it",
            error.message
        )),
        _ => ClientError::Network(anyhow!(error.message)),
    }
}

fn unexpected(reply: Reply) -> ClientError {
    ClientError::Network(anyhow!("unexpected daemon reply: {reply:?}"))
}

fn options_dto(options: &NetworkOptions) -> ovvc_ipc::NetworkOptionsDto {
    ovvc_ipc::NetworkOptionsDto {
        listen: options.listen.iter().map(ToString::to_string).collect(),
        dial: options.dial.iter().map(ToString::to_string).collect(),
        relay: options.relay.as_ref().map(ToString::to_string),
        upnp: options.upnp,
        natpmp: options.natpmp,
        stun_servers: options.stun_servers.clone(),
    }
}

/// Resolve the control socket for a data directory.
///
/// A `daemon.json` record wins, because a daemon may have been started with an
/// explicit `--socket`; otherwise the per-user runtime path derived from the
/// data directory is used. Frontends call this before spawning a daemon so the
/// socket they pass to it is the same one they then attach to.
#[cfg(unix)]
pub fn resolve_socket_path(data_dir: &Path) -> PathBuf {
    read_daemon_info(data_dir)
        .ok()
        .flatten()
        .map(|info| PathBuf::from(info.socket))
        .unwrap_or_else(|| default_socket_path(data_dir))
}

/// Start the sibling daemon binary, then wait for its endpoint.
///
/// The frontend's `--config` and `--profile` are forwarded, so a daemon this
/// process starts reads the same configuration the frontend did. The endpoint
/// and data directory are always passed explicitly, because the frontend may
/// have chosen them from that same configuration.
///
/// A spawn failure is returned instead of discarded: a missing binary used to
/// surface only as a ten-second handshake timeout. stderr stays attached so a
/// daemon that starts and exits with a configuration error explains itself.
fn spawn_daemon(
    data_dir: &Path,
    endpoint: &Endpoint,
    online: bool,
    config: Option<&Path>,
    profile: Option<&str>,
) -> ClientResult<()> {
    let (binary, via_front_door) = daemon_binary()?;
    let mut command = std::process::Command::new(&binary);
    // The multi-call `ovvc` binary needs its component word; a dedicated
    // daemon binary must not receive one.
    if via_front_door {
        command.arg("daemon");
    }
    command
        .arg("--data-dir")
        .arg(data_dir)
        .arg("--endpoint")
        .arg(endpoint.to_string());
    if online {
        command.arg("--online");
    }
    if let Some(config) = config {
        command.arg("--config").arg(config);
    }
    if let Some(profile) = profile {
        command.arg("--profile").arg(profile);
    }
    let child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .map_err(|error| {
            ClientError::Network(anyhow!("could not start {}: {error}", binary.display()))
        })?;
    if !endpoint_ready(endpoint, Duration::from_secs(5)) {
        return Err(ClientError::Network(anyhow!(
            "daemon {} (pid {}) did not open {endpoint} within 5 s; check its output",
            binary.display(),
            child.id()
        )));
    }
    Ok(())
}

/// The daemon process to start, and whether it is the multi-call `ovvc`
/// binary, which needs `daemon` as its first word.
fn daemon_binary() -> ClientResult<(PathBuf, bool)> {
    if let Some(path) = std::env::var_os("OVVC_DAEMON") {
        return Ok((PathBuf::from(path), false));
    }
    if let Some(sibling) = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.parent()
                .map(|parent| parent.join(format!("ovvc-daemon{}", std::env::consts::EXE_SUFFIX)))
        })
        .filter(|path| path.is_file())
    {
        return Ok((sibling, false));
    }
    if let Some(found) = find_on_path("ovvc-daemon") {
        return Ok((found, false));
    }
    // A one-file install: this executable is the front door, so run it again
    // with the daemon word instead of looking for a file that does not exist.
    if let Ok(exe) = std::env::current_exe()
        && is_front_door(&exe)
    {
        return Ok((exe, true));
    }
    Err(ClientError::Network(anyhow!(
        "could not find ovvc-daemon next to this executable or on PATH, and this is not the \
         multi-call ovvc binary; set OVVC_DAEMON to its path"
    )))
}

/// Whether this executable is the multi-call `ovvc` front door.
fn is_front_door(exe: &Path) -> bool {
    exe.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("ovvc"))
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|directory| directory.join(&file))
        .find(|candidate| candidate.is_file())
}

/// Relay one daemon event-broadcast result to this client's subscribers.
///
/// Returns `false` when the daemon channel closed. A `Lagged` result becomes a
/// [`ClientEvent::Resync`] with the skipped count: the loss happens inside the
/// daemon client's ring, and the frontend only sees this crate's broadcast, so
/// it cannot detect the gap itself.
fn forward_client_event(
    forward: &broadcast::Sender<ClientEvent>,
    result: Result<DaemonEvent, broadcast::error::RecvError>,
) -> bool {
    match result {
        Ok(event) => {
            if let Some(event) = map_event(event) {
                // A disconnected daemon leaves every frontend offline. Emit
                // the raw state change and a classified error, so a UI that
                // does not render `Disconnected` still has something to show.
                if let ClientEvent::Disconnected { reason } = &event {
                    let _ = forward.send(ClientEvent::Error {
                        guild_id: None,
                        message: format!("daemon disconnected: {reason}"),
                    });
                }
                let _ = forward.send(event);
            }
            true
        }
        Err(broadcast::error::RecvError::Lagged(skipped)) => {
            let _ = forward.send(ClientEvent::Resync { skipped });
            true
        }
        Err(broadcast::error::RecvError::Closed) => false,
    }
}

fn map_event(event: DaemonEvent) -> Option<ClientEvent> {
    Some(match event {
        DaemonEvent::Listening { guild_id, address } => ClientEvent::Listening {
            guild_id,
            address: address.parse::<Multiaddr>().ok()?,
        },
        DaemonEvent::ExternalAddr { guild_id, address } => ClientEvent::ExternalAddr {
            guild_id,
            address: address.parse::<Multiaddr>().ok()?,
        },
        DaemonEvent::ExternalAddrRemoved { guild_id, address } => {
            ClientEvent::ExternalAddrRemoved {
                guild_id,
                address: address.parse::<Multiaddr>().ok()?,
            }
        }
        DaemonEvent::PeerConnected { guild_id, peer, .. } => ClientEvent::PeerConnected {
            guild_id,
            peer: peer.parse::<PeerId>().ok()?,
        },
        DaemonEvent::PeerDisconnected { guild_id, peer, .. } => ClientEvent::PeerDisconnected {
            guild_id,
            peer: peer.parse::<PeerId>().ok()?,
        },
        DaemonEvent::HolePunch {
            guild_id,
            peer,
            success,
        } => ClientEvent::HolePunch {
            guild_id,
            peer: peer.parse::<PeerId>().ok()?,
            success,
        },
        DaemonEvent::Synced { guild_id, peer } => ClientEvent::Synced {
            guild_id,
            peer: peer.parse::<PeerId>().ok()?,
        },
        DaemonEvent::Event {
            guild_id, event, ..
        } => ClientEvent::Event { guild_id, event },
        DaemonEvent::Control {
            guild_id, frame, ..
        } => ClientEvent::Control { guild_id, frame },
        // Lease expiry never produces a control frame, so these are the only
        // way a frontend hears that a member went offline.
        DaemonEvent::Presence {
            guild_id,
            author,
            status,
        } => ClientEvent::Presence {
            guild_id,
            author,
            status,
        },
        DaemonEvent::Typing {
            guild_id,
            channel_id,
            author,
            until_ms,
        } => ClientEvent::Typing {
            guild_id,
            channel_id,
            author,
            until_ms,
        },
        DaemonEvent::TypingEnded {
            guild_id,
            channel_id,
            author,
        } => ClientEvent::TypingEnded {
            guild_id,
            channel_id,
            author,
        },
        DaemonEvent::Voice {
            guild_id,
            channel_id,
            change,
            snapshot,
        } => ClientEvent::Voice {
            guild_id,
            channel_id,
            change,
            snapshot,
        },
        DaemonEvent::VoiceAudio {
            guild_id,
            channel_id,
            stats,
        } => ClientEvent::VoiceAudio {
            guild_id,
            channel_id,
            stats,
        },
        DaemonEvent::VideoFrame {
            guild_id,
            channel_id,
            author,
            source,
            timestamp_ms,
            width,
            height,
            keyframe,
            payload,
        } => ClientEvent::VideoFrame {
            guild_id,
            channel_id,
            author,
            kind: match source {
                ovvc_ipc::VideoSourceKind::Camera => ovvc_media::MediaKind::Video,
                ovvc_ipc::VideoSourceKind::Screen => ovvc_media::MediaKind::Screen,
            },
            timestamp_ms,
            width,
            height,
            keyframe,
            payload,
        },
        DaemonEvent::Error { guild_id, message } => ClientEvent::Error { guild_id, message },
        DaemonEvent::Diagnostic(diagnostic) => ClientEvent::Diagnostic(diagnostic),
        DaemonEvent::Connected {
            daemon_version,
            author_id,
        } => ClientEvent::Connected {
            daemon_version,
            author_id,
        },
        DaemonEvent::Disconnected { reason } => ClientEvent::Disconnected { reason },
        DaemonEvent::ControlState { guild_id, snapshot } => {
            ClientEvent::ControlState { guild_id, snapshot }
        }
        DaemonEvent::Notification {
            guild_id,
            channel_id,
            event_id,
            author,
            body,
            reason,
        } => ClientEvent::Notification {
            guild_id,
            channel_id,
            event_id,
            author,
            body,
            kind: match reason {
                NotificationReason::Mention => NotificationKind::Mention,
                NotificationReason::Reply => NotificationKind::Reply,
            },
        },
        DaemonEvent::Resync { skipped } => ClientEvent::Resync { skipped },
        // `DaemonEvent` is non-exhaustive: a frontend ignores variants its
        // event surface cannot represent, including ones added by a newer
        // daemon.
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovvc_core::{Diagnostic, ErrorClass, GuildId};
    use ovvc_ipc::{DaemonInfo, Endpoint, write_daemon_info};

    fn record(dir: &Path, endpoint: Endpoint) {
        let info = DaemonInfo {
            version: "0.1.0".to_string(),
            pid: 1,
            data_dir: dir.display().to_string(),
            socket: endpoint.socket_label(),
            endpoint,
            started_at: 0,
        };
        write_daemon_info(dir, &info).unwrap();
    }

    #[test]
    fn a_lagged_daemon_stream_raises_a_resync_for_the_frontend() {
        let (forward, mut receiver) = broadcast::channel(4);
        assert!(forward_client_event(
            &forward,
            Err(broadcast::error::RecvError::Lagged(11)),
        ));
        match receiver.try_recv() {
            Ok(ClientEvent::Resync { skipped }) => assert_eq!(skipped, 11),
            other => panic!("expected a resync event, got {other:?}"),
        }
    }

    #[test]
    fn attach_refuses_an_endpoint_this_platform_cannot_open() {
        let dir = tempfile::tempdir().unwrap();
        let foreign = if cfg!(windows) {
            Endpoint::Unix(PathBuf::from("/tmp/ovvc.sock"))
        } else {
            Endpoint::named_pipe("ovvc-foreign")
        };
        let error = match RemoteClient::attach(
            dir.path(),
            ConnectOptions {
                spawn_daemon: false,
                endpoint: Some(foreign),
                timeout: Duration::from_millis(150),
                ..ConnectOptions::default()
            },
        ) {
            Ok(_) => panic!("an unsupported endpoint must not attach"),
            Err(error) => error,
        };
        let text = error.to_string();
        assert!(text.contains("this build cannot use"), "{text}");
        assert!(text.contains("unix:/path"), "{text}");
        assert!(text.contains(r"pipe:\\.\pipe\name"), "{text}");
    }

    #[test]
    fn a_supported_discovery_endpoint_wins() {
        let dir = tempfile::tempdir().unwrap();
        let endpoint = if cfg!(windows) {
            Endpoint::named_pipe("ovvc-custom")
        } else {
            Endpoint::Unix(dir.path().join("custom.sock"))
        };
        record(dir.path(), endpoint.clone());
        assert_eq!(ovvc_ipc::resolve_endpoint(dir.path(), None, None), endpoint);
    }

    #[test]
    fn a_discovery_endpoint_for_another_platform_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let foreign = if cfg!(windows) {
            Endpoint::Unix(PathBuf::from("/tmp/ovvc.sock"))
        } else {
            Endpoint::named_pipe("ovvc-foreign")
        };
        record(dir.path(), foreign);
        assert_eq!(
            ovvc_ipc::resolve_endpoint(dir.path(), None, None),
            ovvc_ipc::default_endpoint(dir.path()),
            "a record copied from another platform must not be trusted"
        );
    }

    #[test]
    fn a_diagnostic_event_keeps_its_class_and_log_path() {
        let diagnostic = Diagnostic::bug("an impossible state")
            .with_guild(Some(GuildId([5u8; 32])))
            .with_context("test")
            .with_log_path("/tmp/ovvc/daemon.log");
        match map_event(DaemonEvent::Diagnostic(diagnostic.clone())) {
            Some(ClientEvent::Diagnostic(mapped)) => {
                assert_eq!(mapped.class, ErrorClass::Bug);
                assert_eq!(mapped, diagnostic);
            }
            other => panic!("expected a diagnostic client event, got {other:?}"),
        }
    }

    #[test]
    fn a_legacy_error_still_maps_for_an_older_daemon() {
        let guild_id = GuildId([6u8; 32]);
        match map_event(DaemonEvent::Error {
            guild_id: Some(guild_id),
            message: "peer offline".to_string(),
        }) {
            Some(ClientEvent::Error {
                guild_id: mapped_guild,
                message,
            }) => {
                assert_eq!(mapped_guild, Some(guild_id));
                assert_eq!(message, "peer offline");
            }
            other => panic!("expected a legacy error client event, got {other:?}"),
        }
    }

    /// A disconnect must reach the event surface instead of being dropped, or
    /// a frontend keeps painting a daemon that is no longer there.
    #[test]
    fn a_disconnect_is_carried_to_the_frontend() {
        let reason = "socket closed".to_string();
        match map_event(DaemonEvent::Disconnected {
            reason: reason.clone(),
        }) {
            Some(ClientEvent::Disconnected { reason: mapped }) => assert_eq!(mapped, reason),
            other => panic!("expected a disconnect client event, got {other:?}"),
        }
    }

    #[test]
    fn a_notification_keeps_its_reason_and_body() {
        let guild_id = GuildId([7u8; 32]);
        let channel_id = ChannelId([8u8; 16]);
        let event_id = EventId([9u8; 32]);
        let author = AuthorId([10u8; 32]);
        match map_event(DaemonEvent::Notification {
            guild_id,
            channel_id,
            event_id,
            author,
            body: "hello".to_string(),
            reason: NotificationReason::Reply,
        }) {
            Some(ClientEvent::Notification {
                guild_id: mapped_guild,
                channel_id: mapped_channel,
                event_id: mapped_event,
                author: mapped_author,
                body,
                kind,
            }) => {
                assert_eq!(mapped_guild, guild_id);
                assert_eq!(mapped_channel, channel_id);
                assert_eq!(mapped_event, event_id);
                assert_eq!(mapped_author, author);
                assert_eq!(body, "hello");
                assert_eq!(kind, NotificationKind::Reply);
            }
            other => panic!("expected a notification client event, got {other:?}"),
        }
    }
}
