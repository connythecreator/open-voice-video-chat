//! Frontend-facing client facade for ovvc.
//!
//! A frontend (GUI, TUI, web shell, bot) depends on this crate alone and gets:
//!
//! * a verified, signed event log behind [`Storage`] (with a default on-disk
//!   backend from [`Store`], or a custom one), and
//! * optional peer-to-peer networking per guild, exposed as an event stream a
//!   frontend can render however it likes.
//!
//! Nothing here is tied to a terminal or a window toolkit. The network layer
//! is libp2p today, and [`Multiaddr`] and [`PeerId`] are re-exported rather
//! than hidden, so callers that configure addresses depend on that choice
//! until a transport-neutral facade exists.
//!
//! # Example
//!
//! ```no_run
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! use ovvc_client::{Client, ClientEvent, NetworkOptions};
//!
//! let client = Client::open_local("/tmp/ovvc")?;
//! let guild = client.find_guild("my guild")?;
//! let channel = client.default_channel(guild.id)?;
//!
//! let mut events = client.subscribe();
//! client.connect(guild.id, NetworkOptions::default()).await?;
//!
//! client.post_message(guild.id, channel.id, "hello from a custom frontend")?;
//!
//! while let Ok(event) = events.recv().await {
//!     if let ClientEvent::Event { event, .. } = event {
//!         println!("{:?}", event.body.kind);
//!     }
//! }
//! # Ok(())
//! # }
//! ```
//!
//! # Designing a frontend
//!
//! * Storage is a trait. Implement [`Storage`] to persist events anywhere you
//!   like, then hand the client [`StorageConfig::Custom`]. Any operation the
//!   frontend cannot do offline (joining a guild, syncing) still works because
//!   the network layer only ever touches the trait.
//! * Networking is per guild and opt-in. A client with no connected guild is
//!   fully usable offline; [`Client::connect`] adds peers later.
//! * All peer/traffic notifications arrive on one [`ClientEvent`] stream, so a
//!   frontend can drive its UI from a single `select!`/`recv` loop.

use std::collections::{HashMap, HashSet};
#[cfg(feature = "store")]
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, anyhow};
use ovvc_core::model::now_unix;
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;

use ovvc_net::node::{MAX_MEDIA_TARGETS, NodeConfig, NodeEvent, NodeHandle};

pub use ovvc_core::error::CoreError;
pub use ovvc_core::{
    AdmissionProof, Attachment, AttachmentId, AuthorId, BLOB_CHUNK_BYTES, CategoryMeta, ChannelId,
    ChannelKind, ChannelMeta, ChannelView, CustomEmoji, DirectConversation, EmojiWrite, EventBody,
    EventId, EventKind, EventPage, EventSignaturePolicy, GuildId, GuildMeta, Identity, Invite,
    InviteBody, LowBandwidthTransport, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENT_MIME_BYTES,
    MAX_ATTACHMENT_NAME_BYTES, MAX_ATTACHMENTS_PER_MESSAGE, MAX_EMOJI_BYTES, MAX_MENTIONS,
    MAX_PROFILE_ABOUT_BYTES, MAX_PROFILE_LINK_BYTES, MAX_PROFILE_LINKS, MAX_PROFILE_PRONOUNS_BYTES,
    MemberInfo, MemberProfile, ModerationAction, ModerationState, NotificationSettings, QuietHours,
    Reaction, ReplyRef, RoleWrite, SearchHit, SearchPage, SharedStorage, SignedEvent,
    SocialSettings, Storage, SyncCursor, ThreadView, TimelineEntry, direct_guild_id,
    has_mention_syntax, hash_bytes, human_size, parse_mentions, shared_storage, timeline,
    toggle_id,
};
pub use ovvc_core::{Diagnostic, ErrorClass};
pub use ovvc_media::VoiceAudioStats;
pub use ovvc_net::{Multiaddr, PeerId};
#[cfg(feature = "store")]
pub use ovvc_store::Store;

pub use ovvc_client_api::{
    AudioDeviceState, BoxFuture, ClientError, ClientEvent, ClientResult, Frontend, NetworkOptions,
    NotificationKind, default_channel_among, direct_peer_among, find_channel_among,
    find_guild_among, peer_id_for_author,
};

mod frontend;

pub type Result<T> = std::result::Result<T, ClientError>;

/// Where a [`Client`] keeps its events.
pub enum StorageConfig {
    /// Open the bundled redb-backed store inside this directory.
    #[cfg(feature = "store")]
    Directory(std::path::PathBuf),
    /// Use a caller-provided backend, for example an in-memory store or a
    /// frontend's own database.
    Custom(SharedStorage),
}

/// Everything needed to construct a [`Client`].
pub struct ClientConfig {
    pub identity: Identity,
    pub storage: StorageConfig,
}

/// A snapshot of one guild's network node.
///
/// `connected` is false when the guild has no running node, in which case
/// every list is empty and `peer_id` is `None`. Address lists are best first,
/// ranked the same way the node ranks a dial candidate.
#[derive(Debug, Clone, Default)]
pub struct ConnectionState {
    pub connected: bool,
    pub peer_id: Option<PeerId>,
    pub peers: Vec<PeerId>,
    pub listen_addresses: Vec<Multiaddr>,
    pub external_addresses: Vec<Multiaddr>,
    pub dial_addresses: Vec<Multiaddr>,
    /// This machine's measured NAT, once classification has run.
    pub nat: Option<ovvc_net::NatProfile>,
}

const EVENT_CHANNEL_CAPACITY: usize = 1024;
/// Largest page [`Client::events_since`], [`Client::history`] and
/// [`Client::history_before`] return from one call, so a typo cannot ask the
/// store for an unbounded walk. The daemon clamps to this before the store
/// sees a limit, so a caller cannot turn a history read into a
/// `VecDeque::with_capacity(usize::MAX)`.
pub const MAX_PAGE: usize = 500;
/// How long a blob download may take before the caller gets a timeout. A
/// 25 MiB attachment is fetched in 256 KiB chunks, so a slow link can spend
/// several minutes on one file, but a peer that stops answering must not leave
/// a UI waiting forever. Each chunk already has its own 30 second request
/// timeout in the network layer, which is what fails a dead peer quickly, so
/// this budget only has to be generous enough for throughput, not liveness.
const BLOB_FETCH_TIMEOUT: Duration = Duration::from_secs(300);
/// How long [`Client::join_guild`] waits for the first sign of life (a synced
/// peer or the first imported event) before it declares the invite unreachable.
/// How long a join waits for the inviter to answer at all.
///
/// This covers a cold daemon start plus the first dial. Raising it from 15 s:
/// a loaded machine can spend longer than that opening the store and bringing
/// the node up, and a false "unreachable" is worse than a slower failure. The
/// long tail of a real history sync is covered by `JOIN_SYNC_TIMEOUT`.
const JOIN_TIMEOUT: Duration = Duration::from_secs(30);
/// Once the inviter is clearly there, a large history may take much longer to
/// finish. The join is still working, so it gets its own budget instead of
/// failing at the connection timeout.
const JOIN_SYNC_TIMEOUT: Duration = Duration::from_secs(180);

/// Take a lock even if a previous holder panicked.
///
/// A daemon or frontend task that panics while holding one of these maps must
/// not turn every later event into a panic; the data is still structurally
/// sound even when the mutex is poisoned.
fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A frontend-facing handle to one identity's local history and peer network.
///
/// `Client` is `Send + Sync`; share it behind an [`Arc`] (or use
/// [`Client::into_shared`]) if several UI tasks need it.
pub struct Client {
    /// The parts the per-guild network event loops need. It is behind an `Arc`
    /// so an imported `DirectMessageOpened` can be handled from the event loop
    /// without borrowing the `Client` it belongs to.
    runtime: Arc<Runtime>,
    /// In-process notification preferences. A daemon owns the real copy for
    /// attached frontends; this keeps the facade honest when it is used
    /// without one, for embedding and widget tests.
    settings: Mutex<NotificationSettings>,
}

#[derive(Debug, Clone)]
struct DirectPolicy {
    allow_non_friend_dms: bool,
    friends: HashSet<AuthorId>,
    blocked: HashSet<AuthorId>,
}

impl Default for DirectPolicy {
    fn default() -> Self {
        Self {
            allow_non_friend_dms: true,
            friends: HashSet::new(),
            blocked: HashSet::new(),
        }
    }
}

struct Runtime {
    identity: Identity,
    storage: SharedStorage,
    events: broadcast::Sender<ClientEvent>,
    nodes: Mutex<HashMap<GuildId, NodeHandle>>,
    /// Serialises `connect`: without it two concurrent calls for the same
    /// guild can both pass the "already connected" check across the await and
    /// start two nodes that share one peer id.
    connect_lock: tokio::sync::Mutex<()>,
    /// The opt-in low-bandwidth transport profile for nodes this client
    /// starts. `None` is the default and keeps every byte unchanged.
    low_bandwidth: Mutex<Option<LowBandwidthTransport>>,
    /// Inbound direct-message consent for the local identity. The daemon owns
    /// the real copy from `SocialStore` and refreshes this before it forwards
    /// events; a standalone client starts permissive so a caller that never
    /// sets it keeps the old behaviour.
    direct_policy: Mutex<DirectPolicy>,
}

/// A DM mapping recovered from a `DirectMessageOpened` event in some guild
/// log, read from this identity's point of view.
///
/// The announcement exists before the DM guild does, and the recipient may not
/// have synced the opener's log yet, so this is the only way to name the
/// conversation while the DM guild has fewer than two members. `opener` is the
/// announcement author, which is also the founder of the DM guild the opener
/// creates, and `announced_at` stands in for a creation time until the real
/// `GuildMeta` syncs.
struct DirectAnnouncement {
    dm: GuildId,
    peer: AuthorId,
    opener: AuthorId,
    context: GuildId,
    announced_at: u64,
}

impl Runtime {
    /// Whether an inbound direct message from `peer` may start a node, appear
    /// in the list or raise a notification. A blocked peer is never allowed.
    fn direct_allowed(&self, peer: AuthorId) -> bool {
        let policy = lock_unpoisoned(&self.direct_policy);
        !policy.blocked.contains(&peer)
            && (policy.allow_non_friend_dms || policy.friends.contains(&peer))
    }
}

impl Client {
    /// Open a client with an explicit identity and storage backend.
    pub fn open(config: ClientConfig) -> Result<Self> {
        let storage = match config.storage {
            #[cfg(feature = "store")]
            StorageConfig::Directory(dir) => {
                let store = Store::open(&dir)?;
                shared_storage(store)
            }
            StorageConfig::Custom(storage) => storage,
        };
        let (events, _) = broadcast::channel(EVENT_CHANNEL_CAPACITY);
        Ok(Self {
            runtime: Arc::new(Runtime {
                identity: config.identity,
                storage,
                events,
                nodes: Mutex::new(HashMap::new()),
                connect_lock: tokio::sync::Mutex::new(()),
                low_bandwidth: Mutex::new(None),
                direct_policy: Mutex::new(DirectPolicy::default()),
            }),
            settings: Mutex::new(NotificationSettings::default()),
        })
    }

    /// Open the default on-disk client for `data_dir`.
    ///
    /// The identity is loaded from `<data_dir>/identity.key`, creating it on
    /// first use, and the event store lives in the same directory. Requires the
    /// `store` feature (enabled by default).
    #[cfg(feature = "store")]
    pub fn open_local(data_dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_local_with_event_signatures(data_dir, EventSignaturePolicy::Hybrid)
    }

