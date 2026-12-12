//! A documented client SDK over the local ovvc daemon.
//!
//! `ovvc-sdk` is the surface a frontend or an external tool programs against.
//! It attaches to the daemon through [`ovvc_remote::RemoteClient`], keeps the
//! wire types (`ovvc-ipc`) out of its own signatures, and returns one
//! [`Error`] taxonomy for every layer.
//!
//! This is the first implementation slice. The stable contract is the wire
//! protocol, not this Rust API: see `docs/VERSIONS.md` and the crate README for
//! what is deliberately not implemented yet.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub use ovvc_control::{
    ControlSnapshot, PresenceStatus, SessionId, VoiceChange, VoiceMemberState, VoiceSnapshot,
};
pub use ovvc_core::{
    AttachmentId, AuthorId, CategoryMeta, ChannelId, ChannelKind, ChannelMeta, ChannelView,
    EventId, GuildId, GuildMeta, MemberInfo, MemberProfile, NotificationSettings, Permission,
    QuietHours, SignedEvent,
};
pub use ovvc_ipc::{DaemonCapabilities, Endpoint};

pub use crate::blob::{BlobId, BlobReader, CHUNK_BYTES};
pub use crate::error::{Error, ErrorKind, Result};
pub use crate::history::{Cursor, Event, Page};
pub use crate::permissions::Permissions;
pub use crate::stream::{Delivery, NotificationKind, Subscription};
pub use crate::version::{
    Capabilities, MIN_DAEMON_VERSION, MIN_IPC_MAJOR, SDK_VERSION, SUPPORTED_IPC_MAJORS,
};

use crate::version::ensure_daemon_compatible;

mod blob;
mod error;
mod history;
mod permissions;
mod stream;
mod version;

/// How [`Sdk::attach`] reaches the daemon.
#[derive(Clone, Debug)]
pub struct AttachOptions {
    /// Start `ovvc-daemon` when nothing is listening.
    pub spawn_daemon: bool,
    /// Ask a freshly spawned daemon to bring the peer network up.
    pub online: bool,
    /// An explicit endpoint. When set, this wins over discovery.
    pub endpoint: Option<Endpoint>,
    /// Configuration file handed to a daemon this call spawns.
    pub config: Option<PathBuf>,
    /// Named configuration profile handed to a daemon this call spawns.
    pub profile: Option<String>,
    /// How long to wait for the handshake.
    pub timeout: Duration,
}

impl Default for AttachOptions {
    fn default() -> Self {
        Self {
            spawn_daemon: true,
            online: false,
            endpoint: None,
            config: None,
            profile: None,
            timeout: Duration::from_secs(10),
        }
    }
}

impl AttachOptions {
    fn into_remote(self) -> ovvc_remote::ConnectOptions {
        ovvc_remote::ConnectOptions {
            spawn_daemon: self.spawn_daemon,
            online: self.online,
            endpoint: self.endpoint,
            socket: None,
            config: self.config,
            profile: self.profile,
            timeout: self.timeout,
        }
    }
}

/// What the daemon reported about itself during the handshake.
#[derive(Clone, Debug)]
pub struct DaemonInfo {
    /// The daemon package version.
    pub version: String,
    /// The IPC protocol string the daemon sent in `Welcome`.
    pub protocol: String,
    /// The local author identity the daemon owns.
    pub author_id: AuthorId,
    /// The local author's public key, hex encoded.
    pub public_key_hex: String,
    /// The daemon's transport peer id, when it has one.
    pub peer_id: Option<String>,
    /// The daemon's data directory.
    pub data_dir: PathBuf,
    /// The runtime capability report, `None` for a daemon that predates it.
    pub runtime: Option<DaemonCapabilities>,
}

/// A guild's sidebar.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChannelTree {
    pub categories: Vec<CategoryMeta>,
    pub channels: Vec<ChannelView>,
}

