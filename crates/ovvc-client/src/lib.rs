//! Frontend-facing client facade for ovvc.
//!
//! A frontend (GUI, TUI, web shell, bot) depends on this crate alone and gets:
//!
//! * a verified, signed event log behind [`Storage`] (with a default on-disk
//!   backend from [`Store`], or a custom one), and
//! * optional peer-to-peer networking per guild, exposed as an event stream a
//!   frontend can render however it likes.
//!
//! Nothing here is tied to a terminal, a window toolkit, or a particular
//! transport. The event model, the storage contract, and the network protocol
//! live in `ovvc-core` and `ovvc-net`; this crate composes them.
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

use std::collections::HashMap;
#[cfg(feature = "store")]
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use anyhow::Context;
use ovvc_core::error::CoreError;
use ovvc_core::model::now_unix;
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;

use ovvc_net::node::{NodeConfig, NodeEvent, NodeHandle};

pub use ovvc_core::{
    AuthorId, ChannelId, ChannelMeta, EventBody, EventId, EventKind, GuildId, GuildMeta, Identity,
    Invite, InviteBody, MAX_EMOJI_BYTES, MAX_MENTIONS, MemberInfo, Reaction, ReplyRef, SearchHit,
    SharedStorage, SignedEvent, Storage, TimelineEntry, has_mention_syntax, parse_mentions,
    shared_storage, timeline,
};
pub use ovvc_net::{Multiaddr, PeerId, peer_id_for_author};
#[cfg(feature = "store")]
pub use ovvc_store::Store;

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
    #[error("guild {0} is not connected")]
    NotConnected(GuildId),
    #[error("timed out after {0:?}")]
    Timeout(Duration),
}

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

/// How a client should listen and which peers it should dial first.
#[derive(Debug, Clone, Default)]
pub struct NetworkOptions {
    /// Addresses to listen on. Empty means the node's default wildcard bind.
    pub listen: Vec<Multiaddr>,
    /// Peers to dial immediately. These also seed the DHT routing table.
    pub dial: Vec<Multiaddr>,
    /// Relay address used for NAT traversal and hole punching.
    pub relay: Option<Multiaddr>,
    /// Ask the router for a port mapping over UPnP IGD.
    pub upnp: bool,
    /// Ask the router for a port mapping over NAT-PMP.
    pub natpmp: bool,
}

/// Everything needed to construct a [`Client`].
pub struct ClientConfig {
    pub identity: Identity,
    pub storage: StorageConfig,
}

/// Events emitted by a connected client.
///
/// One stream covers every connected guild; each variant carries the guild it
/// belongs to. Events are best-effort: a slow subscriber may lag behind, which
/// it learns from `broadcast::error::RecvError::Lagged`.
#[derive(Debug, Clone)]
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
    Error {
        guild_id: Option<GuildId>,
        message: String,
    },
}

const EVENT_CHANNEL_CAPACITY: usize = 1024;
/// How long [`Client::join_guild`] waits for the first sign of life (a synced
/// peer or the first imported event) before it declares the invite unreachable.
const JOIN_TIMEOUT: Duration = Duration::from_secs(15);
/// Once the inviter is clearly there, a large history may take much longer to
/// finish. The join is still working, so it gets its own budget instead of
/// failing at the connection timeout.
const JOIN_SYNC_TIMEOUT: Duration = Duration::from_secs(180);