    /// Open the default on-disk client, choosing how new events are signed.
    ///
    /// The daemon uses this for the explicit low-bandwidth profile. A caller
    /// that passes [`EventSignaturePolicy::Hybrid`] gets the same client as
    /// [`Self::open_local`].
    #[cfg(feature = "store")]
    pub fn open_local_with_event_signatures(
        data_dir: impl AsRef<Path>,
        signatures: EventSignaturePolicy,
    ) -> Result<Self> {
        let data_dir = data_dir.as_ref();
        std::fs::create_dir_all(data_dir).context("creating data directory")?;
        // The store holds plaintext signed events and the guild index. On a
        // multi-user host, keep the whole tree owner-only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700))
                .context("restricting data directory permissions")?;
        }
        let (identity, _) = Identity::load_or_create(&data_dir.join("identity.key"))?;
        Self::open(ClientConfig {
            identity: identity.with_event_signatures(signatures),
            storage: StorageConfig::Directory(data_dir.to_path_buf()),
        })
    }

    /// Open a client backed by caller-provided storage.
    ///
    /// Nothing is written to disk by the client itself; the identity must come
    /// from somewhere the caller controls.
    pub fn with_storage(identity: Identity, storage: SharedStorage) -> Result<Self> {
        Self::open(ClientConfig {
            identity,
            storage: StorageConfig::Custom(storage),
        })
    }

    pub fn identity(&self) -> &Identity {
        &self.runtime.identity
    }

    /// Apply or clear the low-bandwidth transport profile for future connects.
    ///
    /// This only changes what this process sends: a default client keeps
    /// `None` and every existing byte of behaviour. An already-running node
    /// keeps the profile it started with.
    pub fn set_low_bandwidth(&self, profile: Option<LowBandwidthTransport>) {
        *lock_unpoisoned(&self.runtime.low_bandwidth) = profile;
    }

    /// The low-bandwidth transport profile this client applies to new nodes.
    pub fn low_bandwidth(&self) -> Option<LowBandwidthTransport> {
        *lock_unpoisoned(&self.runtime.low_bandwidth)
    }

    pub fn author_id(&self) -> AuthorId {
        self.runtime.identity.author_id()
    }

    /// The storage backend, for frontends that need to share it with their own
    /// components.
    pub fn storage(&self) -> SharedStorage {
        Arc::clone(&self.runtime.storage)
    }

    /// Subscribe to network events. Each call returns an independent receiver.
    pub fn subscribe(&self) -> broadcast::Receiver<ClientEvent> {
        self.runtime.events.subscribe()
    }

    fn store<'a>(&'a self) -> MutexGuard<'a, dyn Storage + 'static> {
        self.runtime
            .storage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    // --- local history ---------------------------------------------------

    pub fn list_guilds(&self) -> Result<Vec<GuildMeta>> {
        Ok(self.store().list_guilds()?)
    }

    pub fn find_guild(&self, needle: &str) -> Result<GuildMeta> {
        Ok(self.store().find_guild(needle)?)
    }

    pub fn get_guild(&self, guild_id: GuildId) -> Result<Option<GuildMeta>> {
        Ok(self.store().get_guild(guild_id)?)
    }

    pub fn create_guild(&self, name: &str) -> Result<GuildMeta> {
        Ok(self
            .store()
            .create_guild(name, &self.runtime.identity)?
            .guild)
    }

    pub fn list_channels(&self, guild_id: GuildId) -> Result<Vec<ChannelMeta>> {
        Ok(self.store().list_channels(guild_id)?)
    }

    pub fn find_channel(&self, guild_id: GuildId, needle: &str) -> Result<ChannelMeta> {
        Ok(self.store().find_channel(guild_id, needle)?)
    }

    /// Create a channel and broadcast its `ChannelCreated` event.
    ///
    /// Peers that are online learn about the channel immediately. Without the
    /// broadcast they would not see it until the next history sync, and any
    /// message posted in the new channel in the meantime would be rejected by
    /// their importer as a message in an unknown channel.
    pub fn create_channel(&self, guild_id: GuildId, name: &str) -> Result<ChannelMeta> {
        let (channel, event) =
            self.store()
                .create_channel_with_event(guild_id, name, &self.runtime.identity)?;
        if let Some(event) = event {
            self.publish(guild_id, event);
        }
        Ok(channel)
    }

    /// Every category in a guild, in creation order.
    pub fn list_categories(&self, guild_id: GuildId) -> Result<Vec<CategoryMeta>> {
        Ok(self.store().list_categories(guild_id)?)
    }

    /// Channels with their kind and parent category resolved, in sidebar order.
    pub fn list_channel_views(&self, guild_id: GuildId) -> Result<Vec<ChannelView>> {
        Ok(self.store().list_channel_views(guild_id)?)
    }

    /// Create a category and broadcast its `CategoryCreated` event.
    pub fn create_category(&self, guild_id: GuildId, name: &str) -> Result<CategoryMeta> {
        let (category, event) =
            self.store()
                .create_category(guild_id, name, &self.runtime.identity)?;
        if let Some(event) = event {
            self.publish(guild_id, event);
        }
        Ok(category)
    }

    /// Create a channel with a kind and optional parent category, and broadcast
    /// its `ChannelCreatedV2` event.
    pub fn create_channel_in(
        &self,
        guild_id: GuildId,
        name: &str,
        kind: ChannelKind,
        parent: Option<ChannelId>,
    ) -> Result<ChannelMeta> {
        let (channel, event) =
            self.store()
                .create_channel_in(guild_id, name, kind, parent, &self.runtime.identity)?;
        if let Some(event) = event {
            self.publish(guild_id, event);
        }
        Ok(channel)
    }

    /// Open a thread under `parent_message` and broadcast its
    /// `ChannelCreatedV3` event, so peers that are online see the thread
    /// immediately instead of waiting for the next history sync.
    pub fn create_thread(
        &self,
        guild_id: GuildId,
        name: &str,
        parent_message: EventId,
    ) -> Result<ChannelMeta> {
        let (channel, event) =
            self.store()
                .create_thread(guild_id, name, parent_message, &self.runtime.identity)?;
        if let Some(event) = event {
            self.publish(guild_id, event);
        }
        Ok(channel)
    }

    /// Threads under one parent channel, optionally narrowed to one message.
    pub fn list_threads(
        &self,
        guild_id: GuildId,
        parent_channel: ChannelId,
        parent_message: Option<EventId>,
    ) -> Result<Vec<ThreadView>> {
        Ok(self
            .store()
            .list_threads(guild_id, Some(parent_channel), parent_message)?)
    }

    /// Rename a channel and broadcast the rename.
    pub fn rename_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        name: &str,
    ) -> Result<()> {
        if let Some(event) =
            self.store()
                .rename_channel(guild_id, channel_id, name, &self.runtime.identity)?
        {
            self.publish(guild_id, event);
        }
        Ok(())
    }

    /// Move a channel into a category, or to the root with `None`.
    pub fn move_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        parent: Option<ChannelId>,
    ) -> Result<()> {
        if let Some(event) =
            self.store()
                .move_channel(guild_id, channel_id, parent, &self.runtime.identity)?
        {
            self.publish(guild_id, event);
        }
        Ok(())
    }

    /// Echo a locally written event to subscribers, then to peers.
    ///
    /// Every local write goes through here so an attached daemon or frontend
    /// sees its own mutation on the same event stream as remote ones.
    fn publish(&self, guild_id: GuildId, event: SignedEvent) {
        let _ = self.runtime.events.send(ClientEvent::Event {
            guild_id,
            event: event.clone(),
        });
        self.broadcast_event(&event);
    }

    /// The `#general` channel if present, otherwise the first channel.
    pub fn default_channel(&self, guild_id: GuildId) -> Result<ChannelMeta> {
        Ok(default_channel_among(
            &self.list_channels(guild_id)?,
            guild_id,
        )?)
    }

    pub fn list_members(&self, guild_id: GuildId) -> Result<Vec<MemberInfo>> {
        Ok(self.store().list_members(guild_id)?)
    }

    /// One channel by id, or `None` when it is unknown locally.
    pub fn get_channel(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Result<Option<ChannelMeta>> {
        Ok(self.store().get_channel(guild_id, channel_id)?)
    }

    /// One member by author id, or `None` when they are not on the roster.
    pub fn get_member(&self, guild_id: GuildId, author: AuthorId) -> Result<Option<MemberInfo>> {
        Ok(self
            .store()
            .list_members(guild_id)?
            .into_iter()
            .find(|member| member.author == author))
    }

    /// Set the display name recorded for this identity in a guild.
    ///
    /// When the name actually changes this appends a signed `MemberRenamed`
    /// event and broadcasts it, so peers learn the new name through the normal
    /// event path instead of keeping a stale local roster entry.
    pub fn set_display_name(&self, guild_id: GuildId, display_name: &str) -> Result<()> {
        let event =
            self.store()
                .set_display_name(guild_id, display_name, &self.runtime.identity)?;
        if let Some(event) = event {
            self.publish(guild_id, event);
        }
        Ok(())
    }

    /// Append and broadcast a signed `MemberLeft` for this identity. The guild
    /// and its history remain on disk; leaving is a roster change, not a local
    /// delete.
    pub fn leave_guild(&self, guild_id: GuildId) -> Result<()> {
        let event = self.store().leave_guild(guild_id, &self.runtime.identity)?;
        if let Some(event) = event {
            self.publish(guild_id, event);
        }
        Ok(())
    }

    /// Leave if still a member, then delete this device's copy of a commune.
    ///
    /// The `MemberLeft` event is published before the local log is removed
    /// when the guild node is connected, so online peers learn the membership
    /// change. An offline delete removes the only local copy of that event;
    /// other members keep their own copies either way.
    pub fn delete_guild(&self, guild_id: GuildId) -> Result<()> {
        let result = (|| {
            self.leave_guild(guild_id)?;
            self.store()
                .delete_guild(guild_id, &self.runtime.identity)?;
            Ok(())
        })();
        // The node must not keep running even when the store reported a
        // failure after removing its directory.
        self.disconnect(guild_id);
        result
    }

    /// Freeze the current roster as the admitted set for an existing guild.
    ///
    /// Only the founder may do this; the store refuses anyone else. The marker
    /// is a signed event, so it is broadcast like any other write and peers
    /// converge on the same admitted set. `Some` is the marker that was
    /// appended, `None` means the roster was already adopted with the same
    /// members.
    pub fn adopt_roster(&self, guild_id: GuildId) -> Result<Option<SignedEvent>> {
        let event = self
            .store()
            .adopt_roster(guild_id, &self.runtime.identity)?;
        if let Some(event) = event.as_ref() {
            self.publish(guild_id, event.clone());
        }
        Ok(event)
    }

    // --- profiles ---------------------------------------------------------

    /// Publish this identity's profile in a guild and broadcast the event.
    ///
    /// The display name is deliberately not part of this call: it stays on
    /// [`Self::set_display_name`] / `MemberRenamed`, so peers that predate
    /// profiles still see renames. The local event is echoed on
    /// [`Client::subscribe`] as well as sent to peers, which is how an attached
    /// daemon and its frontends learn to refresh the profile.
    pub fn set_profile(
        &self,
        guild_id: GuildId,
        about: &str,
        pronouns: &str,
        links: &[String],
        avatar: Option<AttachmentId>,
    ) -> Result<SignedEvent> {
        let event = self.store().set_profile(
            guild_id,
            &self.runtime.identity,
            about,
            pronouns,
            links,
            avatar,
        )?;
        self.publish(guild_id, event.clone());
        Ok(event)
    }

    /// Resolve one member's profile and derived activity.
    ///
    /// Returns [`CoreError::NotFound`] when the author is not on the roster.
    pub fn member_profile(&self, guild_id: GuildId, author: AuthorId) -> Result<MemberProfile> {
        Ok(self.store().member_profile(guild_id, author)?)
    }

    // --- friends ----------------------------------------------------------

    /// Ask `peer` to become a friend from the shared guild `guild_id`.
    ///
    /// The request is a signed `FriendRequested` appended to the guild's
    /// default channel and broadcast like any other write, so the peer and an
    /// attached daemon learn about it through the ordinary event stream. Both
    /// people must already be members of `guild_id`; the relationship itself
    /// is not scoped to that guild.
    pub fn send_friend_request(&self, guild_id: GuildId, peer: AuthorId) -> Result<SignedEvent> {
        self.append_friend_event(guild_id, peer, EventKind::FriendRequested { peer })
    }

    /// Answer `peer`'s friend request (or remove an existing friendship) from
    /// the shared guild `guild_id`.
    pub fn respond_friend_request(
        &self,
        guild_id: GuildId,
        peer: AuthorId,
        accepted: bool,
    ) -> Result<SignedEvent> {
        self.append_friend_event(
            guild_id,
            peer,
            EventKind::FriendResponded { peer, accepted },
        )
    }

    fn append_friend_event(
        &self,
        guild_id: GuildId,
        peer: AuthorId,
        kind: EventKind,
    ) -> Result<SignedEvent> {
        let me = self.author_id();
        if peer == me {
            return Err(CoreError::InvalidInput(
                "cannot record a friendship with yourself".to_string(),
            )
            .into());
        }
        if self
            .list_members(guild_id)?
            .iter()
            .all(|member| member.author != peer)
        {
            return Err(CoreError::NotFound(format!("member {peer} in commune {guild_id}")).into());
        }
        let channel = self.default_channel(guild_id)?;
        let event =
            self.store()
                .append_friend_event(guild_id, channel.id, kind, &self.runtime.identity)?;
        self.publish(guild_id, event.clone());
        Ok(event)
    }

    // --- direct messages --------------------------------------------------

    /// The other author of `guild_id` when it is a direct conversation with
    /// this identity.
    ///
    /// Returns `Some` when either the guild has exactly two members, this
    /// identity is one of them, and the id equals [`direct_guild_id`] of the
    /// pair, or a local `DirectMessageOpened` announcement names this guild as
    /// the conversation with one other person. The announcement covers the
    /// window before the recipient has synced the opener's log, when the DM
    /// guild has fewer than two members or does not exist locally yet. A guild
    /// with two members but a non-matching id is never a direct conversation,
    /// even if an unrelated announcement shares its id.
    pub fn direct_peer(&self, guild_id: GuildId) -> Result<Option<AuthorId>> {
        let me = self.author_id();
        let members = self.list_members(guild_id)?;
        if members.len() >= 2 {
            if members.len() != 2 {
                return Ok(None);
            }
            let Some(peer) = members.iter().find(|member| member.author != me) else {
                return Ok(None);
            };
            if direct_guild_id(&me, &peer.author) != guild_id {
                return Ok(None);
            }
            return Ok(Some(peer.author));
        }
        // Fewer than two members, or no local guild at all. The announcement
        // carries the complete pair, and `direct_announcements` re-derives the
        // id before trusting it, so a forged announcement cannot invent a
        // conversation.
        Ok(self
            .direct_announcements()?
            .into_iter()
            .find(|announcement| announcement.dm == guild_id)
            .map(|announcement| announcement.peer))
    }

    /// Every direct conversation this store knows about.
    ///
    /// A conversation is included when its guild has exactly two members and
    /// its id matches [`direct_guild_id`], or when a local
    /// `DirectMessageOpened` announcement names it, whichever is available
    /// first. The announcement matters for the opener between creating the DM
    /// guild and the recipient joining, and for the recipient between
    /// importing the announcement and syncing the opener's log: in both cases
    /// the guild has fewer than two members, so a roster-only view would drop
    /// the conversation from a sidebar right after it was opened.
    ///
    /// When only the announcement exists, the returned [`GuildMeta`] is a
    /// placeholder built from it, with the peer's display name, the
    /// announcement author as founder and the announcement timestamp as the
    /// creation time. It is replaced by the real guild metadata as soon as the
    /// log syncs. The `id` is always genuine, because it is checked against
    /// [`direct_guild_id`].
    pub fn list_direct_messages(&self) -> Result<Vec<DirectConversation>> {
        let me = self.author_id();
        let mut conversations = Vec::new();
        let mut seen = HashSet::new();
        for guild in self.list_guilds()? {
            let members = self.list_members(guild.id)?;
            if members.len() != 2 {
                continue;
            }
            let Some(peer) = members.iter().find(|member| member.author != me) else {
                continue;
            };
            if direct_guild_id(&me, &peer.author) != guild.id {
                continue;
            }
            // The founder opened the conversation. An inbound DM that this
            // identity has not consented to stays out of the list; turning
            // consent on brings it back without losing the stored log.
            if guild.founder != me && !self.direct_allowed(peer.author) {
                continue;
            }
            seen.insert(guild.id);
            conversations.push(DirectConversation {
                guild,
                peer: peer.clone(),
            });
        }
        for announcement in self.direct_announcements()? {
            if !seen.insert(announcement.dm) {
                continue;
            }
            if announcement.opener != me && !self.direct_allowed(announcement.peer) {
                continue;
            }
            let guild = match self.get_guild(announcement.dm)? {
                Some(guild) => guild,
                None => self.direct_placeholder(
                    announcement.context,
                    announcement.dm,
                    announcement.peer,
                    announcement.opener,
                    announcement.announced_at,
                )?,
            };
            let peer = match self.get_member(announcement.dm, announcement.peer)? {
                Some(member) => member,
                None => MemberInfo {
                    guild_id: announcement.dm,
                    author: announcement.peer,
                    display_name: self
                        .direct_display_name(announcement.context, announcement.peer)?,
                    joined_at: 0,
                },
            };
            conversations.push(DirectConversation { guild, peer });
        }
        conversations.sort_by(|a, b| {
            b.guild
                .created_at
                .cmp(&a.guild.created_at)
                .then_with(|| a.guild.name.cmp(&b.guild.name))
                .then_with(|| a.guild.id.cmp(&b.guild.id))
        });
        Ok(conversations)
    }

    /// Open (or reopen) the direct conversation with `peer` from `context`.
    ///
    /// `peer` must be a member of `context`. Both sides derive the same guild
    /// id from their keys, so calling this twice, or both people calling it
    /// independently, converges on one guild and one log. The opener appends a
    /// `DirectMessageOpened` announcement to the context guild's first text
    /// channel, broadcasts it to anyone currently online, creates the local DM
    /// guild with its own `MemberJoined`, and dials the peer with the addresses
    /// the context node already knows (mDNS remains the fallback).
    ///
    /// A recipient that has already imported the peer's announcement does not
    /// create the guild: doing so would give the deterministic id a second
    /// founder and a log that cannot be merged. It starts the DM node, joins
    /// the opener's log once it syncs, and returns a placeholder until then.
    ///
    /// See [`direct_guild_id`] for why the id is derivable and what that means
    /// for confidentiality before the Phase 5 guild key exists.
    pub async fn open_direct_message(&self, context: GuildId, peer: AuthorId) -> Result<GuildMeta> {
        let me = self.author_id();
        if peer == me {
            return Err(CoreError::InvalidInput(
                "cannot open a direct message with yourself".to_string(),
            )
            .into());
        }
        let (peer_name, own_name) = {
            let members = self.list_members(context)?;
            let peer_member = members
                .iter()
                .find(|member| member.author == peer)
                .ok_or_else(|| {
                    CoreError::NotFound(format!("member {peer} in commune {context}"))
                })?;
            let own_name = members
                .iter()
                .find(|member| member.author == me)
                .map(|member| member.display_name.clone())
                .unwrap_or_else(|| me.short());
            (peer_member.display_name.clone(), own_name)
        };

        let dm_id = direct_guild_id(&me, &peer);
        // A `DirectMessageOpened` written by the peer means the peer founded
        // the conversation. Creating the guild here as well would give the
        // deterministic id two roots signed by two different founders, and a
        // log with two roots cannot be merged. The recipient joins only the
        // log the opener sends, so it waits for it and returns the same
        // placeholder the DM list uses in the meantime.
        let announcement = self
            .direct_announcements()?
            .into_iter()
            .find(|announcement| announcement.dm == dm_id && announcement.peer == peer);
        let recipient = announcement
            .as_ref()
            .is_some_and(|announcement| announcement.opener == peer);
        if !recipient || self.get_guild(dm_id)?.is_some() {
            // The opener creates the log; either side appends its own join to
            // a log that already exists, which is idempotent.
            self.runtime
                .ensure_direct_guild(dm_id, &peer_name, &own_name)?;
        }

        if !recipient && !self.has_direct_announcement(context, peer, dm_id)? {
            let channel = self.first_text_channel(context)?;
            let event = self.store().announce_direct_message(
                context,
                channel.id,
                peer,
                dm_id,
                &self.runtime.identity,
            )?;
            // Local echo first so an attached daemon's frontends refresh even
            // when no peer is online to receive the broadcast.
            self.publish(context, event);
        }

        self.runtime
            .ensure_direct_connected(dm_id, peer, context)
            .await?;
        match self.get_guild(dm_id)? {
            Some(guild) => Ok(guild),
            None => {
                let (opener, created_at) = match &announcement {
                    Some(announcement) => (announcement.opener, announcement.announced_at),
                    None => (me, now_unix()),
                };
                self.direct_placeholder(context, dm_id, peer, opener, created_at)
            }
        }
    }

    /// Start the DM node for every conversation known from a stored
    /// announcement that is not already running.
    ///
    /// [`Runtime::handle_imported_event`] starts a DM node when the
    /// announcement first arrives, but a daemon restart does not replay stored
    /// events. Without this, a conversation listed from an announcement stays
    /// offline until a frontend explicitly reopens it, so its log never syncs
    /// and `history`/`send` can only ever report that it is still syncing.
    pub async fn resume_direct_messages(self: &Arc<Self>) -> Result<()> {
        for announcement in self.direct_announcements()? {
            if announcement.opener != self.author_id() && !self.direct_allowed(announcement.peer) {
                continue;
            }
            if self.is_connected(announcement.dm) {
                continue;
            }
            if let Err(error) = self
                .runtime
                .ensure_direct_connected(announcement.dm, announcement.peer, announcement.context)
                .await
            {
                let _ = self.runtime.events.send(ClientEvent::Error {
                    guild_id: Some(announcement.dm),
                    message: format!("could not resume direct message: {error}"),
                });
            }
        }
        Ok(())
    }

    fn first_text_channel(&self, guild_id: GuildId) -> Result<ChannelMeta> {
        if let Some(view) = self
            .list_channel_views(guild_id)?
            .into_iter()
            .find(|view| view.kind.is_textual())
            && let Some(channel) = self.get_channel(guild_id, view.id)?
        {
            return Ok(channel);
        }
        self.default_channel(guild_id)
    }

    /// Whether this identity already announced a DM with `peer` in `context`.
    fn has_direct_announcement(
        &self,
        context: GuildId,
        peer: AuthorId,
        dm: GuildId,
    ) -> Result<bool> {
        let me = self.author_id();
        let mut cursor = None;
        loop {
            let page = self.events_since(context, cursor, MAX_PAGE)?;
            for event in &page.events {
                if event.body.author == me
                    && matches!(
                        &event.body.kind,
                        EventKind::DirectMessageOpened { peer: announced_peer, dm: announced_dm }
                            if *announced_peer == peer && *announced_dm == dm
                    )
                {
                    return Ok(true);
                }
            }
            let Some(last) = page.events.last() else {
                return Ok(false);
            };
            if !page.more {
                return Ok(false);
            }
            cursor = Some(SyncCursor::after(last)?);
        }
    }

    /// Every DM this identity can learn from a stored announcement.
    ///
    /// The store indexes `DirectMessageOpened` rows, so this reads that small
    /// index instead of walking every event of every guild. A custom backend
    /// that keeps no index returns `None` and falls back to the log scan, which
    /// is the same traversal sync uses and needs no in-memory state, so the
    /// result is identical right after a restart. The event is accepted from
    /// either direction: the opener wrote `peer` in the payload and reads it
    /// back, while the recipient recognises itself in `peer` and takes the
    /// author as the other party. The id is re-derived from the pair, so an
    /// announcement with a mismatched id is discarded rather than trusted.
    fn direct_announcements(&self) -> Result<Vec<DirectAnnouncement>> {
        let me = self.author_id();
        let mut found: HashMap<GuildId, DirectAnnouncement> = HashMap::new();
        let indexed = self.store().indexed_direct_announcements()?;
        match indexed {
            Some(rows) => {
                for row in rows {
                    let (other, opener) = if row.peer == me && row.author != me {
                        (row.author, row.author)
                    } else if row.author == me && row.peer != me {
                        (row.peer, me)
                    } else {
                        continue;
                    };
                    if direct_guild_id(&me, &other) != row.dm {
                        continue;
                    }
                    found.entry(row.dm).or_insert(DirectAnnouncement {
                        dm: row.dm,
                        peer: other,
                        opener,
                        context: row.context,
                        announced_at: row.timestamp,
                    });
                }
            }
            None => {
                for guild in self.list_guilds()? {
                    let mut cursor = None;
                    loop {
                        let page = self.events_since(guild.id, cursor, MAX_PAGE)?;
                        for event in &page.events {
                            let EventKind::DirectMessageOpened { peer, dm } = &event.body.kind
                            else {
                                continue;
                            };
                            let author = event.body.author;
                            let (other, opener) = if *peer == me && author != me {
                                (author, author)
                            } else if author == me && *peer != me {
                                (*peer, me)
                            } else {
                                continue;
                            };
                            if direct_guild_id(&me, &other) != *dm {
                                continue;
                            }
                            found.entry(*dm).or_insert(DirectAnnouncement {
                                dm: *dm,
                                peer: other,
                                opener,
                                context: guild.id,
                                announced_at: event.body.timestamp,
                            });
                        }
                        let Some(last) = page.events.last() else {
                            break;
                        };
                        if !page.more {
                            break;
                        }
                        cursor = Some(SyncCursor::after(last)?);
                    }
                }
            }
        }
        Ok(found.into_values().collect())
    }

    /// A peer's display name from `context`, or the short author id when the
    /// roster has not synced that member yet.
    fn direct_display_name(&self, context: GuildId, peer: AuthorId) -> Result<String> {
        Ok(self
            .list_members(context)?
            .into_iter()
            .find(|member| member.author == peer)
            .map(|member| member.display_name)
            .unwrap_or_else(|| peer.short()))
    }

    /// Metadata for a direct conversation whose log has not reached this
    /// store yet.
    ///
    /// Built from a `DirectMessageOpened` announcement: the caller has already
    /// checked the id against [`direct_guild_id`], so the conversation is
    /// genuine, and the name comes from the roster of the commune where it was
    /// opened. The real guild metadata replaces it as soon as the log syncs.
    fn direct_placeholder(
        &self,
        context: GuildId,
        dm: GuildId,
        peer: AuthorId,
        opener: AuthorId,
        created_at: u64,
    ) -> Result<GuildMeta> {
        Ok(GuildMeta {
            id: dm,
            name: self.direct_display_name(context, peer)?,
            founder: opener,
            created_at,
        })
    }

    /// This client's in-process notification preferences.
    ///
    /// This copy is a preview for embedding and widget tests, not a source of
    /// truth: no code in this crate filters notifications with it. A
    /// daemon-backed frontend reads and writes the daemon's copy instead,
    /// which is the one that persists and filters.
    pub fn notification_settings(&self) -> NotificationSettings {
        lock_unpoisoned(&self.settings).clone()
    }

    /// Replace every in-process preview preference at once.
    ///
    /// Daemon-backed frontends use the per-field setters below against the
    /// daemon's copy, so one window's stale save cannot undo another's change.
    pub fn set_notification_settings(&self, settings: NotificationSettings) {
        *lock_unpoisoned(&self.settings) = settings;
    }

    /// Set the preview desktop-notification flag. Nothing in this crate reads
    /// it; see [`Self::notification_settings`].
    pub fn set_desktop_notifications(&self, enabled: bool) {
        lock_unpoisoned(&self.settings).desktop = enabled;
    }

    /// Set the preview do-not-disturb flag. Nothing in this crate reads it.
    pub fn set_do_not_disturb(&self, enabled: bool) {
        lock_unpoisoned(&self.settings).dnd = enabled;
    }

    /// Set the preview quiet-hours window. Nothing in this crate reads it.
    pub fn set_quiet_hours(&self, quiet_hours: Option<QuietHours>) {
        lock_unpoisoned(&self.settings).quiet_hours = quiet_hours;
    }

    /// Set the preview channel mute. Nothing in this crate reads it.
    pub fn set_channel_muted(&self, channel_id: ChannelId, muted: bool) {
        let mut settings = lock_unpoisoned(&self.settings);
        toggle_id(&mut settings.muted_channels, channel_id, muted);
    }

    /// Set the preview guild mute. Nothing in this crate reads it.
    pub fn set_guild_muted(&self, guild_id: GuildId, muted: bool) {
        let mut settings = lock_unpoisoned(&self.settings);
        toggle_id(&mut settings.muted_guilds, guild_id, muted);
    }

    /// Replace the inbound direct-message policy the client applies before it
    /// starts or joins a DM node. The daemon calls this from the social store
    /// and graph; a standalone client that never calls it keeps the permissive
    /// default.
    pub fn set_direct_policy(
        &self,
        allow_non_friend_dms: bool,
        friends: &[AuthorId],
        blocked: &[AuthorId],
    ) {
        let mut policy = lock_unpoisoned(&self.runtime.direct_policy);
        policy.allow_non_friend_dms = allow_non_friend_dms;
        policy.friends = friends.iter().copied().collect();
        policy.blocked = blocked.iter().copied().collect();
    }

    /// Whether an inbound direct message from `peer` may start a node, appear
    /// in the list or raise a notification. A blocked peer is never allowed,
    /// even when non-friend messages are.
    pub fn direct_allowed(&self, peer: AuthorId) -> bool {
        let policy = lock_unpoisoned(&self.runtime.direct_policy);
        !policy.blocked.contains(&peer)
            && (policy.allow_non_friend_dms || policy.friends.contains(&peer))
    }

    pub fn history(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: usize,
    ) -> Result<Vec<SignedEvent>> {
        Ok(self
            .store()
            .history(guild_id, channel_id, limit.min(MAX_PAGE))?)
    }

    /// Walk a channel's history backwards from `cursor`; `None` starts at the
    /// newest event. The returned page is ordered oldest first and can be
    /// prepended directly to a transcript.
    pub fn history_before(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<SyncCursor>,
        limit: usize,
    ) -> Result<EventPage> {
        Ok(self
            .store()
            .history_before(guild_id, channel_id, cursor, limit.clamp(1, MAX_PAGE))?)
    }

    /// Walk a guild's whole event stream forwards from `cursor`.
    ///
    /// `None` starts at the beginning. Unlike [`Self::history`] this is not
    /// limited to one channel: channel creation, membership, and message
    /// events all appear in `(lamport, event_id)` order, which is what a
    /// frontend needs to rebuild its view from a stored cursor after a
    /// restart.
    pub fn events_since(
        &self,
        guild_id: GuildId,
        cursor: Option<SyncCursor>,
        limit: usize,
    ) -> Result<EventPage> {
        Ok(self.store().events_after(
            guild_id,
            cursor.unwrap_or_else(SyncCursor::start),
            limit.clamp(1, MAX_PAGE),
            8 * 1024 * 1024,
        )?)
    }

    /// Walk one channel's history forwards from `cursor`, oldest first.
    ///
    /// This is the store's channel range, so only events whose envelope names
    /// `channel_id` are returned and `EventPage::more` refers to more events in
    /// this channel. The cursor is per channel; a cursor from another channel
    /// must not be used here.
    pub fn channel_events_after(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: Option<SyncCursor>,
        limit: usize,
    ) -> Result<EventPage> {
        Ok(self.store().channel_events_after(
            guild_id,
            channel_id,
            cursor.unwrap_or_else(SyncCursor::start),
            limit.clamp(1, MAX_PAGE),
            8 * 1024 * 1024,
        )?)
    }

    /// The stored read watermark for `author` in one channel.
    ///
    /// The position is the same `(lamport, event_id)` cursor the history pages
    /// use, and [`SyncCursor::start`] when the author has marked nothing. The
    /// watermark is reconstructed from the guild's signed `ReadUpTo` events,
    /// because the per-channel row is private to the store.
    pub fn read_cursor(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        author: AuthorId,
    ) -> Result<SyncCursor> {
        let mut cursor = SyncCursor::start();
        let mut from = SyncCursor::start();
        loop {
            let page = self
                .store()
                .events_after(guild_id, from, MAX_PAGE, 8 * 1024 * 1024)?;
            if page.events.is_empty() {
                return Ok(cursor);
            }
            for event in page.events.iter() {
                if event.body.author != author || event.body.channel_id != Some(channel_id) {
                    continue;
                }
                if let EventKind::ReadUpTo { event_id } = event.body.kind
                    && cursor.is_before(event.body.lamport, event_id)
                {
                    cursor = SyncCursor {
                        lamport: event.body.lamport,
                        event_id: Some(event_id),
                    };
                }
            }
            let last = page.events.last().expect("page is not empty");
            from = SyncCursor::after(last)?;
            if !page.more {
                return Ok(cursor);
            }
        }
    }

    /// Apply one durable role write and broadcast the signed event.
    ///
    /// The store allocates a role id for [`RoleWrite::Create`], validates the
    /// definition structurally and appends the event through the ordinary
    /// local gate, so the same authorization rules an imported event meets
    /// apply here. A refused write returns the gate's error and writes
    /// nothing.
    ///
    /// `Some` is the event that was written. `None` is
    /// [`RoleWrite::OverrideClear`], whose IPC reply is `Unit`; the clear still
    /// writes a `ChannelOverrideCleared` event, which this method broadcasts
    /// and which subscribers receive on the event stream.
    pub fn role_write(&self, guild_id: GuildId, write: RoleWrite) -> Result<Option<SignedEvent>> {
        let clears = matches!(&write, RoleWrite::OverrideClear { .. });
        let event = self
            .store()
            .append_role_write(guild_id, write, &self.runtime.identity)?;
        self.publish(guild_id, event.clone());
        Ok(if clears { None } else { Some(event) })
    }

    /// Apply one custom-emoji write and broadcast the signed event.
    ///
    /// The store validates the name, refuses a live duplicate, and appends the
    /// event through the ordinary local gate, so the same
    /// `MANAGE_EXPRESSIONS` authorization rule an imported event meets applies
    /// here. The image must already be in the blob store: the CLI and every
    /// frontend call [`Self::put_blob`] first, which checks the hash and size.
    pub fn emoji_write(&self, guild_id: GuildId, write: EmojiWrite) -> Result<SignedEvent> {
        let event = self
            .store()
            .append_emoji_write(guild_id, write, &self.runtime.identity)?;
        self.publish(guild_id, event.clone());
        Ok(event)
    }

    /// Every live custom emoji and sticker in one guild, in name order.
    pub fn list_emojis(&self, guild_id: GuildId) -> Result<Vec<CustomEmoji>> {
        Ok(self.store().list_emojis(guild_id)?)
    }

    /// One live custom emoji by name, the lookup message rendering uses.
    pub fn get_emoji(&self, guild_id: GuildId, name: &str) -> Result<Option<CustomEmoji>> {
        Ok(self.store().get_emoji(guild_id, name)?)
    }

    /// Apply one durable moderation action and broadcast the signed event.
    ///
    /// The store appends the event through the ordinary local gate, so the
    /// same authorization rules, rank checks and ban/timeout state checks an
    /// imported event meets apply here. A refused action returns the gate's
    /// error and writes nothing.
    pub fn moderation(&self, guild_id: GuildId, action: ModerationAction) -> Result<SignedEvent> {
        let event = self
            .store()
            .append_moderation(guild_id, action, &self.runtime.identity)?;
        self.publish(guild_id, event.clone());
        Ok(event)
    }

    /// The local author's own active ban/timeout state in one guild.
    ///
    /// An expired ban or timeout is filtered out by the store, so a caller can
    /// render "banned until X" without re-implementing the expiry rule.
    pub fn moderation_state(&self, guild_id: GuildId) -> Result<ModerationState> {
        Ok(self.store().moderation_state(guild_id, self.author_id())?)
    }

    /// The effective permission bits the local author holds in one channel.
    ///
    /// The founder and an administrator answer `u64::MAX`, so a caller tests
    /// `bits & BIT != 0` rather than comparing against a mask. This asks only
    /// for the local identity's bits, never another member's.
    pub fn permissions(&self, guild_id: GuildId, channel_id: ChannelId) -> Result<u64> {
        let author = self.author_id();
        Ok(self
            .store()
            .permissions_at(guild_id, author, Some(channel_id))?)
    }

    pub fn get_event(&self, guild_id: GuildId, event_id: EventId) -> Result<Option<SignedEvent>> {
        Ok(self.store().get_event(guild_id, event_id)?)
    }

    /// Store bytes as a content-addressed blob and return the id that names
    /// them.
    ///
    /// This is the local half of sharing an attachment. A message that
    /// announces the returned id is a separate signed write.
    pub fn put_blob(&self, bytes: &[u8]) -> Result<AttachmentId> {
        let id = hash_bytes(bytes);
        self.store().put_blob(id, bytes)?;
        Ok(id)
    }

    /// Read a local blob, or `None` when it has not been downloaded.
    pub fn get_blob(&self, id: AttachmentId) -> Result<Option<Vec<u8>>> {
        Ok(self.store().get_blob(id)?)
    }

    /// Whether a blob is already local.
    pub fn has_blob(&self, id: AttachmentId) -> Result<bool> {
        Ok(self.store().has_blob(id)?)
    }

    /// Fetch a blob from a connected peer, or return the local copy.
    ///
    /// The bytes are verified against `id` before they are cached or returned,
    /// so a malicious peer cannot substitute different contents. The guild
    /// must be connected and at least one peer must have completed Hello.
    pub async fn fetch_blob(&self, guild_id: GuildId, id: AttachmentId) -> Result<Vec<u8>> {
        if let Some(bytes) = self.get_blob(id)? {
            return Ok(bytes);
        }
        let receiver = {
            let nodes = lock_unpoisoned(&self.runtime.nodes);
            let node = nodes
                .get(&guild_id)
                .ok_or(ClientError::NotConnected(guild_id))?;
            node.fetch_blob(id)
                .ok_or_else(|| ClientError::Network(anyhow!("the network node is not running")))?
        };
        match timeout(BLOB_FETCH_TIMEOUT, receiver).await {
            Ok(Ok(Ok(bytes))) => Ok(bytes),
            Ok(Ok(Err(message))) => Err(ClientError::Network(anyhow!(message))),
            Ok(Err(_)) => Err(ClientError::Network(anyhow!(
                "the network node dropped the blob request"
            ))),
            Err(_) => Err(ClientError::Timeout(BLOB_FETCH_TIMEOUT)),
        }
    }

    /// Sign and store a message, then send it to every connected peer in the
    /// guild. The returned event is the one that was stored.
    pub fn post_message(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
    ) -> Result<SignedEvent> {
        let event =
            self.store()
                .post_message(guild_id, channel_id, body, &self.runtime.identity)?;
        // Local echo: a frontend that renders from the event stream sees its
        // own message without polling storage after every send. Receivers
        // filter on the author when they only want remote messages.
        self.publish(guild_id, event.clone());
        Ok(event)
    }

    /// Sign and store a message that replies to `reply_to` and/or mentions
    /// `mentions`, then send it to every connected peer in the guild.
    ///
    /// `reply_to` must name a message in `channel_id`. `mentions` holds roster
    /// [`AuthorId`]s; [`ovvc_core::parse_mentions`] turns composer text into
    /// them. Sending with neither is the same as [`Self::post_message`].
    pub fn post_message_full(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
    ) -> Result<SignedEvent> {
        let event = self.store().post_message_full(
            guild_id,
            channel_id,
            body,
            reply_to,
            mentions,
            &self.runtime.identity,
        )?;
        self.publish(guild_id, event.clone());
        Ok(event)
    }

    /// Sign and store a message that may reply, mention members and carry
    /// files, then send it to every connected peer in the guild.
    ///
    /// Every attachment must already be in the local blob store, with the size
    /// its metadata claims, because the author is the first source peers ask
    /// for those bytes and an announcement nobody can serve is worse than an
    /// error here. Call [`Self::put_blob`] first and build each [`Attachment`]
    /// from the [`AttachmentId`] it returns.
    pub fn post_message_rich(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        reply_to: Option<EventId>,
        mentions: &[AuthorId],
        attachments: &[Attachment],
    ) -> Result<SignedEvent> {
        for attachment in attachments {
            let bytes = self.store().get_blob(attachment.hash)?.ok_or_else(|| {
                ClientError::Core(CoreError::InvalidInput(format!(
                    "attachment {} is not in the local blob store; put_blob it first",
                    attachment.hash
                )))
            })?;
            if bytes.len() as u64 != attachment.size {
                return Err(ClientError::Core(CoreError::InvalidInput(format!(
                    "attachment {} is {} bytes locally but its metadata says {}",
                    attachment.hash,
                    bytes.len(),
                    attachment.size
                ))));
            }
        }
        let event = self.store().post_message_rich(
            guild_id,
            channel_id,
            body,
            reply_to,
            mentions,
            attachments,
            &self.runtime.identity,
        )?;
        self.publish(guild_id, event.clone());
        Ok(event)
    }

    /// Replace the body of a message this identity authored, then send the
    /// signed `MessageEdited` to every connected peer.
    pub fn edit_message(
        &self,
        guild_id: GuildId,
        target: EventId,
        body: &str,
    ) -> Result<SignedEvent> {
        let event = self
            .store()
            .edit_message(guild_id, target, body, &self.runtime.identity)?;
        self.publish(guild_id, event.clone());
        Ok(event)
    }

    /// Tombstone a message this identity authored, then send the signed
    /// `MessageDeleted` to every connected peer.
    pub fn delete_message(&self, guild_id: GuildId, target: EventId) -> Result<SignedEvent> {
        let event = self
            .store()
            .delete_message(guild_id, target, &self.runtime.identity)?;
        self.publish(guild_id, event.clone());
        Ok(event)
    }

    /// Add this identity's reaction to a message and broadcast it.
    pub fn add_reaction(
        &self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
    ) -> Result<SignedEvent> {
        let event = self
            .store()
            .add_reaction(guild_id, target, emoji, &self.runtime.identity)?;
        self.publish(guild_id, event.clone());
        Ok(event)
    }

    /// Remove this identity's own reaction and broadcast the removal.
    pub fn remove_reaction(
        &self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
    ) -> Result<SignedEvent> {
        let event =
            self.store()
                .remove_reaction(guild_id, target, emoji, &self.runtime.identity)?;
        self.publish(guild_id, event.clone());
        Ok(event)
    }

    /// Record that this identity has read `channel_id` up to `event_id`.
    pub fn mark_read(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
    ) -> Result<SignedEvent> {
        let event =
            self.store()
                .mark_read(guild_id, channel_id, event_id, &self.runtime.identity)?;
        self.publish(guild_id, event.clone());
        Ok(event)
    }

    /// Unread message counts per channel for this identity.
    pub fn unread_counts(
        &self,
        guild_id: GuildId,
    ) -> Result<std::collections::HashMap<ChannelId, usize>> {
        Ok(self.store().unread_counts(guild_id, self.author_id())?)
    }

    /// Search folded message bodies in one guild, newest first.
    pub fn search(&self, guild_id: GuildId, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        Ok(self.store().search(guild_id, query, limit)?)
    }

    /// Search and report whether the walk stopped before the oldest event.
    pub fn search_page(&self, guild_id: GuildId, query: &str, limit: usize) -> Result<SearchPage> {
        Ok(self.store().search_page(guild_id, query, limit)?)
    }

    /// Search with an explicit scan budget, reporting a partial result.
    pub fn search_page_with_scan(
        &self,
        guild_id: GuildId,
        query: &str,
        limit: usize,
        scan_events: usize,
    ) -> Result<SearchPage> {
        Ok(self
            .store()
            .search_page_with_scan(guild_id, query, limit, scan_events)?)
    }

    // --- invites ---------------------------------------------------------

    /// Create a signed invite for a guild.
    ///
    /// `peers` are multiaddrs (including `/p2p/<peer-id>`) the joining node
    /// should dial. `expires_in_secs` is relative to now; `None` means the
    /// invite never expires.
    pub fn create_invite(
        &self,
        guild_id: GuildId,
        peers: Vec<String>,
        expires_in_secs: Option<u64>,
    ) -> Result<Invite> {
        let guild = self
            .store()
            .get_guild(guild_id)?
            .ok_or_else(|| CoreError::NotFound(format!("commune {guild_id}")))?;
        let expires_at = expires_in_secs.map(|seconds| now_unix().saturating_add(seconds));
        // The invite carries and is authorised by the guild's founder. A
        // non-founder cannot mint one until delegated admins land with the
        // roster.
        Ok(Invite::new_with_founder(
            guild.id,
            guild.name,
            &self.runtime.identity,
            guild.founder,
            peers,
            expires_at,
        )?)
    }

    /// Verify an invite, connect to its peers, and wait for the first sync.
    ///
    /// The network node stays connected after the call returns, so incoming
    /// messages keep arriving on [`Client::subscribe`]. A successful join also
    /// appends and broadcasts this identity's `MemberJoined`, so the founder
    /// and every other peer can see and profile the new member immediately.
    pub async fn join_guild(&self, invite: &Invite, options: NetworkOptions) -> Result<GuildMeta> {
        invite.verify()?;
        if invite.body.addresses.is_empty() {
            return Err(CoreError::InvalidInput("invite contains no peer addresses".into()).into());
        }
        let mut options = options;
        for address in &invite.body.addresses {
            options
                .dial
                .push(address.parse::<Multiaddr>().map_err(|error| {
                    CoreError::InvalidInput(format!("invalid peer multiaddr in invite: {error}"))
                })?);
        }

        let guild_id = invite.body.guild_id;
        // A release-aligned (or legacy v3) invite carries the admission
        // authority, so the join event records the code it redeemed. Older
        // codes keep the self-signed `MemberJoined` path untouched.
        let admission = invite
            .is_admission_capable()
            .then(|| AdmissionProof::new(invite.clone()));
        // The invite's founder is checked against the stored guild before any
        // network work, whether or not this client is already online. A live
        // node with no local guild record cannot enforce the pin, so it is
        // restarted as a pinned join rather than reused.
        let existing = self.store().get_guild(guild_id)?;
        if let Some(guild) = &existing
            && guild.founder != invite.body.founder
        {
            return Err(CoreError::InvalidInput(
                "invite founder does not match the local commune".into(),
            )
            .into());
        }
        // Joining a guild this client is already online in cannot produce a new
        // Synced event (the node is already connected, so `connect` is a
        // no-op), and waiting out the timeout would only tear down a healthy
        // connection. The invite's addresses are already covered by the
        // running node's want-list.
        let mut already_connected = self.is_connected(guild_id);
        if already_connected {
            if let Some(guild) = existing {
                self.ensure_joined_membership(guild_id, admission.as_ref())?;
                return Ok(guild);
            }
            self.disconnect(guild_id);
            already_connected = false;
        }

        let mut events = self.subscribe();
        // Pin the founder for the life of this node. A fresh store must not
        // accept a `GuildCreated` from anyone else, or a peer that knows the
        // guild id could claim it before the real history arrives.
        self.runtime
            .connect(
                guild_id,
                options,
                Some(invite.body.founder),
                admission.clone(),
            )
            .await?;

        // Phase one: an unreachable inviter produces nothing at all. Any event
        // imported from this guild is proof that the peer is there.
        let first = timeout(JOIN_TIMEOUT, async {
            loop {
                match events.recv().await {
                    Ok(ClientEvent::Synced { guild_id: id, .. }) if id == guild_id => break true,
                    Ok(ClientEvent::Event { guild_id: id, .. }) if id == guild_id => break false,
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break false,
                }
            }
        })
        .await;

        // Phase two: the peer answered, so let a long history finish syncing.
        let unreachable = first.is_err();
        let synced = match first {
            Ok(true) => true,
            Ok(false) => timeout(JOIN_SYNC_TIMEOUT, async {
                loop {
                    match events.recv().await {
                        Ok(ClientEvent::Synced { guild_id: id, .. }) if id == guild_id => {
                            break true;
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => break false,
                    }
                }
            })
            .await
            .unwrap_or(false),
            Err(_) => false,
        };

        // Joining means reaching the inviter, not merely finding the guild in
        // local history. A previous partial sync must not make an unreachable
        // invite look like a success.
        if !synced {
            // Leave no node behind: otherwise a retry with a corrected invite
            // would see the guild as "already connected", skip the dial, and
            // wait out the same timeout again. Only undo what this call
            // started; a pre-existing connection must survive a failed join.
            if !already_connected {
                self.disconnect(guild_id);
            }
            let waited = if unreachable {
                JOIN_TIMEOUT
            } else {
                JOIN_SYNC_TIMEOUT
            };
            return Err(ClientError::Timeout(waited));
        }

        // A joiner owns no roster entry until it authors an event, and a
        // silent joiner may never do so. Without this, the founder and every
        // other peer cannot see, profile, or open a direct message with the
        // new member until that member happens to post. The short author id
        // is the same placeholder the store gives any unknown author, and a
        // later rename replaces it.
        self.ensure_joined_membership(guild_id, admission.as_ref())?;

        self.store()
            .get_guild(guild_id)?
            .ok_or_else(|| CoreError::NotFound(format!("commune {guild_id} was not synced")).into())
    }

    /// Append this identity's membership event when the roster does not have
    /// it.
    ///
    /// With an admission proof this writes `MemberJoinedV2`; without one, the
    /// pre-admission `MemberJoined`, so version 1 and 2 codes keep working
    /// exactly as today. Idempotent: the store returns `None` when the author
    /// is already known. The event is echoed locally and broadcast so peers
    /// learn about the member at join time rather than at their first message.
    fn ensure_joined_membership(
        &self,
        guild_id: GuildId,
        admission: Option<&AdmissionProof>,
    ) -> Result<()> {
        let name = self.author_id().short();
        let event = match admission {
            Some(admission) => self.store().append_member_joined_v2(
                guild_id,
                &name,
                admission.clone(),
                &self.runtime.identity,
            )?,
            None => self
                .store()
                .append_member_joined(guild_id, &name, &self.runtime.identity)?,
        };
        if let Some(event) = event {
            self.publish(guild_id, event);
        }
        Ok(())
    }

    // --- networking ------------------------------------------------------

    /// Start the network node for one guild.
    ///
    /// Connecting an already connected guild is a no-op.
    ///
    /// # One guild per transport node
    ///
    /// Each call starts an independent libp2p node, but every node shares this
    /// client's identity and therefore advertises the same peer id. Running
    /// several nodes at once makes their DHT announcements collide and lands
    /// inbound connections on a node that only accepts one guild. A frontend
    /// that needs to be online in several guilds should stay offline per guild
    /// or use separate clients over the same [`SharedStorage`]:
    ///
    /// ```no_run
    /// # use ovvc_client::{Client, ClientConfig, StorageConfig};
    /// # fn demo(client: &Client) -> Result<(), Box<dyn std::error::Error>> {
    /// let other = Client::open(ClientConfig {
    ///     identity: client.identity().clone(),
    ///     storage: StorageConfig::Custom(client.storage()),
    /// })?;
    /// # Ok(())
    /// # }
    /// ```
    pub async fn connect(&self, guild_id: GuildId, options: NetworkOptions) -> Result<()> {
        self.runtime.connect(guild_id, options, None, None).await
    }

    /// Stop the network node for a guild. Local history stays available.
    pub fn disconnect(&self, guild_id: GuildId) {
        lock_unpoisoned(&self.runtime.nodes).remove(&guild_id);
    }

    pub fn is_connected(&self, guild_id: GuildId) -> bool {
        lock_unpoisoned(&self.runtime.nodes)
            .get(&guild_id)
            .is_some_and(ovvc_net::node::NodeHandle::is_alive)
    }

    /// The local peer id, if the guild is connected.
    pub fn peer_id(&self, guild_id: GuildId) -> Option<PeerId> {
        lock_unpoisoned(&self.runtime.nodes)
            .get(&guild_id)
            .map(|node| node.peer_id)
    }

    /// The node's current addresses and peer connections.
    ///
    /// This is a snapshot, not a live view: the node refreshes it once per
    /// event-loop turn, so a polling UI sees a value at most one event stale.
    /// It never fails, which keeps a status bar simple when a guild is not
    /// connected at all.
    pub fn connection_state(&self, guild_id: GuildId) -> ConnectionState {
        let nodes = lock_unpoisoned(&self.runtime.nodes);
        let Some(node) = nodes.get(&guild_id) else {
            return ConnectionState::default();
        };
        let status = node.status();
        ConnectionState {
            // A node whose loop has exited no longer hears or sends anything,
            // so reporting it as connected would leave every frontend showing
            // "online" for a swarm that is gone.
            connected: node.is_alive(),
            peer_id: Some(node.peer_id),
            peers: status.connected,
            listen_addresses: status.listening,
            external_addresses: status.external,
            dial_addresses: status.dial,
            nat: status.nat,
        }
    }

    /// Peers this guild's node has a live connection to.
    pub fn connected_peers(&self, guild_id: GuildId) -> Vec<PeerId> {
        self.connection_state(guild_id).peers
    }

    /// Addresses this guild's node is listening on.
    pub fn listen_addresses(&self, guild_id: GuildId) -> Vec<Multiaddr> {
        self.connection_state(guild_id).listen_addresses
    }

    /// Addresses known for guild peers, best first.
    pub fn dial_addresses(&self, guild_id: GuildId) -> Vec<Multiaddr> {
        self.connection_state(guild_id).dial_addresses
    }

    /// Ask the DHT for an author's announced addresses and dial them.
    pub fn lookup(&self, guild_id: GuildId, author: AuthorId) -> Result<()> {
        let nodes = lock_unpoisoned(&self.runtime.nodes);
        let node = nodes
            .get(&guild_id)
            .ok_or(ClientError::NotConnected(guild_id))?;
        node.lookup(author);
        Ok(())
    }

    /// Send an already-signed event to every connected peer in its guild.
    pub fn broadcast_event(&self, event: &SignedEvent) {
        self.runtime.broadcast_event(event);
    }

    /// Send an ephemeral control frame to every connected peer in its guild.
    ///
    /// Returns [`ClientError::NotConnected`] when the guild has no live node,
    /// matching [`Self::send_media`] instead of dropping the frame silently.
    pub fn broadcast_control(&self, frame: &ovvc_control::ControlFrame) -> Result<()> {
        self.runtime.broadcast_control(frame)
    }

    /// Send an ephemeral control frame to one guild member.
    ///
    /// WebRTC signalling names a target author. Resolving it to the peer's
    /// libp2p identity and sending only there keeps SDP and ICE candidates
    /// (which carry private addresses) away from the rest of the guild.
    ///
    /// Returns [`ClientError::NotConnected`] when the guild has no live node,
    /// or an invalid-input error when the author has no transport identity.
    pub fn send_control_to(
        &self,
        guild_id: GuildId,
        to: AuthorId,
        frame: &ovvc_control::ControlFrame,
    ) -> Result<()> {
        let peer = peer_id_for_author(to).ok_or_else(|| {
            ClientError::Core(CoreError::InvalidInput(format!(
                "author {to} has no transport identity"
            )))
        })?;
        let nodes = lock_unpoisoned(&self.runtime.nodes);
        let node = nodes
            .get(&guild_id)
            .ok_or(ClientError::NotConnected(guild_id))?;
        node.send_control_to(peer, frame.clone());
        Ok(())
    }

    /// Send one media frame for `channel_id` to the call members in `authors`.
    ///
    /// `authors` is the call roster; the local author is skipped, duplicates
    /// collapse to one peer and the target list is capped, so a caller never
    /// has to filter it first. The guild must be connected. The frame is not
    /// retried: this is the interim reliable/ordered phase 0 path, not RTP,
    /// and the next frame replaces it.
    pub fn send_media(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        packet: ovvc_media::MediaPacket,
        authors: &[AuthorId],
    ) -> Result<()> {
        self.runtime
            .send_media(guild_id, channel_id, packet, authors)
    }

    /// Stop every running node. Local history stays available and each guild
    /// may be reconnected later.
    pub fn shutdown(&self) {
        let mut nodes = lock_unpoisoned(&self.runtime.nodes);
        for (_, node) in nodes.drain() {
            node.shutdown();
        }
    }

    /// Wrap this client in an [`Arc`] for sharing between tasks.
    pub fn into_shared(self) -> Arc<Self> {
        Arc::new(self)
    }
}

// A frontend stores the client in a shared UI state or spawns tasks against
// it, so losing either bound is a breaking API change. Assert it here rather
// than discovering it at a call site.
const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Client>();
    assert_send_sync::<ClientEvent>();
    assert_send_sync::<ConnectionState>();
};