/// One search hit with its folded body.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub channel_id: ChannelId,
    pub event: Event,
    pub body: String,
}

/// The result of starting a one-to-one call.
#[derive(Clone, Debug)]
pub struct DmCall {
    pub channel_id: ChannelId,
    pub snapshot: VoiceSnapshot,
}

/// An attached client.
///
/// One `Sdk` owns one connection to the daemon. It is not `Clone`; a frontend
/// that needs several threads should create the value once and share it by
/// reference, because every call is already serialised by the daemon protocol.
pub struct Sdk {
    client: ovvc_remote::RemoteClient,
    capabilities: Capabilities,
    info: DaemonInfo,
}

impl Sdk {
    /// Attach to the daemon for `data_dir`, starting one when allowed.
    pub fn attach(data_dir: impl AsRef<Path>, options: AttachOptions) -> Result<Self> {
        let client = ovvc_remote::RemoteClient::attach(data_dir, options.into_remote()).map_err(
            |error| {
                let text = error.to_string();
                // The facade refuses a major mismatch before the SDK can read
                // the daemon's version, so keep that refusal and its text.
                if text.contains("speaks IPC protocol") {
                    Error::unsupported(text)
                } else {
                    Error::from(error)
                }
            },
        )?;

        let status = client.daemon_status().map_err(Error::from)?;
        let protocol = client
            .daemon_protocol()
            .unwrap_or_else(|| ovvc_ipc::IPC_PROTOCOL.to_string());
        ensure_daemon_compatible(&protocol, &status.version)?;

        let runtime = client.daemon_capabilities().map_err(Error::from)?;
        let capabilities = Capabilities::derive(
            &client.daemon_capability_names(),
            runtime.as_ref(),
            &protocol,
        );

        Ok(Self {
            info: DaemonInfo {
                version: status.version,
                protocol,
                author_id: client.author_id(),
                public_key_hex: client.public_key_hex().to_string(),
                peer_id: client.daemon_peer_id().map(ToString::to_string),
                data_dir: PathBuf::from(status.data_dir),
                runtime,
            },
            capabilities,
            client,
        })
    }

    /// Attach to an explicit endpoint without daemon discovery or spawning.
    ///
    /// The data directory is unknown in this form, so it is reported as empty
    /// in [`Sdk::daemon_info`]; every call uses the endpoint.
    pub fn connect(endpoint: Endpoint) -> Result<Self> {
        Self::attach(
            Path::new(""),
            AttachOptions {
                spawn_daemon: false,
                endpoint: Some(endpoint),
                ..AttachOptions::default()
            },
        )
    }

    /// The capability bitmask derived from the daemon's handshake.
    pub fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    /// The daemon's version, protocol and identity.
    pub fn daemon_info(&self) -> &DaemonInfo {
        &self.info
    }

    /// The local author identity the daemon signs with.
    pub fn author_id(&self) -> AuthorId {
        self.info.author_id
    }

    /// List every guild visible in the local store.
    pub fn guilds(&self) -> Result<Vec<GuildMeta>> {
        self.require(Capabilities::GUILDS, "guilds()", "guild listing")?;
        Ok(self.client.list_guilds()?)
    }

    /// One guild by id.
    pub fn guild(&self, guild_id: GuildId) -> Result<Option<GuildMeta>> {
        self.require(Capabilities::GUILDS, "guild()", "guild listing")?;
        Ok(self.client.get_guild(guild_id)?)
    }

    /// Create a guild and its default channel.
    pub fn create_guild(&self, name: &str) -> Result<GuildMeta> {
        self.require(Capabilities::GUILDS, "create_guild()", "guild listing")?;
        Ok(self.client.create_guild(name)?)
    }

    /// A guild's categories and channels in display order.
    pub fn channels(&self, guild_id: GuildId) -> Result<ChannelTree> {
        self.require(Capabilities::GUILDS, "channels()", "guild listing")?;
        let (categories, channels) = self.client.channel_tree(guild_id)?;
        Ok(ChannelTree {
            categories,
            channels,
        })
    }