/// A frontend-facing handle to one identity's local history and peer network.
///
/// `Client` is `Send + Sync`; share it behind an [`Arc`] (or use
/// [`Client::into_shared`]) if several UI tasks need it.
pub struct Client {
    identity: Identity,
    storage: SharedStorage,
    events: broadcast::Sender<ClientEvent>,
    nodes: Mutex<HashMap<GuildId, NodeHandle>>,
    /// Serialises `connect`: without it two concurrent calls for the same
    /// guild can both pass the "already connected" check across the await and
    /// start two nodes that share one peer id.
    connect_lock: tokio::sync::Mutex<()>,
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
            identity: config.identity,
            storage,
            events,
            nodes: Mutex::new(HashMap::new()),
            connect_lock: tokio::sync::Mutex::new(()),
        })
    }

    /// Open the default on-disk client for `data_dir`.
    ///
    /// The identity is loaded from `<data_dir>/identity.key`, creating it on
    /// first use, and the event store lives in the same directory. Requires the
    /// `store` feature (enabled by default).
    #[cfg(feature = "store")]
    pub fn open_local(data_dir: impl AsRef<Path>) -> Result<Self> {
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
            identity,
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
        &self.identity
    }

    pub fn author_id(&self) -> AuthorId {
        self.identity.author_id()
    }

    /// The storage backend, for frontends that need to share it with their own
    /// components.
    pub fn storage(&self) -> SharedStorage {
        Arc::clone(&self.storage)
    }

    /// Subscribe to network events. Each call returns an independent receiver.
    pub fn subscribe(&self) -> broadcast::Receiver<ClientEvent> {
        self.events.subscribe()
    }

    fn store<'a>(&'a self) -> MutexGuard<'a, dyn Storage + 'static> {
        self.storage.lock().expect("storage mutex poisoned")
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
        Ok(self.store().create_guild(name, &self.identity)?.guild)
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
                .create_channel_with_event(guild_id, name, &self.identity)?;
        if let Some(event) = event {
            let _ = self.events.send(ClientEvent::Event {
                guild_id,
                event: event.clone(),
            });
            self.broadcast_event(&event);
        }
        Ok(channel)
    }

    /// The `#general` channel if present, otherwise the first channel.
    pub fn default_channel(&self, guild_id: GuildId) -> Result<ChannelMeta> {
        let channels = self.list_channels(guild_id)?;
        channels
            .iter()
            .find(|channel| channel.name == "general")
            .or_else(|| channels.first())
            .cloned()
            .ok_or_else(|| CoreError::NotFound(format!("channel in guild {guild_id}")).into())
    }

    pub fn list_members(&self, guild_id: GuildId) -> Result<Vec<MemberInfo>> {
        Ok(self.store().list_members(guild_id)?)
    }

    /// Set the display name recorded for this identity in a guild.
    ///
    /// When the name actually changes this appends a signed `MemberRenamed`
    /// event and broadcasts it, so peers learn the new name through the normal
    /// event path instead of keeping a stale local roster entry.
    pub fn set_display_name(&self, guild_id: GuildId, display_name: &str) -> Result<()> {
        let event = self
            .store()
            .set_display_name(guild_id, display_name, &self.identity)?;
        if let Some(event) = event {
            self.broadcast_event(&event);
        }
        Ok(())
    }

    /// Append and broadcast a signed `MemberLeft` for this identity. The guild
    /// and its history remain on disk; leaving is a roster change, not a local
    /// delete.
    pub fn leave_guild(&self, guild_id: GuildId) -> Result<()> {
        let event = self.store().leave_guild(guild_id, &self.identity)?;
        if let Some(event) = event {
            self.broadcast_event(&event);
        }
        Ok(())
    }

    pub fn history(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: usize,
    ) -> Result<Vec<SignedEvent>> {
        Ok(self.store().history(guild_id, channel_id, limit)?)
    }

    pub fn get_event(&self, guild_id: GuildId, event_id: EventId) -> Result<Option<SignedEvent>> {
        Ok(self.store().get_event(guild_id, event_id)?)
    }

    /// Sign and store a message, then send it to every connected peer in the
    /// guild. The returned event is the one that was stored.
    pub fn post_message(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
    ) -> Result<SignedEvent> {
        let event = self
            .store()
            .post_message(guild_id, channel_id, body, &self.identity)?;
        // Local echo: a frontend that renders from the event stream sees its
        // own message without polling storage after every send. Receivers
        // filter on the author when they only want remote messages.
        let _ = self.events.send(ClientEvent::Event {
            guild_id,
            event: event.clone(),
        });
        self.broadcast_event(&event);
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
            &self.identity,
        )?;
        let _ = self.events.send(ClientEvent::Event {
            guild_id,
            event: event.clone(),
        });
        self.broadcast_event(&event);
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
            .edit_message(guild_id, target, body, &self.identity)?;
        let _ = self.events.send(ClientEvent::Event {
            guild_id,
            event: event.clone(),
        });
        self.broadcast_event(&event);
        Ok(event)
    }

    /// Tombstone a message this identity authored, then send the signed
    /// `MessageDeleted` to every connected peer.
    pub fn delete_message(&self, guild_id: GuildId, target: EventId) -> Result<SignedEvent> {
        let event = self
            .store()
            .delete_message(guild_id, target, &self.identity)?;
        let _ = self.events.send(ClientEvent::Event {
            guild_id,
            event: event.clone(),
        });
        self.broadcast_event(&event);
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
            .add_reaction(guild_id, target, emoji, &self.identity)?;
        let _ = self.events.send(ClientEvent::Event {
            guild_id,
            event: event.clone(),
        });
        self.broadcast_event(&event);
        Ok(event)
    }

    /// Remove this identity's own reaction and broadcast the removal.
    pub fn remove_reaction(
        &self,
        guild_id: GuildId,
        target: EventId,
        emoji: &str,
    ) -> Result<SignedEvent> {
        let event = self
            .store()
            .remove_reaction(guild_id, target, emoji, &self.identity)?;
        let _ = self.events.send(ClientEvent::Event {
            guild_id,
            event: event.clone(),
        });
        self.broadcast_event(&event);
        Ok(event)
    }

    /// Record that this identity has read `channel_id` up to `event_id`.
    pub fn mark_read(
        &self,
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
    ) -> Result<SignedEvent> {
        let event = self
            .store()
            .mark_read(guild_id, channel_id, event_id, &self.identity)?;
        let _ = self.events.send(ClientEvent::Event {
            guild_id,
            event: event.clone(),
        });
        self.broadcast_event(&event);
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
            .ok_or_else(|| CoreError::NotFound(format!("guild {guild_id}")))?;
        let expires_at = expires_in_secs.map(|seconds| now_unix().saturating_add(seconds));
        Ok(Invite::new(
            guild.id,
            guild.name,
            &self.identity,
            peers,
            expires_at,
        )?)
    }

    /// Verify an invite, connect to its peers, and wait for the first sync.
    ///
    /// The network node stays connected after the call returns, so incoming
    /// messages keep arriving on [`Client::subscribe`].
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
        // Joining a guild this client is already online in cannot produce a new
        // Synced event (the node is already connected, so `connect` is a
        // no-op), and waiting out the timeout would only tear down a healthy
        // connection. The invite's addresses are already covered by the
        // running node's want-list.
        let already_connected = self.is_connected(guild_id);
        if already_connected && let Some(guild) = self.store().get_guild(guild_id)? {
            return Ok(guild);
        }

        let mut events = self.subscribe();
        self.connect(guild_id, options).await?;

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

        self.store()
            .get_guild(guild_id)?
            .ok_or_else(|| CoreError::NotFound(format!("guild {guild_id} was not synced")).into())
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
        let _guard = self.connect_lock.lock().await;
        if self
            .nodes
            .lock()
            .expect("node map mutex poisoned")
            .contains_key(&guild_id)
        {
            return Ok(());
        }

        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let node = ovvc_net::node::start(
            NodeConfig {
                identity_seed: self.identity.seed(),
                guild_id,
                store: Arc::clone(&self.storage),
                listen: options.listen,
                dial: options.dial,
                relay: options.relay,
                enable_upnp: options.upnp,
                enable_natpmp: options.natpmp,
            },
            event_tx,
        )
        .await
        .context("starting network node")?;

        let events = self.events.clone();
        tokio::spawn(forward_events(guild_id, event_rx, events));
        self.nodes
            .lock()
            .expect("node map mutex poisoned")
            .insert(guild_id, node);
        Ok(())
    }

    /// Stop the network node for a guild. Local history stays available.
    pub fn disconnect(&self, guild_id: GuildId) {
        self.nodes
            .lock()
            .expect("node map mutex poisoned")
            .remove(&guild_id);
    }

    pub fn is_connected(&self, guild_id: GuildId) -> bool {
        self.nodes
            .lock()
            .expect("node map mutex poisoned")
            .contains_key(&guild_id)
    }

    /// The local peer id, if the guild is connected.
    pub fn peer_id(&self, guild_id: GuildId) -> Option<PeerId> {
        self.nodes
            .lock()
            .expect("node map mutex poisoned")
            .get(&guild_id)
            .map(|node| node.peer_id)
    }

    /// Ask the DHT for an author's announced addresses and dial them.
    pub fn lookup(&self, guild_id: GuildId, author: AuthorId) -> Result<()> {
        let nodes = self.nodes.lock().expect("node map mutex poisoned");
        let node = nodes
            .get(&guild_id)
            .ok_or(ClientError::NotConnected(guild_id))?;
        node.lookup(author);
        Ok(())
    }

    /// Send an already-signed event to every connected peer in its guild.
    pub fn broadcast_event(&self, event: &SignedEvent) {
        if let Some(node) = self
            .nodes
            .lock()
            .expect("node map mutex poisoned")
            .get(&event.body.guild_id)
        {
            node.broadcast(event.clone());
        }
    }

    /// Send an ephemeral control frame to every connected peer in its guild.
    pub fn broadcast_control(&self, frame: &ovvc_control::ControlFrame) {
        if let Some(node) = self
            .nodes
            .lock()
            .expect("node map mutex poisoned")
            .get(&frame.guild_id)
        {
            node.send_control(frame.clone());
        }
    }

    /// Wrap this client in an [`Arc`] for sharing between tasks.
    pub fn into_shared(self) -> Arc<Self> {
        Arc::new(self)
    }
}

async fn forward_events(
    guild_id: GuildId,
    mut node_events: mpsc::UnboundedReceiver<NodeEvent>,
    events: broadcast::Sender<ClientEvent>,
) {
    while let Some(event) = node_events.recv().await {
        let _ = events.send(map_event(guild_id, event));
    }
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