impl Runtime {
    fn store(&self) -> MutexGuard<'_, dyn Storage + 'static> {
        self.storage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn nodes(&self) -> MutexGuard<'_, HashMap<GuildId, NodeHandle>> {
        lock_unpoisoned(&self.nodes)
    }

    fn broadcast_event(&self, event: &SignedEvent) {
        if let Some(node) = self.nodes().get(&event.body.guild_id) {
            node.broadcast(event.clone());
        }
    }

    /// Echo a locally written event to subscribers, then to peers.
    ///
    /// Every local write goes through here so an attached daemon or frontend
    /// sees its own mutation on the same event stream as remote ones.
    fn publish(&self, guild_id: GuildId, event: SignedEvent) {
        let _ = self.events.send(ClientEvent::Event {
            guild_id,
            event: event.clone(),
        });
        self.broadcast_event(&event);
    }

    fn broadcast_control(&self, frame: &ovvc_control::ControlFrame) -> Result<()> {
        let nodes = self.nodes();
        let node = nodes
            .get(&frame.guild_id)
            .ok_or(ClientError::NotConnected(frame.guild_id))?;
        node.send_control(frame.clone());
        Ok(())
    }

    /// Forward one media frame to the call members named by `authors`.
    fn send_media(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        packet: ovvc_media::MediaPacket,
        authors: &[AuthorId],
    ) -> Result<()> {
        let targets = media_recipients(authors, self.identity.author_id());
        let nodes = self.nodes();
        let node = nodes
            .get(&guild_id)
            .ok_or(ClientError::NotConnected(guild_id))?;
        node.send_media(channel_id, packet, targets);
        Ok(())
    }