    /// Create a channel.
    pub fn create_channel(&self, guild_id: GuildId, name: &str) -> Result<ChannelMeta> {
        self.require(Capabilities::GUILDS, "create_channel()", "guild listing")?;
        Ok(self.client.create_channel(guild_id, name)?)
    }

    /// The guild roster.
    pub fn members(&self, guild_id: GuildId) -> Result<Vec<MemberInfo>> {
        self.require(Capabilities::MEMBERS, "members()", "roster reads")?;
        Ok(self.client.list_members(guild_id)?)
    }

    /// One member's profile and derived activity.
    pub fn profile(&self, guild_id: GuildId, author: AuthorId) -> Result<MemberProfile> {
        self.require(Capabilities::MEMBERS, "profile()", "roster reads")?;
        Ok(self.client.member_profile(guild_id, author)?)
    }

    /// Publish this identity's profile.
    pub fn set_profile(
        &self,
        guild_id: GuildId,
        about: &str,
        pronouns: &str,
        links: &[String],
        avatar: Option<AttachmentId>,
    ) -> Result<Event> {
        let event = self
            .client
            .set_profile(guild_id, about, pronouns, links, avatar)?;
        Event::new(guild_id, event)
    }

    /// The newest `limit` events in a channel, newest first.
    pub fn history(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: usize,
    ) -> Result<Page<Event>> {
        self.history_back(guild_id, channel_id, None, limit)
    }

    /// Walk backwards from `cursor`, newest first.
    ///
    /// `None` starts at the newest event. The returned page's `cursor` names
    /// its oldest event; passing it back continues strictly older.
    pub fn history_back(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<&Cursor>,
        limit: usize,
    ) -> Result<Page<Event>> {
        self.require(
            Capabilities::HISTORY_BACK,
            "history_back()",
            "backwards history",
        )?;
        if limit == 0 {
            return Ok(Page::empty());
        }
        let page =
            self.client
                .history_before(guild_id, channel_id, cursor.map(Cursor::to_sync), limit)?;
        let events = page
            .events
            .into_iter()
            .map(|event| Event::new(guild_id, event))
            .collect::<Result<Vec<_>>>()?;
        Ok(Page::from_events(events, page.more))
    }

    /// Walk forwards from `cursor`, oldest first, within one channel.
    ///
    /// `None` starts at the channel's first event. The returned page's `cursor`
    /// names its newest event; passing it back continues strictly newer.
    pub fn history_forward(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<&Cursor>,
        limit: usize,
    ) -> Result<Page<Event>> {
        self.require(
            Capabilities::HISTORY_FORWARD,
            "history_forward()",
            "channel-events-after",
        )?;
        if limit == 0 {
            return Ok(Page::empty());
        }
        let page = self.client.channel_events_after(
            guild_id,
            channel_id,
            cursor.map(Cursor::to_sync),
            limit,
        )?;
        let events = page
            .events
            .into_iter()
            .map(|event| Event::new(guild_id, event))
            .collect::<Result<Vec<_>>>()?;
        Ok(Page::from_forward_events(events, page.more))
    }

    /// Walk a guild's whole log forwards from `cursor`, oldest first.
    ///
    /// This is not channel-scoped: channel creation, membership and message
    /// events all appear in `(lamport, event_id)` order, which is what a UI
    /// needs to rebuild its view after a restart.
    pub fn events_forward(
        &self,
        guild_id: GuildId,
        cursor: Option<&Cursor>,
        limit: usize,
    ) -> Result<Page<Event>> {
        self.require(
            Capabilities::HISTORY_FORWARD,
            "events_forward()",
            "events-after",
        )?;
        if limit == 0 {
            return Ok(Page::empty());
        }
        let page = self
            .client
            .events_after(guild_id, cursor.map(Cursor::to_sync), limit)?;
        let events = page
            .events
            .into_iter()
            .map(|event| Event::new(guild_id, event))
            .collect::<Result<Vec<_>>>()?;
        Ok(Page::from_forward_events(events, page.more))
    }

    /// The stored read watermark for this author in one channel.
    ///
    /// A cursor at [`Cursor::lamport`] `0` with no event id means nothing was
    /// marked. The watermark is the same position type the history pages use,
    /// so it can be passed straight to [`Sdk::history_forward`].
    pub fn read_cursor(&self, guild_id: GuildId, channel_id: ChannelId) -> Result<Cursor> {
        self.require(Capabilities::READ_CURSOR, "read_cursor()", "read-cursor")?;
        Ok(Cursor::from_sync(
            self.client.read_cursor(guild_id, channel_id)?,
        ))
    }

    /// Mark one channel read up to `event_id`.
    pub fn mark_read(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
    ) -> Result<()> {
        Ok(self.client.mark_read(guild_id, channel_id, event_id)?)
    }

    /// The unread message count per channel for this author.
    ///
    /// This folds every channel, so it is a snapshot rather than a cheap
    /// subscription; a live UI should update it from [`Sdk::read_cursor`] and
    /// the event stream between calls.
    pub fn unread(&self, guild_id: GuildId) -> Result<HashMap<ChannelId, usize>> {
        Ok(self.client.unread_counts(guild_id)?)
    }

    /// The effective permission bits this author holds in one channel.
    ///
    /// Read-only and presentation-only: a channel the author cannot see still
    /// answers with their bits (without `VIEW_CHANNEL`), so a UI can disable a
    /// control instead of discovering the refusal on write. Never another
    /// member's bits.
    pub fn permissions(&self, guild_id: GuildId, channel_id: ChannelId) -> Result<Permissions> {
        self.require(Capabilities::PERMISSIONS, "permissions()", "permissions")?;
        Ok(Permissions::from_bits(
            self.client.permissions(guild_id, channel_id)?,
        ))
    }

    /// One event by id.
    pub fn event(&self, guild_id: GuildId, event_id: EventId) -> Result<Option<Event>> {
        self.require(Capabilities::HISTORY_BACK, "event()", "backwards history")?;
        self.client
            .get_event(guild_id, event_id)?
            .map(|event| Event::new(guild_id, event))
            .transpose()
    }

    /// Post a message.
    pub fn send(&self, guild_id: GuildId, channel_id: ChannelId, body: &str) -> Result<Event> {
        let event = self
            .client
            .post_message_full(guild_id, channel_id, body, None, &[])?;
        Event::new(guild_id, event)
    }

    /// Post a message that replies to `target`.
    pub fn reply(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        target: EventId,
    ) -> Result<Event> {
        let event = self
            .client
            .post_message_full(guild_id, channel_id, body, Some(target), &[])?;
        Event::new(guild_id, event)
    }

    /// Edit a message the local author wrote.
    pub fn edit(&self, guild_id: GuildId, target: EventId, body: &str) -> Result<Event> {
        let event = self.client.edit_message(guild_id, target, body)?;
        Event::new(guild_id, event)
    }

    /// Delete a message the local author wrote.
    pub fn delete(&self, guild_id: GuildId, target: EventId) -> Result<Event> {
        let event = self.client.delete_message(guild_id, target)?;
        Event::new(guild_id, event)
    }

    /// Add a reaction.
    pub fn react(&self, guild_id: GuildId, target: EventId, emoji: &str) -> Result<Event> {
        let event = self.client.add_reaction(guild_id, target, emoji)?;
        Event::new(guild_id, event)
    }

    /// Remove a reaction.
    pub fn unreact(&self, guild_id: GuildId, target: EventId, emoji: &str) -> Result<Event> {
        let event = self.client.remove_reaction(guild_id, target, emoji)?;
        Event::new(guild_id, event)
    }