    async fn connect(
        self: &Arc<Self>,
        guild_id: GuildId,
        options: NetworkOptions,
        expected_founder: Option<AuthorId>,
        admission: Option<AdmissionProof>,
    ) -> Result<()> {
        let _guard = self.connect_lock.lock().await;
        // An unpinned connect for an existing guild still takes the founder
        // from the store. Otherwise a resume or repair that passes `None`
        // could win the lock first and leave a fresh store unpinned, reopening
        // the takeover race the invite pin exists to close.
        let expected_founder = match expected_founder {
            Some(founder) => Some(founder),
            None => self.store().get_guild(guild_id)?.map(|guild| guild.founder),
        };
        {
            let mut nodes = self.nodes();
            if let Some(node) = nodes.get(&guild_id)
                && node.is_alive()
                && node.expected_founder() == expected_founder
            {
                return Ok(());
            }
            // A node whose loop has exited, or whose pin is wrong, is no longer
            // the node this call needs, so drop it (its Drop shuts it down)
            // and start a replacement.
            nodes.remove(&guild_id);
        }

        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let mut config = NodeConfig::new(&self.identity, guild_id, Arc::clone(&self.storage));
        config.listen = options.listen;
        config.dial = options.dial;
        config.relay = options.relay;
        config.enable_upnp = options.upnp;
        config.enable_natpmp = options.natpmp;
        config.stun_servers = options.stun_servers.clone();
        config.low_bandwidth = *lock_unpoisoned(&self.low_bandwidth);
        let node = ovvc_net::node::start_with_expected_founder_and_admission(
            config,
            expected_founder,
            admission,
            event_tx,
        )
        .await
        .context("starting network node")?;

        let runtime = Arc::clone(self);
        tokio::spawn(forward_events(guild_id, event_rx, runtime));
        self.nodes().insert(guild_id, node);
        Ok(())
    }

    /// Create the local DM guild if it is missing, and make sure this identity
    /// is on its roster.
    ///
    /// Only the side that opens the conversation may create the guild. The
    /// recipient joins an existing log: two founders for one deterministic id
    /// conflict in [`Storage::import_event`], which would make the DM log
    /// unmergeable. When the log already exists, either side may call this,
    /// because appending the local `MemberJoined` is idempotent. A recipient
    /// without the log starts the node and waits; see
    /// [`Runtime::maybe_join_direct_guild`].
    fn ensure_direct_guild(&self, dm_id: GuildId, peer_name: &str, own_name: &str) -> Result<()> {
        let events = {
            let mut store = self.store();
            if store.get_guild(dm_id)?.is_some() {
                match store.append_member_joined(dm_id, own_name, &self.identity)? {
                    Some(event) => vec![event],
                    None => Vec::new(),
                }
            } else {
                store.create_guild_with_id(dm_id, peer_name, own_name, &self.identity)?;
                store
                    .events_after(dm_id, SyncCursor::start(), 64, 1024 * 1024)?
                    .events
            }
        };
        // A local subscriber (the daemon, a GUI) only learns a guild exists
        // through events or an explicit reply, so echo the creation and join.
        // Broadcasting them too covers the case where the peer's node is
        // already connected and completed its empty sync before the guild
        // existed here; otherwise it would have to wait for a reconnect.
        for event in events {
            self.publish(dm_id, event);
        }
        Ok(())
    }