    /// A guild-scoped stream: `backlog` recent events, then live delivery.
    ///
    /// The live receiver is created before the backlog is read, so an event
    /// that arrives while the backlog is being fetched is buffered rather than
    /// lost. A gap yields [`Delivery::Resync`].
    pub fn subscribe(&self, guild_id: GuildId, backlog: usize) -> Result<Subscription> {
        self.require(Capabilities::STREAM, "subscribe()", "events-after + resync")?;
        let receiver = self.client.subscribe();
        let mut events = Vec::new();
        if backlog > 0 {
            for channel in self
                .channels(guild_id)?
                .channels
                .iter()
                .filter(|channel| channel.kind.is_textual())
            {
                events.extend(self.history(guild_id, channel.id, backlog)?.items);
            }
            crate::history::sort_newest_first(&mut events, |event| event.cursor.to_sync());
            events.truncate(backlog);
            events.reverse();
        }
        Ok(Subscription::new(guild_id, events, receiver))
    }

    /// Store one blob's bytes and return its content address.
    pub fn put_blob(&self, bytes: &[u8]) -> Result<BlobId> {
        self.require(Capabilities::BLOBS, "put_blob()", "attachments")?;
        Ok(self.client.put_blob(bytes)?)
    }

    /// Read a stored blob as a bounded-chunk reader.
    ///
    /// `Ok(None)` means this daemon has never downloaded the blob.
    pub fn get_blob(&self, id: BlobId) -> Result<Option<BlobReader>> {
        self.require(Capabilities::BLOBS, "get_blob()", "attachments")?;
        Ok(self.client.get_blob(id)?.map(BlobReader::new))
    }

    /// Join the guild's control session and become visible to peers.
    pub fn join(&self, guild_id: GuildId, display_name: &str) -> Result<()> {
        self.require(Capabilities::CONTROL, "join()", "control")?;
        Ok(self
            .client
            .control_join(guild_id, SessionId::for_guild(guild_id), display_name)?)
    }

    /// Leave the guild's control session.
    pub fn leave(&self, guild_id: GuildId) -> Result<()> {
        self.require(Capabilities::CONTROL, "leave()", "control")?;
        self.client
            .control_leave(guild_id, SessionId::for_guild(guild_id))?;
        Ok(())
    }

    /// The guild's control snapshot: roster, presence and typing.
    pub fn control_snapshot(&self, guild_id: GuildId) -> Result<ControlSnapshot> {
        self.require(Capabilities::CONTROL, "control_snapshot()", "control")?;
        Ok(self
            .client
            .control_snapshot(guild_id, SessionId::for_guild(guild_id))?)
    }

    /// Publish this author's presence.
    pub fn set_presence(&self, guild_id: GuildId, status: PresenceStatus) -> Result<()> {
        self.require(
            Capabilities::PRESENCE_TYPING,
            "set_presence()",
            "presence and typing",
        )?;
        Ok(self.client.set_presence(guild_id, status)?)
    }

    /// Publish this author's typing state in one channel.
    ///
    /// The first slice sends one frame per call and does not coalesce or
    /// throttle; see the README's not-implemented list.
    pub fn set_typing(&self, guild_id: GuildId, channel_id: ChannelId, typing: bool) -> Result<()> {
        self.require(Capabilities::PRESENCE_TYPING, "set_typing()", "typing")?;
        Ok(self.client.set_typing(guild_id, channel_id, typing)?)
    }

    /// Join the voice call on a channel.
    pub fn voice_join(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        muted: bool,
        deafened: bool,
        push_to_talk: bool,
    ) -> Result<VoiceSnapshot> {
        self.require(Capabilities::VOICE, "voice_join()", "voice")?;
        Ok(self
            .client
            .voice_join(guild_id, channel_id, muted, deafened, push_to_talk)?)
    }