    /// Start the DM node if it is not running, dialling addresses already
    /// known for `peer` on the context node. mDNS remains the fallback when
    /// the context node never met the peer.
    async fn ensure_direct_connected(
        self: &Arc<Self>,
        dm: GuildId,
        peer: AuthorId,
        context: GuildId,
    ) -> Result<()> {
        {
            let nodes = self.nodes();
            if nodes
                .get(&dm)
                .is_some_and(ovvc_net::node::NodeHandle::is_alive)
            {
                if let Some(node) = nodes.get(&dm) {
                    node.lookup(peer);
                }
                return Ok(());
            }
        }

        let mut options = NetworkOptions::default();
        if let Some(peer_id) = ovvc_net::peer_id_for_author(peer) {
            let nodes = self.nodes();
            if let Some(node) = nodes.get(&context) {
                options.dial = node.known_addrs(peer_id);
            }
        }
        self.connect(dm, options, None, None).await
    }

    /// Imported-event hook for the per-guild node loop.
    ///
    /// Two things live here that a frontend must not have to know about:
    /// opening the DM when the announcement arrives, and joining a DM guild
    /// that the opener created. Both run from the node's event loop, before
    /// the event is published, so the DM guild exists by the time a daemon or
    /// UI reacts to the announcement.
    fn handle_imported_event(self: &Arc<Self>, guild_id: GuildId, event: &SignedEvent) {
        let me = self.identity.author_id();
        match &event.body.kind {
            EventKind::DirectMessageOpened { peer, dm } if *peer == me => {
                // The sender created the DM guild. Start our node for it so it
                // can sync the opener's log; our own join waits for the
                // opening `MemberJoined` (see below). The connect is spawned
                // rather than awaited so one guild's node loop never waits on
                // another node starting, and so the announcement reaches
                // frontends immediately.
                let sender = event.body.author;
                if !self.direct_allowed(sender) {
                    // The event is stored by the import path. It becomes
                    // visible when the person enables non-friend DMs and the
                    // daemon calls `resume_direct_messages`.
                    return;
                }
                let runtime = Arc::clone(self);
                let dm = *dm;
                tokio::spawn(async move {
                    if let Err(error) = runtime.ensure_direct_connected(dm, sender, guild_id).await
                    {
                        let _ = runtime.events.send(ClientEvent::Error {
                            guild_id: Some(dm),
                            message: format!("could not open direct message: {error}"),
                        });
                    }
                });
            }
            // Any event from the peer can be the one that completes a DM
            // import: `GuildCreated` and the default channel may arrive after
            // the peer's `MemberJoined`, and a filtered import may drop that
            // join entirely. Retry on every remote event; the guild-id check
            // inside makes this a cheap no-op outside a DM.
            _ if event.body.author != me => {
                self.maybe_join_direct_guild(guild_id, event.body.author);
            }
            _ => {}
        }
    }

    /// Append our `MemberJoined` to a DM guild the peer created.
    ///
    /// The trigger is the peer's own `MemberJoined`: by that point the opening
    /// `GuildCreated` and default channel are already in the log, so the store
    /// accepts the join. A guild whose id is not `direct_guild_id` of this
    /// identity and the event author is an ordinary guild and is left alone.
    fn maybe_join_direct_guild(&self, guild_id: GuildId, peer: AuthorId) {
        let me = self.identity.author_id();
        if direct_guild_id(&me, &peer) != guild_id {
            return;
        }
        if !self.direct_allowed(peer) {
            return;
        }
        // Resolve a display name before taking the store lock; the lookup
        // itself walks the roster and must not re-enter the same mutex.
        let own_name = {
            let store = self.store();
            let members = match store.list_members(guild_id) {
                Ok(members) => members,
                Err(_) => return,
            };
            if members.iter().any(|member| member.author == me) {
                return;
            }
            if !members.iter().any(|member| member.author == peer) {
                return;
            }
            // A later event in a direct guild must not undo a deliberate
            // leave. The leave tombstone outranks the peer's roster entry
            // until this identity joins again.
            if store.has_departed(guild_id, me).unwrap_or(false) {
                return;
            }
            drop(store);
            self.display_name_shared_with(peer)
        };
        let joined = {
            let mut store = self.store();
            match store.append_member_joined(guild_id, &own_name, &self.identity) {
                Ok(Some(event)) => event,
                Ok(None) => return,
                Err(error) => {
                    let _ = self.events.send(ClientEvent::Error {
                        guild_id: Some(guild_id),
                        message: format!("could not join direct message: {error}"),
                    });
                    return;
                }
            }
        };
        self.publish(guild_id, joined);
    }

    /// This identity's display name in a guild that also has `peer`, falling
    /// back to any guild where it has a name, then to the short author id.
    fn display_name_shared_with(&self, peer: AuthorId) -> String {
        let me = self.identity.author_id();
        let store = self.store();
        let mut fallback = None;
        if let Ok(guilds) = store.list_guilds() {
            for guild in guilds {
                let Ok(members) = store.list_members(guild.id) else {
                    continue;
                };
                let Some(own) = members.iter().find(|member| member.author == me) else {
                    continue;
                };
                if members.iter().any(|member| member.author == peer) {
                    return own.display_name.clone();
                }
                fallback.get_or_insert_with(|| own.display_name.clone());
            }
        }
        fallback.unwrap_or_else(|| me.short())
    }
}

async fn forward_events(
    guild_id: GuildId,
    mut node_events: mpsc::UnboundedReceiver<NodeEvent>,
    runtime: Arc<Runtime>,
) {
    while let Some(event) = node_events.recv().await {
        if let NodeEvent::Event(event) = &event {
            runtime.handle_imported_event(guild_id, event);
        }
        let _ = runtime.events.send(map_event(guild_id, event));
    }
}