    /// Leave the voice call on a channel.
    pub fn voice_leave(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Result<Option<VoiceSnapshot>> {
        self.require(Capabilities::VOICE, "voice_leave()", "voice")?;
        Ok(self.client.voice_leave(guild_id, channel_id)?)
    }

    /// Read the current call, `None` when nobody is in it.
    pub fn voice_snapshot(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Result<Option<VoiceSnapshot>> {
        self.require(Capabilities::VOICE, "voice_snapshot()", "voice")?;
        Ok(self.client.voice_snapshot(guild_id, channel_id)?)
    }

    /// Publish this author's own audio/video flags in a call.
    pub fn set_voice_state(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        state: VoiceMemberState,
    ) -> Result<VoiceSnapshot> {
        self.require(Capabilities::VOICE, "set_voice_state()", "voice")?;
        Ok(self.client.set_voice_state(guild_id, channel_id, state)?)
    }

    /// Start or join the one-to-one call in a direct-message guild.
    pub fn start_dm_call(&self, guild_id: GuildId) -> Result<DmCall> {
        self.require(Capabilities::DM, "start_dm_call()", "dm-call")?;
        let (channel_id, snapshot) = self.client.start_dm_call(guild_id)?;
        Ok(DmCall {
            channel_id,
            snapshot,
        })
    }

    /// Notification settings.
    pub fn notification_settings(&self) -> Result<NotificationSettings> {
        self.require(
            Capabilities::NOTIFICATIONS,
            "notification_settings()",
            "notifications",
        )?;
        Ok(self.client.notification_settings()?)
    }

    /// Enable or disable desktop notifications.
    pub fn set_desktop_notifications(&self, enabled: bool) -> Result<()> {
        self.require(
            Capabilities::NOTIFICATIONS,
            "set_desktop_notifications()",
            "notifications",
        )?;
        Ok(self.client.set_desktop_notifications(enabled)?)
    }

    /// Enable or disable do-not-disturb.
    pub fn set_do_not_disturb(&self, enabled: bool) -> Result<()> {
        self.require(
            Capabilities::NOTIFICATIONS,
            "set_do_not_disturb()",
            "notifications",
        )?;
        Ok(self.client.set_do_not_disturb(enabled)?)
    }

    /// Set or clear quiet hours.
    pub fn set_quiet_hours(&self, quiet_hours: Option<QuietHours>) -> Result<()> {
        self.require(
            Capabilities::NOTIFICATIONS,
            "set_quiet_hours()",
            "notifications",
        )?;
        Ok(self.client.set_quiet_hours(quiet_hours)?)
    }

    /// Mute or unmute one channel.
    pub fn set_channel_muted(&self, channel_id: ChannelId, muted: bool) -> Result<()> {
        self.require(
            Capabilities::NOTIFICATIONS,
            "set_channel_muted()",
            "notifications",
        )?;
        Ok(self.client.set_channel_muted(channel_id, muted)?)
    }

    /// Mute or unmute one guild.
    pub fn set_guild_muted(&self, guild_id: GuildId, muted: bool) -> Result<()> {
        self.require(
            Capabilities::NOTIFICATIONS,
            "set_guild_muted()",
            "notifications",
        )?;
        Ok(self.client.set_guild_muted(guild_id, muted)?)
    }

    /// Search one guild's message log.
    pub fn search(&self, guild_id: GuildId, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        self.require(Capabilities::SEARCH, "search()", "search")?;
        self.client
            .search(guild_id, query, limit)?
            .into_iter()
            .map(|hit| {
                Event::new(hit.guild_id, hit.event).map(|event| SearchHit {
                    channel_id: hit.channel_id,
                    event,
                    body: hit.body,
                })
            })
            .collect::<Result<Vec<_>>>()
    }

    fn require(&self, bit: u64, method: &str, capability: &str) -> Result<()> {
        self.capabilities.require(bit, method, capability)
    }
}