/// The peers one media frame should be sent to.
///
/// A call roster lists authors, including this identity; media is sent to the
/// other members. An author whose key is not a valid transport identity is
/// skipped, duplicates collapse to one peer, and the list is capped at
/// [`MAX_MEDIA_TARGETS`] exactly as the network command is.
fn media_recipients(authors: &[AuthorId], local: AuthorId) -> Vec<PeerId> {
    let mut peers = Vec::new();
    for author in authors {
        if peers.len() >= MAX_MEDIA_TARGETS {
            break;
        }
        if *author == local {
            continue;
        }
        let Some(peer) = peer_id_for_author(*author) else {
            continue;
        };
        if !peers.contains(&peer) {
            peers.push(peer);
        }
    }
    peers
}

fn map_event(guild_id: GuildId, event: NodeEvent) -> ClientEvent {
    match event {
        NodeEvent::Listening(address) => ClientEvent::Listening { guild_id, address },
        NodeEvent::ExternalAddr(address) => ClientEvent::ExternalAddr { guild_id, address },
        NodeEvent::ExternalAddrRemoved(address) => {
            ClientEvent::ExternalAddrRemoved { guild_id, address }
        }
        NodeEvent::PeerConnected(peer) => ClientEvent::PeerConnected { guild_id, peer },
        NodeEvent::PeerDisconnected(peer) => ClientEvent::PeerDisconnected { guild_id, peer },
        NodeEvent::HolePunch { peer, success } => ClientEvent::HolePunch {
            guild_id,
            peer,
            success,
        },
        NodeEvent::Synced(peer) => ClientEvent::Synced { guild_id, peer },
        NodeEvent::Event(event) => ClientEvent::Event { guild_id, event },
        NodeEvent::Control(frame) => ClientEvent::Control { guild_id, frame },
        NodeEvent::Media {
            channel_id,
            packet,
            from,
        } => {
            // The transport proves who sent the frame. Do not forward a packet
            // whose claimed author is not the key that peer id pins: a
            // frontend is entitled to treat `Media` as one member's frame.
            if peer_id_for_author(packet.author) != Some(from) {
                return ClientEvent::Error {
                    guild_id: Some(guild_id),
                    message: format!(
                        "dropped media frame claiming {} from {from}",
                        packet.author.short()
                    ),
                };
            }
            ClientEvent::Media {
                guild_id,
                channel_id,
                packet,
                from: from.to_string(),
            }
        }
        NodeEvent::LookingUp(author) => ClientEvent::LookingUp { guild_id, author },
        NodeEvent::PeerFound { author, addresses } => ClientEvent::PeerFound {
            guild_id,
            author,
            addresses,
        },
        NodeEvent::LookupFailed { author, reason } => ClientEvent::LookupFailed {
            guild_id,
            author,
            reason,
        },
        NodeEvent::Error(message) => ClientEvent::Error {
            guild_id: Some(guild_id),
            message,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A node whose swarm task has exited stays in the map until something
    /// removes it. `connect` used to answer Ok for that dead entry, so the
    /// daemon's repair pass could never bring the guild back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connect_replaces_a_node_whose_loop_has_exited() {
        let dir = tempfile::tempdir().unwrap();
        let client = Client::open_local(dir.path()).unwrap();
        let guild = client.create_guild("liveness").unwrap();
        let options = NetworkOptions {
            listen: vec!["/ip4/0.0.0.0/tcp/0".parse().unwrap()],
            ..NetworkOptions::default()
        };

        client.connect(guild.id, options.clone()).await.unwrap();
        assert!(client.is_connected(guild.id));

        {
            let nodes = client.runtime.nodes.lock().unwrap();
            nodes.get(&guild.id).expect("node").shutdown();
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while client.is_connected(guild.id) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the shut-down node never left the map as dead"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(
            client.connection_state(guild.id).peers.is_empty(),
            "a dead node must not claim peers"
        );

        client.connect(guild.id, options).await.unwrap();
        assert!(
            client.is_connected(guild.id),
            "connect returned Ok without starting a replacement node"
        );
    }

    #[test]
    fn the_inbound_dm_policy_hides_a_stranger_and_honours_blocks() {
        let dir = tempfile::tempdir().expect("temp dir");
        let client = Client::open_local(dir.path()).expect("client");
        let stranger = AuthorId([91; 32]);

        // Permissive until the daemon supplies the real policy.
        assert!(client.direct_allowed(stranger));
        client.set_direct_policy(false, &[], &[]);
        assert!(!client.direct_allowed(stranger));
        client.set_direct_policy(false, &[stranger], &[]);
        assert!(client.direct_allowed(stranger));
        client.set_direct_policy(true, &[stranger], &[stranger]);
        assert!(
            !client.direct_allowed(stranger),
            "a block wins over both consent and friendship"
        );
    }

    /// The daemon passes the whole call roster; the client is responsible for
    /// turning it into the peers that should receive one frame. No swarm is
    /// needed for this: the live path is covered by the daemon's e2e tests.
    #[test]
    fn media_recipients_skip_the_local_author_and_duplicates() {
        let local = Identity::from_seed([1u8; 32]).author_id();
        let first = Identity::from_seed([2u8; 32]).author_id();
        let second = Identity::from_seed([3u8; 32]).author_id();

        let peers = media_recipients(&[local, first, first, second], local);
        assert_eq!(
            peers,
            vec![
                peer_id_for_author(first).expect("valid author key"),
                peer_id_for_author(second).expect("valid author key"),
            ],
            "the local author and a duplicate must not receive a frame"
        );
        assert!(media_recipients(&[local], local).is_empty());
    }

    #[test]
    fn media_recipients_are_capped() {
        let local = Identity::from_seed([0u8; 32]).author_id();
        let authors: Vec<AuthorId> = (1..=MAX_MEDIA_TARGETS as u8 + 4)
            .map(|seed| Identity::from_seed([seed; 32]).author_id())
            .collect();
        let peers = media_recipients(&authors, local);
        assert_eq!(peers.len(), MAX_MEDIA_TARGETS);
    }

    /// A local mutation must reach subscribers without a node running, or an
    /// attached daemon's frontends never see their own rename or leave.
    #[test]
    fn local_writes_are_echoed_to_subscribers() {
        let dir = tempfile::tempdir().unwrap();
        let client = Client::open_local(dir.path()).unwrap();
        let guild = client.create_guild("echo").unwrap();
        let mut events = client.subscribe();

        client
            .set_display_name(guild.id, "renamed locally")
            .unwrap();
        match events.try_recv().expect("the local rename must be echoed") {
            ClientEvent::Event { guild_id, event } => {
                assert_eq!(guild_id, guild.id);
                assert!(
                    matches!(event.body.kind, EventKind::MemberRenamed { .. }),
                    "expected MemberRenamed, got {:?}",
                    event.body.kind
                );
            }
            other => panic!("expected a local Event, got {other:?}"),
        }

        client.leave_guild(guild.id).unwrap();
        match events.try_recv().expect("the local leave must be echoed") {
            ClientEvent::Event { guild_id, event } => {
                assert_eq!(guild_id, guild.id);
                assert!(
                    matches!(event.body.kind, EventKind::MemberLeft),
                    "expected MemberLeft, got {:?}",
                    event.body.kind
                );
            }
            other => panic!("expected a local Event, got {other:?}"),
        }
    }

    /// A later event in a direct guild must not undo a deliberate leave. The
    /// rejoin path exists for an imported log that arrives out of order, not
    /// for reopening a conversation the user closed.
    #[test]
    fn a_later_direct_event_does_not_undo_a_leave() {
        let dir = tempfile::tempdir().unwrap();
        let client = Client::open_local(dir.path()).unwrap();
        let me = client.author_id();
        let peer = Identity::from_seed([9u8; 32]);
        let dm = direct_guild_id(&me, &peer.author_id());

        client
            .runtime
            .ensure_direct_guild(dm, "peer", "me")
            .unwrap();
        client
            .store()
            .append_member_joined(dm, "peer", &peer)
            .unwrap();
        client.leave_guild(dm).unwrap();

        let roster = client.store().list_members(dm).unwrap();
        assert!(
            !roster.iter().any(|member| member.author == me),
            "the leave must remove this identity from the roster"
        );
        assert!(
            roster
                .iter()
                .any(|member| member.author == peer.author_id()),
            "the peer stays on the roster"
        );

        client.runtime.maybe_join_direct_guild(dm, peer.author_id());

        let roster = client.store().list_members(dm).unwrap();
        assert!(
            !roster.iter().any(|member| member.author == me),
            "a later event must not rejoin a direct conversation we left"
        );
    }

    /// The transport proves who sent a media frame. A packet claiming another
    /// author must not reach a frontend as that author's frame.
    #[test]
    fn media_from_the_wrong_peer_is_rejected() {
        let guild_id = GuildId([4u8; 32]);
        let channel_id = ChannelId([5u8; 16]);
        let honest = Identity::from_seed([2u8; 32]);
        let liar = Identity::from_seed([3u8; 32]);
        let from = peer_id_for_author(honest.author_id()).expect("valid peer id");
        let packet = ovvc_media::MediaPacket::new(
            ovvc_media::MediaKind::Audio,
            ovvc_media::CallId::for_channel(channel_id),
            liar.author_id(),
            0,
            0,
            vec![1, 2, 3],
        )
        .expect("valid packet");

        match map_event(
            guild_id,
            NodeEvent::Media {
                channel_id,
                packet,
                from,
            },
        ) {
            ClientEvent::Error {
                guild_id: Some(mapped),
                message,
            } => {
                assert_eq!(mapped, guild_id);
                assert!(
                    message.contains("dropped media frame"),
                    "unexpected error: {message}"
                );
            }
            other => panic!("expected the frame to be rejected, got {other:?}"),
        }
    }

    /// A friend request and its accepted response are ordinary writes: the
    /// peer's client shares the store, sees the request, answers it, and both
    /// signed events are visible in the guild log.
    #[test]
    fn friend_requests_and_responses_are_shared_events() {
        let dir = tempfile::tempdir().unwrap();
        let alice = Client::open_local(dir.path()).unwrap();
        let bob_identity = Identity::from_seed([241u8; 32]);
        let guild = alice.create_guild("friends").unwrap();

        {
            let storage = alice.storage();
            let mut store = storage.lock().unwrap();
            store
                .append_member_joined(guild.id, "bob", &bob_identity)
                .expect("bob joins")
                .expect("a new member");
        }
        let bob = Client::with_storage(bob_identity, alice.storage()).unwrap();

        let request = alice
            .send_friend_request(guild.id, bob.author_id())
            .expect("alice asks bob");
        assert!(matches!(
            request.body.kind,
            EventKind::FriendRequested { peer } if peer == bob.author_id()
        ));

        // Bob sees the request in the same context log and accepts it.
        let page = bob.events_since(guild.id, None, 100).unwrap();
        assert!(
            page.events.iter().any(|event| matches!(
                event.body.kind,
                EventKind::FriendRequested { peer } if peer == bob.author_id()
            )),
            "bob must see the request"
        );
        let response = bob
            .respond_friend_request(guild.id, alice.author_id(), true)
            .expect("bob accepts");
        assert!(matches!(
            response.body.kind,
            EventKind::FriendResponded {
                peer,
                accepted: true
            } if peer == alice.author_id()
        ));

        // The request must name a member of the context guild.
        assert!(
            alice
                .send_friend_request(guild.id, AuthorId([242u8; 32]))
                .is_err()
        );
        assert!(
            alice
                .send_friend_request(guild.id, alice.author_id())
                .is_err()
        );
    }
}
