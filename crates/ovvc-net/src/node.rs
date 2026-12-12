use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use anyhow::Result;
use futures::StreamExt;
use libp2p::connection_limits::{self, ConnectionLimits};
use libp2p::kad::store::MemoryStore;
use libp2p::multiaddr::Protocol;
use libp2p::request_response::OutboundRequestId;
use libp2p::request_response::{self, InboundRequestId, ProtocolSupport, ResponseChannel, cbor};
use libp2p::swarm::DialError;
use libp2p::swarm::dial_opts::{DialOpts, PeerCondition};
use libp2p::swarm::{ConnectionId, NetworkBehaviour, SwarmEvent};
use libp2p::{
    Multiaddr, PeerId, StreamProtocol, Swarm, SwarmBuilder, dcutr, identify, kad, mdns, noise,
    ping, relay, tcp, yamux,
};
use ovvc_control::{ControlFrame, ControlKind, ReplayGuard, now_ms};
use ovvc_core::roles::{Permission, PermissionDenied, denied};
use ovvc_core::{
    AdmissionProof, AttachmentId, AuthorId, BLOB_CHUNK_BYTES, ChannelId, CoalesceAction, Coalescer,
    EventId, EventKind, GuildId, Identity, LowBandwidthTransport, MAX_ATTACHMENT_BYTES,
    ROSTER_ADOPTED_KIND_TAG, SharedStorage, SignedEvent, SyncCursor, hash_bytes, now_unix,
};
use ovvc_media::{CallId, MediaPacket};
use ovvc_nat::{MappingProtocols, TransportProtocol, map_port};
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};

use crate::announce::{Announcement, MAX_ANNOUNCED_ADDRESSES};
use crate::courier::CourierConfig;
use crate::{author_for_peer, peer_id_for_author};

/// Set `OVVC_NET_TRACE` (to any value) to print discovery and dial decisions
/// to stderr. Off in normal runs; used to diagnose a peer that never appears
/// on the LAN.
fn trace(message: std::fmt::Arguments<'_>) {
    use std::sync::OnceLock;
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if *ENABLED.get_or_init(|| std::env::var_os("OVVC_NET_TRACE").is_some()) {
        eprintln!("ovvc-net: {message}");
    }
}

macro_rules! trace_net {
    ($($arg:tt)*) => {
        trace(format_args!($($arg)*))
    };
}

/// The request/response protocol this build speaks.
///
/// Version 2 added `WireResponse::GuildMismatch`. Version 3 added the admission
/// feature: `Hello` carries an optional `AdmissionProof`, and `Sync`,
/// `Deliver`, `Control`, `Blob` and `Media` require the connection's author to
/// be a roster member or to have been admitted by that proof. Version 4 makes
/// sync channel-aware: `ChannelSync` asks for one channel's range, `Events`
/// carries the cursor the responder examined, and `VIEW_CHANNEL` gates the
/// channel-scoped `Sync`/`Deliver`/`Blob` paths. Version 5 adds
/// `WireResponse::Compressed`, an optional DEFLATE wrapper a low-bandwidth peer
/// may put around a response frame. The request and response shapes changed,
/// so the protocol name changes and an older peer fails negotiation instead of
/// reading a frame it cannot answer or decode.
const PROTOCOL: &str = "/ovvc/5";
/// The previous major, named in the refusal users see.
const PROTOCOL_LEGACY: &str = "/ovvc/4";
const SYNC_BATCH: u32 = 500;
/// Keep one sync response comfortably below the request-response codec's
/// response limit (10 MiB) and small enough that a slow page does not stall
/// the event loop. A single oversized event is still sent on its own.
const SYNC_MAX_BYTES: usize = 768 * 1024;
/// A single sync walk may not page forever. If it does, pause and resume from
/// the cursor reached so far; duplicate events are cheap because imports
/// dedupe.
const SYNC_MAX_PAGES: u32 = 200;
/// How many guild pages one `Sync` request may scan while skipping content the
/// requester may not view. The bounded scan keeps one request from reading the
/// whole guild log; `Events::next` lets the requester resume after the last
/// event examined even when the page carried no visible event.
const SYNC_SCAN_PAGES: u32 = 20;
/// Stable refusal for a blob that no visible channel or profile references.
const BLOB_NOT_VISIBLE: &str = "attachment is not visible in any channel this author can view";
const SYNC_RETRY_DELAY: Duration = Duration::from_secs(2);
/// Delay before retrying a Hello that could not be sent safely, or that timed
/// out. Kept separate from `SYNC_RETRY_DELAY` so the two concerns can diverge
/// without one silently changing the other's pacing.
const HELLO_RETRY_DELAY: Duration = Duration::from_secs(2);
/// Safety net: periodically re-walk a peer's history even when nothing failed.
/// Incoming deliveries are already live; this closes any gap left by a lost
/// delivery or a page that raced a concurrent write.
///
/// The walk starts at the cursor reached by the last completed sync, so an
/// idle guild costs one small response per peer per interval. It is also the
/// receiver's recovery path for a broadcast the sender could not deliver, so
/// it has to be short enough that a lost message does not look like a bug.
/// Half a minute is one request per peer on an idle guild, and a storm does
/// not make it run more often because a walk already in flight is left alone.
const SYNC_RESYNC_INTERVAL: Duration = Duration::from_secs(30);
/// The DHT only learns about peers that joined after the first bootstrap, so
/// it is refreshed periodically. This stays on its own longer timer because a
/// bootstrap is a routing query, not a history recovery, and it should not
/// follow the sync interval down.
const KAD_BOOTSTRAP_INTERVAL: Duration = Duration::from_secs(300);
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(1);
/// A guild peer that drops is redialled automatically, with exponential
/// backoff. Without this a chat left open overnight stays silent after one
/// network blip: mDNS re-announces a peer roughly every six minutes and only
/// for hosts on the same link.
const RECONNECT_MIN: Duration = Duration::from_secs(3);
const RECONNECT_MAX: Duration = Duration::from_secs(60);
/// How long an address that answered Hello for another guild is left out of
/// the dial candidates.
///
/// The record is per address, not per peer: one daemon serves every guild it
/// hosts from a single author identity, so its peer id is the same on each
/// guild's listening port. A refusal from one port says nothing about the
/// others, and banning the peer id used to block the port that does serve
/// this guild for the whole ten minutes. Its mDNS announcements and Identify
/// messages keep arriving after the mismatch, and every one of them used to
/// open a fresh connection only to be refused again; per-address records stop
/// that loop without taking the good port with it.
const MISMATCH_QUARANTINE: Duration = Duration::from_secs(600);
/// How many times a peer is redialled after one of its addresses answered from
/// another guild, and how many wrong-guild addresses are remembered per peer.
/// Both bound the work a peer can cause: one retry round per refusal, then
/// discovery has to produce a new address.
const MISMATCH_RETRIES: u32 = 3;
const MAX_WRONG_GUILD_ADDRS: usize = 32;
/// Discovery paths (mDNS, Identify, DHT) may report the same peer many times a
/// second. One dial per peer per cooldown keeps a noisy link from turning into
/// a dial storm, while reconnect backoff already spaces out guild peers.
const DISCOVERY_DIAL_COOLDOWN: Duration = Duration::from_secs(2);
/// A rejected or lost `Deliver` is retried a few times with backoff. Most
/// rejections are ordering: a message can arrive before the `ChannelCreated`
/// event it depends on, and the retry succeeds once that lands. The periodic
/// resync is the final backstop.
const DELIVERY_RETRY_BASE: Duration = Duration::from_secs(2);
const DELIVERY_MAX_ATTEMPTS: u32 = 6;
/// After the fast retries, a delivery keeps going at this slower pace. The
/// limit is high enough that a peer stuck behind a long stall still recovers,
/// and the queue cap bounds the memory a permanently half-dead peer can use.
const DELIVERY_SLOW_DELAY: Duration = Duration::from_secs(30);
const DELIVERY_SLOW_ATTEMPTS: u32 = 64;
/// A message body can be 16 KiB, so this cap is about 8 MiB of retained events.
/// Anything evicted is still recovered by the periodic sync.
const DELIVERY_QUEUE_CAP: usize = 512;
/// A connected peer that never completes Hello (it does not speak the
/// protocol, or keeps failing the exchange) is dropped after this many tries
/// instead of being asked every two seconds forever.
const HELLO_MAX_ATTEMPTS: u32 = 5;
/// How long a peer that failed the handshake is left alone.
///
/// This is deliberately much shorter than `MISMATCH_QUARANTINE`: a timeout or
/// an unsupported protocol does not say which guild an address serves, and a
/// slow or temporarily overloaded but healthy listener must not be taken out
/// of play for ten minutes. Only an actual guild refusal is recorded as a
/// wrong-guild address. See `rejected` and `wrong_guild_addrs`.
const HELLO_FAILURE_COOLDOWN: Duration = Duration::from_secs(60);
/// An event the store keeps rejecting while syncing is skipped only after this
/// many attempts. A transient failure (disk, ordering) must not silently lose
/// an event that a later attempt would accept.
const SYNC_REJECT_MAX_ATTEMPTS: u32 = 3;
/// Private Kademlia namespace: ovvc nodes never join the public IPFS DHT.
const KAD_PROTOCOL: &str = "/ovvc/kad/1";
const ANNOUNCE_TTL_SECS: u64 = 3600;
const ANNOUNCE_REPUBLISH: Duration = Duration::from_secs(600);
/// The most peers one media frame may be fanned out to. A call is capped well
/// below this, so the limit only bounds the damage a caller that mixed up its
/// roster can do: one frame must never become an unbounded fan-out storm.
pub const MAX_MEDIA_TARGETS: usize = 32;

/// Inbound `Sync`/`Deliver` budget per peer. The burst absorbs a normal join
/// and a quick page walk; the sustained rate stops a peer from turning the
/// receiver into a store-read amplifier. The queue bounds the requests a
/// single peer can hold while the global in-flight cap is full.
const PEER_REQUEST_BURST: f64 = 32.0;
const PEER_REQUEST_REFILL_PER_SEC: f64 = 16.0;
const MAX_INFLIGHT_PER_PEER: u32 = 4;
const MAX_INFLIGHT_GLOBAL: u32 = 16;
const MAX_DEFERRED_REQUESTS: usize = 64;
const MAX_DEFERRED_PER_PEER: usize = 8;
/// A queued request older than the request-response timeout can no longer be
/// answered; the channel will be closed, so drop it rather than hold a slot.
const DEFERRED_REQUEST_MAX_AGE: Duration = Duration::from_secs(30);
/// A libp2p peer id is free, so the per-peer bucket alone lets one host present
/// many identities and drive a multiple of the intended rate. These two
/// buckets sit in front of it: one for the whole process, sized for a 2-50
/// peer guild at the per-peer sustained rate, and one per remote IP for the
/// common case of several identities behind one address.
const PROCESS_REQUEST_BURST: f64 = 512.0;
const PROCESS_REQUEST_REFILL_PER_SEC: f64 = 800.0;
const IP_REQUEST_BURST: f64 = 128.0;
const IP_REQUEST_REFILL_PER_SEC: f64 = 64.0;
/// The most forwarded `Deliver` requests one peer may have in flight. A page
/// imported from a sync is not forwarded per event (see `import_and_announce`),
/// so this only bounds local broadcasts and retries; anything skipped is
/// repaired by the periodic resync.
const MAX_INFLIGHT_DELIVERIES_PER_PEER: usize = 8;
/// Recently served attachments kept in memory for the length of a chunked
/// transfer. Without this every 256 KiB chunk of a 25 MiB attachment re-reads
/// the whole file from the store. A store range API is the follow-up; this
/// cache only removes the per-chunk amplification, it still reads the file once
/// per transfer.
const BLOB_CACHE_ENTRIES: usize = 2;
/// A media frame that fails the guild or author check is dropped silently; this
/// bounds how often the trace explains why for one peer.
const MEDIA_MISMATCH_LOG_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize, Deserialize)]
enum WireRequest {
    Hello {
        guild_id: GuildId,
        listen_addrs: Vec<String>,
        /// The signed invite this connection redeems, when it is a joiner.
        ///
        /// A member reconnecting after its `MemberJoinedV2` is on the roster
        /// sends `None`; the responder admits it from the roster instead.
        admission: Option<AdmissionProof>,
    },
    Sync {
        guild_id: GuildId,
        cursor: SyncCursor,
        limit: u32,
    },
    /// The channel-scoped range: one channel's events after a cursor.
    ///
    /// Unlike `Sync` this is gated on the requester's `VIEW_CHANNEL` bit for
    /// `channel_id`, and the cursor is interpreted inside that channel. A
    /// cursor minted for another channel is refused rather than silently
    /// treated as a guild position.
    ChannelSync {
        guild_id: GuildId,
        channel_id: ChannelId,
        cursor: SyncCursor,
        limit: u32,
    },
    Deliver {
        event: SignedEvent,
    },
    /// An ephemeral control message (presence, typing, roster, election).
    ///
    /// Control frames are signed by the author and verified before they are
    /// forwarded, but they are never written to the event log.
    Control {
        frame: ControlFrame,
    },
    /// One chunk of a content-addressed blob. `offset` is the byte position
    /// the chunk starts at; the response carries the total length so a
    /// fetcher knows when it is done.
    Blob {
        hash: AttachmentId,
        offset: u64,
    },
    /// One media frame for a voice or video call.
    ///
    /// This is the interim media path for phase 0, not RTP: a frame rides the
    /// same reliable, ordered request-response stream as control traffic, so
    /// it pays a round trip of latency and a stalled frame stalls the ones
    /// behind it. WebRTC and NAT traversal replace it in a later phase.
    ///
    /// The call id is checked against the channel id before the frame is
    /// delivered. `MediaPacket::author` is not signed at this layer: the
    /// daemon checks it against the authenticated libp2p source peer.
    Media {
        channel_id: ChannelId,
        packet: MediaPacket,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
enum WireResponse {
    Hello {
        guild_id: GuildId,
        listen_addrs: Vec<String>,
    },
    Events {
        events: Vec<SignedEvent>,
        more: bool,
        /// The cursor after the last event the responder examined, including
        /// events it filtered out because the requester may not view them.
        ///
        /// `None` means the responder examined nothing, so the caller must use
        /// its own cursor. A requester that only advances on returned events
        /// would otherwise stall on a page that carried no visible content.
        next: Option<SyncCursor>,
    },
    Blob {
        hash: AttachmentId,
        offset: u64,
        total: u64,
        data: Vec<u8>,
    },
    Ack,
    Error {
        message: String,
    },
    /// The request named a guild this node does not serve.
    ///
    /// A typed refusal keeps the caller's quarantine and retry path off the
    /// error text: rewording an `Error` message used to disable it silently.
    GuildMismatch,
    /// A DEFLATE-compressed inner response.
    ///
    /// This is a transport wrapper, not a signed body: the payload is the
    /// postcard encoding of another `WireResponse` (never another `Compressed`),
    /// and the receiver decodes and decompresses it before handling it. Only a
    /// `/ovvc/5` peer that enabled the low-bandwidth profile sends one.
    Compressed {
        algorithm: u8,
        original_len: u32,
        payload: Vec<u8>,
    },
}

#[derive(NetworkBehaviour)]
struct Behaviour {
    mdns: mdns::tokio::Behaviour,
    identify: identify::Behaviour,
    ping: ping::Behaviour,
    relay_client: relay::client::Behaviour,
    dcutr: dcutr::Behaviour,
    kad: kad::Behaviour<MemoryStore>,
    rr: cbor::Behaviour<WireRequest, WireResponse>,
    limits: connection_limits::Behaviour,
}

// The media frame is the largest variant and travels through the node
// channel; boxing it would ripple through every match for no measured win.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone)]
pub enum NodeEvent {
    Listening(Multiaddr),
    ExternalAddr(Multiaddr),
    ExternalAddrRemoved(Multiaddr),
    PeerConnected(PeerId),
    PeerDisconnected(PeerId),
    HolePunch {
        peer: PeerId,
        success: bool,
    },
    Synced(PeerId),
    Event(SignedEvent),
    /// A verified control frame received from a peer.
    Control(ControlFrame),
    /// A media frame received from a peer.
    ///
    /// `from` is the authenticated libp2p peer the frame arrived from. The
    /// packet's author is not verified here: the daemon holds the author to
    /// peer mapping and checks one against the other.
    Media {
        channel_id: ChannelId,
        packet: MediaPacket,
        from: PeerId,
    },
    /// A DHT lookup for the given author has started.
    LookingUp(AuthorId),
    /// The DHT returned a verified announcement for the given author.
    PeerFound {
        author: AuthorId,
        addresses: Vec<Multiaddr>,
    },
    /// A DHT lookup finished without a usable record.
    LookupFailed {
        author: AuthorId,
        reason: String,
    },
    Error(String),
}

// A signed event now carries reply/mention metadata, which makes this variant
// the large one. Boxing it would put an allocation on every broadcast to buy a
// few hundred bytes on a channel that holds a handful of commands; the event is
// moved straight through to the request-response handler instead.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
enum NodeCommand {
    Broadcast(SignedEvent),
    Control(ControlFrame),
    /// Send a control frame to one peer. Used for targeted WebRTC signalling,
    /// which must not fan out to the whole guild.
    ControlTo {
        target: PeerId,
        frame: ControlFrame,
    },
    /// Send one media frame to exactly these peers. Media is lossy and is
    /// never retried; the next frame replaces it.
    Media {
        channel_id: ChannelId,
        packet: MediaPacket,
        targets: Vec<PeerId>,
    },
    AddExternalAddr(Multiaddr),
    Lookup(AuthorId),
    /// Fetch a blob from any connected guild peer and cache it locally.
    FetchBlob {
        hash: AttachmentId,
        reply: oneshot::Sender<std::result::Result<Vec<u8>, String>>,
    },
    Shutdown,
}

pub struct NodeConfig {
    pub identity_seed: [u8; 32],
    pub guild_id: GuildId,
    pub store: SharedStorage,
    pub listen: Vec<Multiaddr>,
    pub dial: Vec<Multiaddr>,
    pub relay: Option<Multiaddr>,
    pub enable_upnp: bool,
    pub enable_natpmp: bool,
    /// STUN endpoints used to classify this machine's NAT when the node starts.
    /// Empty disables classification, so no traffic leaves the machine.
    pub stun_servers: Vec<String>,
    /// The opt-in low-bandwidth transport profile. `None` (the default) keeps
    /// every frame and ephemeral send exactly as before.
    pub low_bandwidth: Option<ovvc_core::LowBandwidthTransport>,
    /// The opt-in store-and-forward text path over a packet-radio link. Off by
    /// default; when disabled this field is never consulted and the ordinary
    /// request-response path is unchanged.
    pub courier: CourierConfig,
}

impl NodeConfig {
    /// A node for `identity` in `guild_id`, with networking off.
    ///
    /// The seed is taken here so callers do not reach for an inner identity
    /// field or derive the transport key themselves. Set the fields they need
    /// before calling [`start`].
    pub fn new(identity: &Identity, guild_id: GuildId, store: SharedStorage) -> Self {
        Self {
            identity_seed: identity.seed(),
            guild_id,
            store,
            listen: Vec::new(),
            dial: Vec::new(),
            relay: None,
            enable_upnp: false,
            enable_natpmp: false,
            stun_servers: Vec::new(),
            low_bandwidth: None,
            courier: CourierConfig::default(),
        }
    }
}

/// A point-in-time view of a running node.
///
/// Frontends that already consume [`NodeEvent`] do not need this, but a
/// caller that only wants "what is this node doing right now" (a status bar,
/// a diagnostics page, the daemon's `ConnectionState` reply) should not have
/// to replay the event stream to find out.
#[derive(Debug, Clone, Default)]
pub struct NodeStatusSnapshot {
    pub listening: Vec<Multiaddr>,
    pub external: Vec<Multiaddr>,
    pub connected: Vec<PeerId>,
    /// Addresses this node has learned for peers, including peers that have
    /// not completed Hello. Sorted best first, matching what
    /// `dial_peer_addrs` would prefer.
    pub dial: Vec<Multiaddr>,
    /// The same addresses, kept apart by peer so a caller can ask what this
    /// node would dial for one peer rather than for all of them.
    pub known: HashMap<PeerId, Vec<Multiaddr>>,
    /// This machine's NAT, once a configured STUN observer set has answered.
    /// `None` means classification was not configured or has not finished.
    pub nat: Option<ovvc_nat::NatProfile>,
}

/// The live state behind a [`NodeHandle`].
///
/// The node loop refreshes it once per event-loop turn, so a reader sees the
/// state as of the last event rather than a partially updated snapshot.
#[derive(Clone, Default)]
pub struct NodeStatus {
    inner: Arc<Mutex<NodeStatusSnapshot>>,
    /// False once the node loop has exited, including by a panic. The daemon
    /// would otherwise keep reporting a guild as connected after its swarm
    /// task is gone, with a listener list frozen at the last turn.
    alive: Arc<AtomicBool>,
}

impl NodeStatus {
    fn lock(&self) -> MutexGuard<'_, NodeStatusSnapshot> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn snapshot(&self) -> NodeStatusSnapshot {
        self.lock().clone()
    }

    /// Record the NAT profile measured for this machine.
    fn set_nat(&self, profile: ovvc_nat::NatProfile) {
        self.lock().nat = Some(profile);
    }

    /// Whether the node loop is still running.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    fn mark_started(&self) {
        self.alive.store(true, Ordering::Release);
    }

    fn observe(&self, swarm: &Swarm<Behaviour>, state: &NodeState) {
        let mut inner = self.lock();
        inner.listening = swarm.listeners().cloned().collect();
        inner.external = swarm.external_addresses().cloned().collect();
        inner.connected = swarm.connected_peers().copied().collect();
        inner.known = state.known_addrs.clone();
        inner.dial.clear();
        for address in state.known_addrs.values().flatten() {
            if !inner.dial.contains(address) {
                inner.dial.push(address.clone());
            }
        }
        // `known_addrs` is a map, so iteration order says nothing about which
        // address is reachable. Rank the flattened view the same way the dial
        // path does, or a caller showing this list would present arbitrary
        // addresses as "best first".
        let external = inner.external.clone();
        inner.dial.sort_by(|left, right| {
            address_score(right, external.contains(right))
                .cmp(&address_score(left, external.contains(left)))
                .then_with(|| left.to_string().cmp(&right.to_string()))
        });
    }
}

/// Clears `NodeStatus::alive` however the node loop leaves, unwind included.
struct AliveGuard(Arc<AtomicBool>);

impl Drop for AliveGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

pub struct NodeHandle {
    pub peer_id: PeerId,
    command_tx: mpsc::UnboundedSender<NodeCommand>,
    status: NodeStatus,
    /// The founder this node is pinned to, if the store was joined through an
    /// invite or already had a guild record. A caller that wants to start the
    /// same guild with a different pin must restart the node rather than reuse
    /// this one.
    expected_founder: Option<AuthorId>,
    /// The store-and-forward courier settings this node was started with. A
    /// caller drives the courier path itself; the node never opens one on the
    /// swarm.
    courier: CourierConfig,
}

impl NodeHandle {
    /// The node's addresses and connections as of its last event-loop turn.
    pub fn status(&self) -> NodeStatusSnapshot {
        self.status.snapshot()
    }

    /// The founder this node refuses a competing `GuildCreated` from, if any.
    pub fn expected_founder(&self) -> Option<AuthorId> {
        self.expected_founder
    }

    /// The addresses a reconnect for this peer would dial. Stored in
    /// insertion order; `dial_peer_addrs` ranks and caps them at dial time.
    pub fn known_addrs(&self, peer: PeerId) -> Vec<Multiaddr> {
        self.status
            .snapshot()
            .known
            .get(&peer)
            .cloned()
            .unwrap_or_default()
    }

    /// Whether the node loop is still running.
    pub fn is_alive(&self) -> bool {
        self.status.is_alive()
    }

    /// The store-and-forward courier configuration this node was started with.
    ///
    /// The node does not drive the courier path itself; this is the setting a
    /// caller uses to decide whether to run a [`crate::courier::CourierBridge`]
    /// over a simulated or real packet radio. The default is disabled.
    pub fn courier_config(&self) -> CourierConfig {
        self.courier
    }

    pub fn broadcast(&self, event: SignedEvent) {
        let _ = self.command_tx.send(NodeCommand::Broadcast(event));
    }

    /// Send an ephemeral control frame to every connected peer in this guild.
    pub fn send_control(&self, frame: ControlFrame) {
        let _ = self.command_tx.send(NodeCommand::Control(frame));
    }

    /// Send an ephemeral control frame to one peer.
    ///
    /// WebRTC SDP and ICE candidates name a single target author, so they must
    /// not travel to every guild member. libp2p will dial the peer if it is
    /// not connected yet.
    pub fn send_control_to(&self, target: PeerId, frame: ControlFrame) {
        let _ = self
            .command_tx
            .send(NodeCommand::ControlTo { target, frame });
    }

    /// Send one media frame to `targets`, which must be the call's members.
    ///
    /// This is the interim phase 0 media path: the frame travels over the
    /// reliable, ordered request-response stream and is not RTP. Targets are
    /// deduplicated and capped at [`MAX_MEDIA_TARGETS`]. A failed send is not
    /// retried and not reported, because the next frame supersedes it.
    pub fn send_media(&self, channel_id: ChannelId, packet: MediaPacket, targets: Vec<PeerId>) {
        let _ = self.command_tx.send(NodeCommand::Media {
            channel_id,
            packet,
            targets,
        });
    }

    /// Look up an author's announced addresses in the DHT and dial them.
    pub fn lookup(&self, author: AuthorId) {
        let _ = self.command_tx.send(NodeCommand::Lookup(author));
    }

    /// Fetch a blob from any connected guild peer, or return the cached copy.
    ///
    /// The receiver resolves with the verified bytes, or a message explaining
    /// why no peer could supply them. Dropping the receiver cancels nothing
    /// mid-chunk beyond the next response being ignored.
    pub fn fetch_blob(
        &self,
        hash: AttachmentId,
    ) -> Option<oneshot::Receiver<std::result::Result<Vec<u8>, String>>> {
        let (reply, receiver) = oneshot::channel();
        self.command_tx
            .send(NodeCommand::FetchBlob { hash, reply })
            .ok()?;
        Some(receiver)
    }

    pub fn shutdown(&self) {
        let _ = self.command_tx.send(NodeCommand::Shutdown);
    }
}

impl Drop for NodeHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Build the swarm shared by `start` and the address tests.
///
/// Kept separate so a test can drive the real Kademlia behaviour instead of a
/// stand-in: `replace_known_addrs` has to leave the proving address in the
/// routing table as well as in `known_addrs`, and only the real behaviour
/// shows what it actually stores (fully-qualified `/p2p/<peer>` addresses).
fn build_swarm(identity_seed: [u8; 32]) -> Result<(Swarm<Behaviour>, PeerId)> {
    let (keypair, peer_id) = crate::transport_identity(identity_seed)?;
    let swarm = SwarmBuilder::with_existing_identity(keypair)
        .with_tokio()
        .with_tcp(
            tcp::Config::default(),
            noise::Config::new,
            yamux::Config::default,
        )?
        // Enable the DNS transport so a founder/user-chosen hostname in an
        // invite can be dialled. Untrusted sources may not supply one:
        // `address_allowed` refuses `/dns*` from peers because a name cannot be
        // class-checked before it resolves.
        .with_dns()?
        .with_relay_client(noise::Config::new, yamux::Config::default)?
        .with_behaviour(move |key, relay_client| {
            let mdns =
                mdns::tokio::Behaviour::new(mdns::Config::default(), key.public().to_peer_id())
                    .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?;
            let identify = identify::Behaviour::new(identify::Config::new(
                crate::IDENTIFY_PROTOCOL.to_string(),
                key.public(),
            ));
            let ping = ping::Behaviour::new(ping::Config::new());
            let dcutr = dcutr::Behaviour::new(key.public().to_peer_id());
            let mut kad_config = kad::Config::new(StreamProtocol::new(KAD_PROTOCOL));
            kad_config.set_query_timeout(Duration::from_secs(60));
            // The default (`OnConnected`) puts every peer we hold a connection
            // to into the routing table, including one that only answered
            // "wrong guild" for this node, and every later DHT query dials it
            // again. A peer enters the table only through `add_routing_address`,
            // which is called after Hello proved the guild.
            kad_config.set_kbucket_inserts(kad::BucketInserts::Manual);
            let mut kad = kad::Behaviour::with_config(
                key.public().to_peer_id(),
                MemoryStore::new(key.public().to_peer_id()),
                kad_config,
            );
            kad.set_mode(Some(kad::Mode::Server));
            let rr = cbor::Behaviour::<WireRequest, WireResponse>::new(
                [(StreamProtocol::new(PROTOCOL), ProtocolSupport::Full)],
                request_response::Config::default().with_request_timeout(Duration::from_secs(30)),
            );
            // libp2p has no default connection limits. Without these, a peer
            // (or a dial loop) can exhaust this process's file descriptors.
            //
            // The per-peer limit has to leave room for every guild node the
            // other daemon serves. All of a daemon's guild nodes share one peer
            // id, so two daemons that share two guilds meet as the same peer id
            // on two ports in each direction. At a limit of two, one wrong-guild
            // node could take both slots: the daemon refused the connection from
            // the node whose guild did match, its Hello never arrived, and the
            // peer looked offline while both ports were up. Sixteen fits eight
            // guilds in both directions and still caps a dial loop.
            let limits = connection_limits::Behaviour::new(
                ConnectionLimits::default()
                    .with_max_pending_outgoing(Some(8))
                    .with_max_pending_incoming(Some(16))
                    .with_max_established_incoming(Some(64))
                    .with_max_established_outgoing(Some(64))
                    .with_max_established(Some(128))
                    .with_max_established_per_peer(Some(16)),
            );
            Ok(Behaviour {
                mdns,
                identify,
                ping,
                relay_client,
                dcutr,
                kad,
                rr,
                limits,
            })
        })?
        .with_swarm_config(|cfg| cfg.with_idle_connection_timeout(Duration::from_secs(120)))
        .build();
    Ok((swarm, peer_id))
}

pub async fn start(
    config: NodeConfig,
    event_tx: mpsc::UnboundedSender<NodeEvent>,
) -> Result<NodeHandle> {
    start_with_expected_founder(config, None, event_tx).await
}

/// Start a node with a founder pinned by the invite that admitted this store.
///
/// A fresh joining store passes the invite's founder here; the node refuses a
/// `GuildCreated` authored by anyone else. Existing guilds and ordinary
/// reconnects pass `None` through [`start`].
pub async fn start_with_expected_founder(
    config: NodeConfig,
    expected_founder: Option<AuthorId>,
    event_tx: mpsc::UnboundedSender<NodeEvent>,
) -> Result<NodeHandle> {
    start_with_expected_founder_and_admission(config, expected_founder, None, event_tx).await
}

/// Start a node that presents an admission proof in its first `Hello`.
///
/// This is the join path: `Client::join_guild` created the local store from an
/// invite, so the node has to prove that invite before the responder serves
/// history. A member reconnecting after its `MemberJoinedV2` was applied uses
/// [`start_with_expected_founder`] without a proof and is admitted from the
/// roster.
pub async fn start_with_expected_founder_and_admission(
    config: NodeConfig,
    expected_founder: Option<AuthorId>,
    admission: Option<AdmissionProof>,
    event_tx: mpsc::UnboundedSender<NodeEvent>,
) -> Result<NodeHandle> {
    // The author identity and the transport identity are derived from the same
    // ed25519 seed, which is what lets a peer id pin an author id.
    let author = Identity::from_seed(config.identity_seed);
    let (mut swarm, peer_id) = build_swarm(config.identity_seed)?;
    trace_net!(
        "node up as {peer_id}: listen {:?}, dial {:?}",
        config.listen,
        config.dial
    );
    trace_net!(
        "[{}] guild {} online, peer {peer_id}, founder pin {expected_founder:?}",
        config.guild_id.short(),
        config.guild_id
    );

    if config.listen.is_empty() {
        swarm.listen_on("/ip4/0.0.0.0/tcp/0".parse()?)?;
    } else {
        for address in &config.listen {
            swarm.listen_on(address.clone())?;
        }
    }

    // A configured relay is user/founder-authorised, so it may be any address
    // class, including loopback for a same-host test relay.
    if let Some(relay) = &config.relay {
        let circuit = relay.clone().with(Protocol::P2pCircuit);
        if let Err(error) = swarm.listen_on(circuit) {
            let _ = event_tx.send(NodeEvent::Error(format!(
                "failed to reserve relay circuit at {relay}: {error}"
            )));
        }
    }

    // Group the configured addresses by peer and dial each peer once with all
    // of its addresses. Dialing them one at a time satisfies libp2p's
    // `DisconnectedAndNotDialing` condition on the first address and silently
    // skips every other address in the invite.
    // `config.dial` is invite-derived and user/founder-authorised, so it may be
    // any address class, including loopback. No class policy is applied here:
    // the entries are grouped by peer and dialled exactly as configured.
    let mut initial: HashMap<PeerId, Vec<Multiaddr>> = HashMap::new();
    for address in &config.dial {
        // The address is not handed to Kademlia yet. A configured peer is only
        // known to be in this guild after Hello, and an unverified entry in the
        // routing table is what makes a refused peer become a dial loop.
        match peer_of(address) {
            Some(peer) => initial.entry(peer).or_default().push(address.clone()),
            None => {
                if let Err(error) = swarm.dial(address.clone()) {
                    let _ = event_tx.send(NodeEvent::Error(format!(
                        "failed to dial {address}: {error}"
                    )));
                }
            }
        }
    }

    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let guild_id = config.guild_id;
    let store = config.store;
    let enable_upnp = config.enable_upnp;
    let enable_natpmp = config.enable_natpmp;
    let status = NodeStatus::default();
    status.mark_started();
    // Classification makes no sense with fewer than two observers, and it must
    // never delay the node. Run it beside the swarm and publish when it lands.
    if !config.stun_servers.is_empty() {
        tokio::spawn(discover_nat(config.stun_servers.clone(), status.clone()));
    }
    let alive = Arc::clone(&status.alive);
    tokio::spawn(run(
        AliveGuard(alive),
        swarm,
        guild_id,
        store,
        author,
        command_rx,
        command_tx.clone(),
        event_tx,
        initial,
        HashSet::new(),
        enable_upnp,
        enable_natpmp,
        status.clone(),
        expected_founder,
        admission,
        config.low_bandwidth,
    ));

    Ok(NodeHandle {
        peer_id,
        command_tx,
        status,
        expected_founder,
        courier: config.courier,
    })
}

#[allow(clippy::too_many_arguments)]
async fn run(
    _alive: AliveGuard,
    mut swarm: Swarm<Behaviour>,
    guild_id: GuildId,
    store: SharedStorage,
    author: Identity,
    mut command_rx: mpsc::UnboundedReceiver<NodeCommand>,
    command_tx: mpsc::UnboundedSender<NodeCommand>,
    event_tx: mpsc::UnboundedSender<NodeEvent>,
    initial: HashMap<PeerId, Vec<Multiaddr>>,
    mut listen_addrs: HashSet<Multiaddr>,
    enable_upnp: bool,
    enable_natpmp: bool,
    status: NodeStatus,
    expected_founder: Option<AuthorId>,
    admission: Option<AdmissionProof>,
    low_bandwidth: Option<LowBandwidthTransport>,
) {
    let local_peer = *swarm.local_peer_id();
    let mut state = NodeState {
        tag: guild_id.short(),
        local_author: Some(author.author_id()),
        expected_founder,
        admission_proof: admission,
        allow_local_addresses: allow_local_addresses_from_env(),
        low_bandwidth,
        ephemeral: EphemeralCoalescing::new(low_bandwidth.map_or(0, |profile| profile.coalesce_ms)),
        ..NodeState::default()
    };
    for (peer, addresses) in initial {
        state.wanted.insert(peer);
        state.invite_peers.insert(peer);
        if let Some(error) = dial_peer_addrs(&mut swarm, &mut state, peer, addresses, false, true) {
            let _ = event_tx.send(NodeEvent::Error(error));
        }
    }
    let mut mapped_ports = HashSet::new();
    // Dropped when `run` exits. A mapping worker watches it so a shutdown does
    // not leave one task (holding channel senders open) per listen port, and
    // dropping the mapping releases it at the router.
    let (_mapping_shutdown, mapping_shutdown_rx) = tokio::sync::watch::channel(());
    let mut publish_interval = tokio::time::interval(ANNOUNCE_REPUBLISH);
    publish_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut maintenance_interval = tokio::time::interval(MAINTENANCE_INTERVAL);
    maintenance_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_resync = Instant::now();
    let mut last_bootstrap = Instant::now();

    loop {
        status.observe(&swarm, &state);
        tokio::select! {
            command = command_rx.recv() => {
                match command {
                    Some(NodeCommand::Broadcast(event)) => {
                        let key = if state.low_bandwidth.is_some() {
                            event_coalesce_key(&event)
                        } else {
                            None
                        };
                        match key {
                            Some((author, channel)) => {
                                let now = now_ms();
                                if let CoalesceAction::Send(event) =
                                    state.ephemeral.event(author, channel).offer(now, event)
                                {
                                    forward_event(
                                        &mut swarm, &mut state, &store, guild_id, &event, None,
                                    );
                                }
                            }
                            None => {
                                forward_event(
                                    &mut swarm, &mut state, &store, guild_id, &event, None,
                                );
                            }
                        }
                    }
                    Some(NodeCommand::Control(frame)) => {
                        let key = if state.low_bandwidth.is_some() {
                            control_coalesce_key(&frame)
                        } else {
                            None
                        };
                        match key {
                            Some((author, tag, channel)) => {
                                let now = now_ms();
                                if let CoalesceAction::Send(frame) =
                                    state.ephemeral.control(author, tag, channel).offer(now, frame)
                                {
                                    forward_control(&mut swarm, &state, guild_id, &frame, None);
                                }
                            }
                            None => {
                                forward_control(&mut swarm, &state, guild_id, &frame, None);
                            }
                        }
                    }
                    Some(NodeCommand::ControlTo { target, frame }) => {
                        send_control_to(&mut swarm, target, frame);
                    }
                    Some(NodeCommand::Media {
                        channel_id,
                        packet,
                        targets,
                    }) => {
                        send_media(&mut swarm, channel_id, packet, targets);
                    }
                    Some(NodeCommand::AddExternalAddr(address)) => {
                        swarm.add_external_address(address.clone());
                        let _ = event_tx.send(NodeEvent::ExternalAddr(address));
                        publish_announcement(&mut swarm, &author, &listen_addrs, &state);
                    }
                    Some(NodeCommand::Lookup(author_id)) => {
                        let id = swarm
                            .behaviour_mut()
                            .kad
                            .get_record(record_key_for_author(author_id));
                        state.lookups.insert(id, author_id);
                        let _ = event_tx.send(NodeEvent::LookingUp(author_id));
                    }
                    Some(NodeCommand::FetchBlob { hash, reply }) => {
                        start_blob_fetch(&mut swarm, &mut state, &store, hash, reply);
                    }
                    Some(NodeCommand::Shutdown) | None => break,
                }
            }
            _ = publish_interval.tick() => {
                publish_announcement(&mut swarm, &author, &listen_addrs, &state);
            }
            _ = maintenance_interval.tick() => {
                let now = Instant::now();
                run_maintenance(
                    &mut swarm,
                    &mut state,
                    guild_id,
                    &listen_addrs,
                    now,
                );
                if now.duration_since(last_resync) >= SYNC_RESYNC_INTERVAL {
                    last_resync = now;
                    resync_all(&mut swarm, &mut state, guild_id);
                }
                if now.duration_since(last_bootstrap) >= KAD_BOOTSTRAP_INTERVAL {
                    last_bootstrap = now;
                    // The DHT only learns about peers that joined after the
                    // first bootstrap, so refresh it periodically rather than
                    // on every connection.
                    let _ = swarm.behaviour_mut().kad.bootstrap();
                }
                // Token buckets refill over time, so a queue that was blocked
                // by a burst gets another chance even when the peer sends
                // nothing new.
                drain_deferred_requests(
                    &mut swarm,
                    &store,
                    &event_tx,
                    guild_id,
                    &listen_addrs,
                    &mut state,
                );
                flush_coalesced(&mut swarm, &mut state, &store, guild_id);
                // A Hello that proved a guild peer asks for one announcement,
                // because the connection event that used to trigger it can no
                // longer do so while the peer is unverified. The flag is only
                // cleared when a publish was actually issued: if the last
                // verified peer left before this tick, the request survives to
                // the next Hello instead of being dropped.
                if state.announce_pending
                    && publish_announcement(&mut swarm, &author, &listen_addrs, &state)
                {
                    state.announce_pending = false;
                }
            }
            event = swarm.select_next_some() => {
                match event {
                    SwarmEvent::NewListenAddr { address, .. } => {
                        listen_addrs.insert(address.clone());
                        if (enable_upnp || enable_natpmp)
                            && let Some(port) = tcp_port(&address)
                            && mapped_ports.insert(port)
                        {
                            tokio::spawn(mapping_worker(
                                mapping_protocols(enable_upnp, enable_natpmp),
                                port,
                                command_tx.clone(),
                                event_tx.clone(),
                                mapping_shutdown_rx.clone(),
                            ));
                        }
                        let _ = event_tx.send(NodeEvent::Listening(address));
                        publish_announcement(&mut swarm, &author, &listen_addrs, &state);
                    }
                    SwarmEvent::ConnectionEstablished {
                        peer_id,
                        connection_id,
                        endpoint,
                        num_established,
                        ..
                    } => {
                        if peer_id == local_peer {
                            continue;
                        }
                        trace_net!(
                            "[{}] connection established with {peer_id} (dialer {}, {} established)",
                            state.tag,
                            endpoint.is_dialer(),
                            num_established.get()
                        );
                        // Remembered before the redundant-connection early
                        // return below, because a refusal on any connection has
                        // to be traced back to its address.
                        state
                            .connection_addrs
                            .insert(connection_id, endpoint.get_remote_address().clone());
                        // Track which side dialled each connection. A Hello
                        // can only be sent safely while every connection to
                        // the peer is outbound; see
                        // `hello_connection_is_safe`.
                        state
                            .connections
                            .entry(peer_id)
                            .or_default()
                            .insert(connection_id, endpoint.is_dialer());
                        // Kademlia only learns the addresses of peers that
                        // proved this guild. An unverified peer in the routing
                        // table is a dial loop: every announcement query dials
                        // it, the connection is refused and closed, and the
                        // next query dials it again. Only an outbound
                        // connection's remote address is a listening address;
                        // on an inbound connection it is the peer's ephemeral
                        // source port, which cannot be dialled.
                        if endpoint.is_dialer()
                            && state.peer_guilds.get(&peer_id) == Some(&guild_id)
                        {
                            add_routing_address(
                                &mut swarm,
                                &state.tag,
                                peer_id,
                                endpoint.get_remote_address(),
                            );
                        }
                        // Per-peer work is done once, not once per redundant
                        // connection. libp2p allows several per peer.
                        if num_established.get() > 1 {
                            // A second connection can still be the one that
                            // proves the peer's guild: the first may have
                            // never completed Hello (half-open, wrong
                            // protocol, or an upgrade that raced). Only the
                            // dialer may introduce itself, for the same
                            // membership-privacy reason as below. Crucially,
                            // request-response 0.29 cannot choose the
                            // connection for a request: it picks one by
                            // `request_id % connections.len()`. If the peer
                            // has a connection in each direction, the Hello
                            // could therefore leave over the connection the
                            // peer dialled, telling a peer which has not
                            // introduced itself this node's guild and listen
                            // addresses. In that ambiguous case `hello_action`
                            // names one side to close its inbound connections
                            // first, so a Hello is never sent over an
                            // ambiguous set. When every connection is one this
                            // node dialled, any choice is safe.
                            match hello_action(
                                &state,
                                local_peer,
                                peer_id,
                                endpoint.is_dialer(),
                                num_established.get(),
                            ) {
                                HelloAction::Send => send_hello(
                                    &mut swarm,
                                    &mut state,
                                    guild_id,
                                    &listen_addrs,
                                    &peer_id,
                                ),
                                HelloAction::CloseInboundThenSend => {
                                    // Deterministic tie-break for a mutual
                                    // dial where neither side proved the
                                    // guild before both connections were
                                    // established. The larger peer id closes
                                    // its inbound connections, so every
                                    // connection left is outbound and
                                    // request-response cannot leak this
                                    // node's Hello to a peer that has not
                                    // introduced itself. The retry waits for
                                    // the closes to be processed, then sends
                                    // over the remaining outbound connection.
                                    let inbound: Vec<ConnectionId> = state
                                        .connections
                                        .get(&peer_id)
                                        .map(|connections| {
                                            connections.inbound.iter().copied().collect()
                                        })
                                        .unwrap_or_default();
                                    for connection_id in inbound {
                                        let _ = swarm.close_connection(connection_id);
                                    }
                                    state.hello_retry.insert(peer_id, Instant::now());
                                }
                                HelloAction::Wait => {}
                            }
                            continue;
                        }
                        // Reaching a peer cancels a pending redial, but does
                        // not reset the backoff: a peer that completes the
                        // upgrade and immediately drops would otherwise be
                        // redialled every few seconds forever. A successful
                        // Hello (or sync) is the signal that it is healthy.
                        state.reconnect_at.remove(&peer_id);
                        // Announce once a peer exists, so nodes that started
                        // with no reachable neighbours still publish a record.
                        // The announcement is gated on a verified guild peer;
                        // with only refusals connected it would query an empty
                        // routing table and report a failed quorum.
                        publish_announcement(&mut swarm, &author, &listen_addrs, &state);
                        let _ = event_tx.send(NodeEvent::PeerConnected(peer_id));
                        // Only the dialer introduces itself. An inbound peer
                        // has not shown that it knows this guild; sending the
                        // first Hello hands it the guild id and our listen
                        // addresses, which would make guild membership a
                        // bearer token that any network neighbour can learn
                        // simply by connecting. A legitimate inbound peer
                        // dialled us from an invite and therefore already
                        // knows the guild id, so it sends Hello first. This
                        // is the single-connection path, so a dialer here has
                        // only outbound connections and the send is safe; the
                        // guard keeps that invariant explicit.
                        if hello_action(
                            &state,
                            local_peer,
                            peer_id,
                            endpoint.is_dialer(),
                            num_established.get(),
                        ) == HelloAction::Send
                        {
                            send_hello(
                                &mut swarm,
                                &mut state,
                                guild_id,
                                &listen_addrs,
                                &peer_id,
                            );
                        }
                    }
                    SwarmEvent::ConnectionClosed {
                        peer_id,
                        connection_id,
                        num_established,
                        ..
                    } => {
                        state.connection_addrs.remove(&connection_id);
                        state.pending_close.remove(&connection_id);
                        let no_connections_left =
                            if let Some(connections) = state.connections.get_mut(&peer_id) {
                                connections.remove(connection_id);
                                connections.is_empty()
                            } else {
                                false
                            };
                        if no_connections_left {
                            state.connections.remove(&peer_id);
                        }
                        // A guild proof belongs to the connection that carried
                        // the Hello, not to the peer id. A peer can hold
                        // several connections and only one of them may have
                        // completed Hello, so closing that one must not leave
                        // a connection that never proved the guild looking
                        // proven by association.
                        let proof_remains = match state.proven_connections.get_mut(&peer_id) {
                            Some(proven) => {
                                proven.remove(&connection_id);
                                !proven.is_empty()
                            }
                            None => false,
                        };
                        if !proof_remains {
                            state.proven_connections.remove(&peer_id);
                        }
                        // Admission is peer-wide: the peer already proved this
                        // identity for this guild on some connection. It is
                        // cleared when the last connection closes.
                        if peer_id == local_peer {
                            continue;
                        }
                        if num_established > 0 {
                            // Other connections remain. If none of them has
                            // proved this guild, the peer is unproven again:
                            // drop the guild and the sync state that was
                            // inherited from the closed connection. A proven
                            // connection that is still open keeps the peer
                            // proven.
                            if !proof_remains && state.peer_guilds.remove(&peer_id).is_some() {
                                state.synced.remove(&peer_id);
                                state.sync_heads.remove(&peer_id);
                                // Make sure another Hello is attempted. If
                                // every remaining connection is one this node
                                // dialled, any connection request-response
                                // picks is safe, so introduce ourselves now.
                                // Otherwise an inbound connection remains and
                                // this node must not send first; queue a retry
                                // that fires if the connection set becomes
                                // unambiguous, while the peer's own Hello over
                                // the connection it dialled is the proof.
                                if !hello_in_flight(&state, &peer_id) {
                                    if hello_connection_is_safe(&state, &peer_id) {
                                        send_hello(
                                            &mut swarm,
                                            &mut state,
                                            guild_id,
                                            &listen_addrs,
                                            &peer_id,
                                        );
                                    } else {
                                        state.hello_retry.insert(peer_id, Instant::now());
                                    }
                                }
                            }
                            continue;
                        }
                        trace_net!("[{}] connection closed with {peer_id}", state.tag);
                        // The peer has no connections left, so any tracking
                        // entry still present is stale.
                        state.connections.remove(&peer_id);
                        state.proven_connections.remove(&peer_id);
                        state.admitted_peers.remove(&peer_id);
                        state.admission_announced.remove(&peer_id);
                        state.peer_guilds.remove(&peer_id);
                        state.synced.remove(&peer_id);
                        state.sync_retry.remove(&peer_id);
                        state.sync_attempts.remove(&peer_id);
                        state.hello_retry.remove(&peer_id);
                        state.sync_heads.remove(&peer_id);
                        state.pending_sync.retain(|_, pending| pending.peer != peer_id);
                        state.hello_in_flight.retain(|_, hello_peer| *hello_peer != peer_id);
                        state.requests.forget_peer(peer_id);
                        end_blob_transfer(&mut state, peer_id);
                        state.media_mismatch_logged.remove(&peer_id);
                        // Known addresses are deliberately kept: they are what
                        // the automatic redial uses.
                        if state.wanted.contains(&peer_id) {
                            state
                                .reconnect_at
                                .insert(peer_id, Instant::now() + RECONNECT_MIN);
                        }
                        let _ = event_tx.send(NodeEvent::PeerDisconnected(peer_id));
                    }
                    SwarmEvent::Dialing {
                        peer_id,
                        connection_id,
                    } => {
                        // Every dial passes through the swarm, including the
                        // ones a behaviour issues on its own (Kademlia dials a
                        // peer from its routing table). A "swarm dialing" line
                        // with no matching "dialling" line above it is one of
                        // those, which is otherwise invisible.
                        trace_net!(
                            "[{}] swarm dialing {peer_id:?} conn {connection_id}",
                            state.tag
                        );
                    }
                    SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
                        trace_net!(
                            "[{}] outgoing connection error to {peer_id:?}: {error}",
                            state.tag
                        );
                        // A wanted peer that cannot be reached is retried
                        // automatically. The first failure is reported (a typo
                        // in an invite should not be silent); later ones are
                        // not, or an offline friend turns the screen red once
                        // a minute.
                        let first_attempt = peer_id
                            .map(|peer| state.wanted.contains(&peer) && state.reconnect_attempts.get(&peer).copied().unwrap_or(0) == 0)
                            .unwrap_or(true);
                        if let Some(peer) = peer_id
                            && state.wanted.contains(&peer)
                        {
                            state
                                .reconnect_at
                                .entry(peer)
                                .or_insert(Instant::now() + RECONNECT_MIN);
                        }
                        // Racing dials and policy-aborted dials are normal in a
                        // swarm with several connection sources. Reporting them
                        // turns a healthy network into a stream of red text.
                        if first_attempt && !benign_dial_error(&error) {
                            let suffix = peer_id
                                .map(|peer| format!(" to {peer}"))
                                .unwrap_or_default();
                            let _ = event_tx.send(NodeEvent::Error(format!(
                                "outgoing connection error{suffix}: {error}"
                            )));
                        }
                    }
                    SwarmEvent::IncomingConnectionError { .. } => {
                        // A peer that vanishes mid-handshake is not actionable;
                        // the next dial or mDNS announcement retries it.
                    }
                    SwarmEvent::Behaviour(BehaviourEvent::Mdns(mdns::Event::Discovered(peers))) => {
                        for (peer, address) in peers {
                            if peer == local_peer {
                                continue;
                            }
                            trace_net!("[{}] mdns discovered {peer} at {address}", state.tag);
                            // mDNS only proves the peer is on this link; it
                            // becomes a wanted guild peer once Hello agrees on
                            // the guild.
                            let _ = dial_peer_addrs(&mut swarm, &mut state, peer, [address], false, false);
                        }
                    }
                    SwarmEvent::Behaviour(BehaviourEvent::Identify(
                        identify::Event::Received { peer_id, info, .. },
                    )) => {
                        if peer_id != local_peer {
                            // Identify is received over an established
                            // connection. The addresses are recorded for the
                            // routing table, but no new connection is opened:
                            // dialing here (once per connection) is what made
                            // the connection count grow exponentially.
                            let _ = dial_peer_addrs(
                                &mut swarm,
                                &mut state,
                                peer_id,
                                info.listen_addrs,
                                false,
                                false,
                            );
                        }
                    }
                    SwarmEvent::Behaviour(BehaviourEvent::Dcutr(event)) => {
                        let success = event.result.is_ok();
                        let _ = event_tx.send(NodeEvent::HolePunch {
                            peer: event.remote_peer_id,
                            success,
                        });
                    }
                    SwarmEvent::Behaviour(BehaviourEvent::Kad(event)) => {
                        handle_kad_event(&mut swarm, &event_tx, &mut state, event);
                    }
                    SwarmEvent::Behaviour(BehaviourEvent::Ping(_)) => {}
                    SwarmEvent::Behaviour(BehaviourEvent::Rr(event)) => {
                        handle_request_response(
                            &mut swarm,
                            &store,
                            &event_tx,
                            guild_id,
                            &listen_addrs,
                            &mut state,
                            event,
                        );
                        drain_deferred_requests(
                            &mut swarm,
                            &store,
                            &event_tx,
                            guild_id,
                            &listen_addrs,
                            &mut state,
                        );
                    }
                    _ => {}
                }
            }
        }
    }
}

/// One sync walk in flight.
struct PendingSync {
    peer: PeerId,
    cursor: SyncCursor,
    page: u32,
}

/// A sync walk that failed and is waiting to be retried.
struct SyncRetry {
    at: Instant,
    cursor: SyncCursor,
    page: u32,
}

/// The live connections to one peer, split by who dialled.
///
/// Only outbound connections are safe to send an unsolicited Hello over.
/// request-response 0.29 chooses a connection by request id, not by
/// direction, so when both sets are non-empty a Hello could leave over the
/// connection the peer opened. See `hello_connection_is_safe`.
#[derive(Default)]
struct PeerConnections {
    inbound: HashSet<ConnectionId>,
    outbound: HashSet<ConnectionId>,
}

impl PeerConnections {
    fn insert(&mut self, connection_id: ConnectionId, dialer: bool) {
        if dialer {
            self.outbound.insert(connection_id);
        } else {
            self.inbound.insert(connection_id);
        }
    }

    fn remove(&mut self, connection_id: ConnectionId) {
        self.inbound.remove(&connection_id);
        self.outbound.remove(&connection_id);
    }

    fn is_empty(&self) -> bool {
        self.inbound.is_empty() && self.outbound.is_empty()
    }
}

/// A token bucket used by the process-wide and per-IP admission checks.
struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
    burst: f64,
    refill_per_sec: f64,
}

impl TokenBucket {
    fn new(now: Instant, burst: f64, refill_per_sec: f64) -> Self {
        Self {
            tokens: burst,
            last_refill: now,
            burst,
            refill_per_sec,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.burst);
        self.last_refill = now;
    }

    fn has_token(&self) -> bool {
        self.tokens >= 1.0
    }

    fn take(&mut self) {
        self.tokens -= 1.0;
    }
}

/// A token bucket and in-flight count for one peer's inbound `Sync`/`Deliver`
/// requests.
struct PeerBudget {
    tokens: f64,
    last_refill: Instant,
    in_flight: u32,
}

impl PeerBudget {
    fn new(now: Instant) -> Self {
        Self {
            tokens: PEER_REQUEST_BURST,
            last_refill: now,
            in_flight: 0,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.tokens = (self.tokens + elapsed * PEER_REQUEST_REFILL_PER_SEC).min(PEER_REQUEST_BURST);
        self.last_refill = now;
    }
}

/// One inbound request held while the global in-flight budget is full.
struct DeferredRequest {
    peer: PeerId,
    /// Remote IP of the connection that carried the request, so a queued
    /// request is charged to the same per-IP bucket it would have hit on
    /// arrival.
    remote_ip: Option<IpAddr>,
    connection_id: ConnectionId,
    request_id: InboundRequestId,
    channel: ResponseChannel<WireResponse>,
    request: WireRequest,
    queued_at: Instant,
}

/// Per-peer, per-IP and process-wide admission and one global queue.
///
/// Store reads are the expensive operation a stranger can force with a guild
/// id, so `Sync`, `Deliver`, `Blob` and `Media` pass through a token bucket per
/// peer and a capped number of requests in flight. A per-IP and a process-wide
/// bucket sit in front of it because peer ids are free. The queue is global and
/// bounded: a peer that arrives while the budget is full waits there instead of
/// forcing another store read, and a peer that cannot get a slot at all is told
/// to retry rather than silently dropped.
struct RequestGovernor {
    peers: HashMap<PeerId, PeerBudget>,
    inflight: HashMap<InboundRequestId, PeerId>,
    deferred: VecDeque<DeferredRequest>,
    /// Whole-process admission. A host can mint peer ids freely, so the
    /// per-peer bucket alone cannot bound the aggregate read load.
    global: TokenBucket,
    /// Admission per remote IP. Several peer ids behind one address share it.
    ips: HashMap<IpAddr, TokenBucket>,
}

impl Default for RequestGovernor {
    fn default() -> Self {
        let now = Instant::now();
        Self {
            peers: HashMap::new(),
            inflight: HashMap::new(),
            deferred: VecDeque::new(),
            global: TokenBucket::new(now, PROCESS_REQUEST_BURST, PROCESS_REQUEST_REFILL_PER_SEC),
            ips: HashMap::new(),
        }
    }
}

impl RequestGovernor {
    fn in_flight_global(&self) -> usize {
        self.inflight.len()
    }

    /// Admit one request, charging the per-peer, per-IP and process-wide
    /// buckets and recording the in-flight slot. Returns false when the
    /// request must wait.
    ///
    /// Every bucket is checked before any of them is charged, so a refusal by
    /// a later bucket does not silently spend a token from an earlier one.
    fn try_begin(
        &mut self,
        peer: PeerId,
        remote_ip: Option<IpAddr>,
        request_id: InboundRequestId,
        now: Instant,
    ) -> bool {
        // Request ids are unique per behaviour. A duplicate would mean the
        // caller admitted the same request twice; the old code returned `true`
        // without charging, which would bypass the limiter if the id source
        // ever changed.
        debug_assert!(!self.inflight.contains_key(&request_id));
        if self.in_flight_global() >= MAX_INFLIGHT_GLOBAL as usize {
            return false;
        }
        let budget = self
            .peers
            .entry(peer)
            .or_insert_with(|| PeerBudget::new(now));
        budget.refill(now);
        if budget.in_flight >= MAX_INFLIGHT_PER_PEER || budget.tokens < 1.0 {
            return false;
        }
        self.global.refill(now);
        if !self.global.has_token() {
            return false;
        }
        if let Some(ip) = remote_ip {
            let bucket = self.ips.entry(ip).or_insert_with(|| {
                TokenBucket::new(now, IP_REQUEST_BURST, IP_REQUEST_REFILL_PER_SEC)
            });
            bucket.refill(now);
            if !bucket.has_token() {
                return false;
            }
        }
        budget.tokens -= 1.0;
        budget.in_flight = budget.in_flight.saturating_add(1);
        self.global.take();
        if let Some(ip) = remote_ip
            && let Some(bucket) = self.ips.get_mut(&ip)
        {
            bucket.take();
        }
        self.inflight.insert(request_id, peer);
        true
    }

    /// Release an in-flight slot. Safe to call for a request that was never
    /// admitted (an immediate send failure), because the map lookup is a no-op.
    fn finish(&mut self, request_id: InboundRequestId) {
        if let Some(peer) = self.inflight.remove(&request_id)
            && let Some(budget) = self.peers.get_mut(&peer)
        {
            budget.in_flight = budget.in_flight.saturating_sub(1);
        }
    }

    /// Queue one request, unless the queue or this peer's share of it is full.
    /// On refusal the entry is handed back so the caller can answer it.
    fn defer(
        &mut self,
        deferred: DeferredRequest,
    ) -> std::result::Result<(), Box<DeferredRequest>> {
        if self.deferred.len() >= MAX_DEFERRED_REQUESTS {
            return Err(Box::new(deferred));
        }
        let peer_queued = self
            .deferred
            .iter()
            .filter(|entry| entry.peer == deferred.peer)
            .count();
        if peer_queued >= MAX_DEFERRED_PER_PEER {
            return Err(Box::new(deferred));
        }
        self.deferred.push_back(deferred);
        Ok(())
    }

    /// Drop every trace of a peer that disconnected. Its queued responses can
    /// no longer be delivered, and keeping its bucket would let a
    /// reconnecting peer inherit stale counters.
    fn forget_peer(&mut self, peer: PeerId) {
        self.peers.remove(&peer);
        self.inflight.retain(|_, queued_peer| *queued_peer != peer);
        self.deferred.retain(|entry| entry.peer != peer);
    }
}

/// Ephemeral sends held back by the low-bandwidth coalescer.
///
/// The key is what makes two sends redundant: one per author and channel for a
/// read marker, one per author, kind and channel for typing/presence.
#[derive(Debug, Default)]
struct EphemeralCoalescing {
    interval_ms: u64,
    events: HashMap<(AuthorId, Option<ChannelId>), Coalescer<SignedEvent>>,
    controls: HashMap<(AuthorId, u8, Option<ChannelId>), Coalescer<ControlFrame>>,
}

impl EphemeralCoalescing {
    fn new(interval_ms: u64) -> Self {
        Self {
            interval_ms,
            ..Self::default()
        }
    }

    fn event(
        &mut self,
        author: AuthorId,
        channel: Option<ChannelId>,
    ) -> &mut Coalescer<SignedEvent> {
        let interval = self.interval_ms;
        self.events
            .entry((author, channel))
            .or_insert_with(|| Coalescer::new(interval))
    }

    fn control(
        &mut self,
        author: AuthorId,
        tag: u8,
        channel: Option<ChannelId>,
    ) -> &mut Coalescer<ControlFrame> {
        let interval = self.interval_ms;
        self.controls
            .entry((author, tag, channel))
            .or_insert_with(|| Coalescer::new(interval))
    }
}

/// The coalescing key for a durable event, if it is ephemeral enough to hold.
fn event_coalesce_key(event: &SignedEvent) -> Option<(AuthorId, Option<ChannelId>)> {
    match event.body.kind {
        EventKind::ReadUpTo { .. } => Some((event.body.author, event.body.channel_id)),
        _ => None,
    }
}

/// The coalescing key for a control frame, if it is typing or presence.
///
/// Voice signalling, keys, roster snapshots and call state keep their own
/// cadence and are never held: delaying them would change call correctness,
/// not just the byte count.
fn control_coalesce_key(frame: &ControlFrame) -> Option<(AuthorId, u8, Option<ChannelId>)> {
    match &frame.kind {
        ControlKind::Typing { channel_id, .. } => Some((frame.from, 1, Some(*channel_id))),
        ControlKind::Presence { .. } => Some((frame.from, 2, None)),
        _ => None,
    }
}

/// Per-node transport state.
///
/// Most of this is scoped to the current connection set: a disconnect drops
/// the peer's proof of guild membership and its sync progress. Some entries
/// deliberately outlive a disconnect: `known_addrs` is what the automatic
/// redial uses, `hello_attempts` and `reconnect_attempts` keep a flapping
/// peer's backoff, and `wrong_guild_addrs` keeps a port that refused this
/// guild out of the dial candidates. A failed sync keeps its cursor so the
/// retry resumes rather than restarts.
#[derive(Default)]
struct NodeState {
    /// Short guild id, prefixed to every trace line. A daemon can serve several
    /// guilds from one process, and without the tag the two nodes' traces are
    /// impossible to tell apart.
    tag: String,
    /// This node's own author id. Used by the inbound `Deliver` gate to refuse
    /// content in a channel the local identity may not view, even when a peer
    /// sends it anyway. `None` only in a state built by a test helper.
    local_author: Option<AuthorId>,
    /// The low-bandwidth transport profile. `None` keeps the old behaviour:
    /// no compression and no coalescing.
    low_bandwidth: Option<LowBandwidthTransport>,
    /// Pending typing/presence/read-marker sends, only used when
    /// `low_bandwidth` is set.
    ephemeral: EphemeralCoalescing,
    hello_in_flight: HashMap<OutboundRequestId, PeerId>,
    pending_sync: HashMap<OutboundRequestId, PendingSync>,
    sync_retry: HashMap<PeerId, SyncRetry>,
    /// Consecutive failed or no-progress syncs with a peer. Backs the retry
    /// delay off so a misbehaving peer costs one request a minute, not one
    /// every two seconds.
    sync_attempts: HashMap<PeerId, u32>,
    hello_retry: HashMap<PeerId, Instant>,
    /// Failed Hello exchanges with a peer, across reconnects. Reset only when a
    /// Hello succeeds, so a peer that connects and immediately drops cannot
    /// keep resetting its backoff.
    hello_attempts: HashMap<PeerId, u32>,
    /// Events seen while syncing that the store rejected, with the number of
    /// attempts so far. A permanently bad event is eventually skipped instead
    /// of blocking the rest of a peer's history.
    sync_rejects: HashMap<EventId, u32>,
    /// Cursor after the last *completed* sync with a peer. Periodic resyncs
    /// start here rather than at zero, so a long-lived guild is not re-sent in
    /// full every few minutes.
    sync_heads: HashMap<PeerId, SyncCursor>,
    peer_guilds: HashMap<PeerId, GuildId>,
    synced: HashSet<PeerId>,
    lookups: HashMap<kad::QueryId, AuthorId>,
    /// Every address we know for a peer, so a dropped connection can be
    /// redialled without waiting for mDNS or a fresh Hello.
    known_addrs: HashMap<PeerId, Vec<Multiaddr>>,
    /// Peers this node should stay connected to: the addresses it was started
    /// with, plus every peer that completed a Hello for this guild.
    wanted: HashSet<PeerId>,
    /// Whether the routing table has been bootstrapped once a peer arrived.
    /// Bootstrapping on every connection turns a rejected peer into a dial
    /// loop: each connection starts a query that dials the peer that just
    /// refused us.
    bootstrapped: bool,
    /// Set when a Hello proves a guild peer, so the announce/put_record query
    /// runs once the event loop is back in control. Publishing is gated on
    /// proven peers, so a connection that is refused must not trigger it.
    /// `put_record` returning `Ok` only means the query was accepted and the
    /// record stored locally; a later `QuorumFailed` does not set this flag
    /// again, so the next attempt is the periodic republish or the next Hello.
    announce_pending: bool,
    reconnect_at: HashMap<PeerId, Instant>,
    reconnect_attempts: HashMap<PeerId, u32>,
    /// Peers that never answered the handshake or do not speak this protocol,
    /// and the time after which they may be dialled again. This is the short
    /// `HELLO_FAILURE_COOLDOWN`, not the guild-mismatch quarantine: a timeout
    /// says nothing about which guild an address serves. A guild mismatch is
    /// *not* recorded here: see `wrong_guild_addrs`.
    rejected: HashMap<PeerId, Instant>,
    /// Addresses of a peer that answered Hello for another guild, with the
    /// time each record expires. A daemon serves every guild it hosts from one
    /// identity, so the same peer id listens on one port per guild; only the
    /// address is wrong, never the whole peer. See `MISMATCH_QUARANTINE`.
    wrong_guild_addrs: HashMap<PeerId, Vec<(Multiaddr, Instant)>>,
    /// Peers with a redial pending after a guild mismatch, with the time of the
    /// next attempt and how many have been made. Bounded by `MISMATCH_RETRIES`
    /// so a peer whose other addresses are also wrong cannot cause a loop.
    mismatch_retry: HashMap<PeerId, (Instant, u32)>,
    /// The last time each (peer, address) was dialled, so discovery events
    /// cannot drive more than one attempt per address per cooldown window. One
    /// daemon can advertise several ports under one peer id, and each port has
    /// to be tried in turn.
    dialled_at: HashMap<(PeerId, Multiaddr), Instant>,
    /// The remote address of each live connection, so a refusal that arrives
    /// with only a connection id can be pinned to the address that caused it.
    connection_addrs: HashMap<ConnectionId, Multiaddr>,
    /// The live connections to each peer, split by who dialled. Used to keep
    /// an unsolicited Hello off an inbound connection; see
    /// `hello_connection_is_safe`.
    connections: HashMap<PeerId, PeerConnections>,
    /// Connections whose Hello proved the peer serves this guild. Kept per
    /// connection rather than per peer: a peer can hold a proven connection
    /// and an unproven one at the same time, and when the proven one closes
    /// the remaining connection must not inherit its guild.
    proven_connections: HashMap<PeerId, HashSet<ConnectionId>>,
    /// Peers a valid Hello admission proof admitted to this guild.
    ///
    /// Admission belongs to the peer's identity, not to the connection that
    /// carried the Hello. Request-response may send a later request over any
    /// established connection to the peer, and two peers that dial each other
    /// at the same time hold one connection in each direction. Keying this by
    /// connection refused a joiner's first `Sync` when it arrived over the
    /// other connection, so `guild join` waited out its whole timeout.
    admitted_peers: HashSet<PeerId>,
    /// The proof this node presents in its outbound Hello, set only for the
    /// join that created its store. A member reconnecting sends none and is
    /// admitted from the roster.
    admission_proof: Option<AdmissionProof>,
    /// Peers this node has sent its admission proof to, by a Hello whose
    /// response came back. A mutual dial can leave the joiner only answering
    /// the founder's Hello instead of sending its own; the response carries no
    /// admission proof, so the joiner introduces itself once it has heard from
    /// the founder. A lost request is not marked, so the retry can resend it.
    admission_announced: HashSet<PeerId>,
    /// Peers taken from the configured dial addresses, which are the invite's
    /// own peer addresses. Only they may receive a follow-up Hello carrying
    /// the admission proof, so a peer that merely names this guild in a Hello
    /// cannot make this node hand it the invite.
    invite_peers: HashSet<PeerId>,
    /// Whether this node has already printed the legacy-membership diagnostic.
    legacy_membership_logged: bool,
    /// Connections that must be closed after the refusal they carry has been
    /// flushed. See `handle_request`'s Hello mismatch path and the
    /// `ResponseSent` arm.
    pending_close: HashSet<ConnectionId>,
    /// In-flight `Deliver` requests, kept with the event so a rejection or a
    /// lost request can be retried instead of silently dropped.
    deliveries: HashMap<OutboundRequestId, (PeerId, SignedEvent, u32)>,
    delivery_retries: VecDeque<PendingDelivery>,
    /// In-flight blob chunk requests. One entry per chunk, carrying the bytes
    /// assembled so far and the channel the caller is waiting on.
    fetch_blobs: HashMap<OutboundRequestId, PendingBlob>,
    /// Ephemeral control frames are deduplicated here before they reach the
    /// daemon, which keeps its own per-session guard for membership rules.
    control_replay: ReplayGuard,
    /// Per-peer `Sync`/`Deliver`/`Blob`/`Media` admission and the shared
    /// deferred queue.
    requests: RequestGovernor,
    /// Recently served attachment bytes, keyed by hash, so a chunked `Blob`
    /// transfer reads the store once instead of once per chunk. An entry is
    /// dropped when no peer is still transferring it.
    blob_cache: VecDeque<(AttachmentId, Arc<Vec<u8>>)>,
    /// The attachment each peer is currently downloading from this node, so
    /// its cache entry can be released when the last chunk has been served.
    /// A new hash also re-runs the one-per-transfer attachment visibility
    /// check.
    blob_transfers: HashMap<PeerId, AttachmentId>,
    /// How many whole-blob reads the store was asked for. Stays at one per
    /// transfer while the cache holds; the trace prints both counters.
    blob_store_reads: u64,
    blob_cache_hits: u64,
    /// The last time a dropped-media diagnostic was traced for a peer.
    media_mismatch_logged: HashMap<PeerId, Instant>,
    /// The founder a fresh store was pinned to by an invite. While set, a
    /// `GuildCreated` from any other author is refused, so a peer that learns
    /// the guild id cannot claim it before the real history arrives.
    expected_founder: Option<AuthorId>,
    /// Whether own-host dial targets are allowed from untrusted sources.
    /// Private and link-local peers are always allowed; own-host targets are
    /// denied unless this is set or the target was explicitly configured.
    /// `OVVC_NET_ALLOW_LOCAL` turns it on for two daemons on one host.
    allow_local_addresses: bool,
}

/// One in-progress blob download.
struct PendingBlob {
    /// The peer the outstanding chunk request went to.
    peer: PeerId,
    /// Peers already asked, in order. A `Blob` response that says "not found"
    /// or a request that times out moves on to the next name here, because a
    /// guild may hold peers that never downloaded the attachment.
    tried: Vec<PeerId>,
    hash: AttachmentId,
    /// Byte offset of the next chunk to request.
    offset: u64,
    /// Total length reported by the first response, once known.
    total: Option<u64>,
    data: Vec<u8>,
    reply: oneshot::Sender<std::result::Result<Vec<u8>, String>>,
}

/// The next connected guild peer that has not been asked for this blob yet.
///
/// Candidates are sorted by peer id so two runs of the same topology ask the
/// same peer first, which keeps a failed fetch reproducible in tests.
fn next_blob_peer(swarm: &Swarm<Behaviour>, state: &NodeState, tried: &[PeerId]) -> Option<PeerId> {
    next_blob_peer_from(
        state
            .peer_guilds
            .keys()
            .copied()
            .filter(|peer| swarm.is_connected(peer)),
        tried,
    )
}

/// Pick the next candidate from an already-filtered peer set.
///
/// Kept free of the swarm so the retry policy can be tested without a network:
/// a peer that returned an unusable chunk is in `tried`, so the next call must
/// move on rather than ask it again.
fn next_blob_peer_from(
    peers: impl IntoIterator<Item = PeerId>,
    tried: &[PeerId],
) -> Option<PeerId> {
    let mut candidates: Vec<PeerId> = peers
        .into_iter()
        .filter(|peer| !tried.contains(peer))
        .collect();
    candidates.sort();
    candidates.into_iter().next()
}

/// The reason a blob response cannot be trusted, if any.
///
/// These are integrity failures: the response does not answer the request, or
/// the bytes cannot belong to the attachment. They say this peer is buggy or
/// hostile, so the fetch moves to another peer instead of failing outright.
fn blob_response_problem(
    pending: &PendingBlob,
    hash: AttachmentId,
    offset: u64,
    total: u64,
    data: &[u8],
) -> Option<String> {
    if hash != pending.hash || offset != pending.offset {
        return Some(format!(
            "blob response for {hash} at {offset} did not match the request"
        ));
    }
    if total > MAX_ATTACHMENT_BYTES {
        return Some(format!(
            "blob is {total} bytes, over the {MAX_ATTACHMENT_BYTES} limit"
        ));
    }
    if let Some(known) = pending.total
        && known != total
    {
        return Some(format!(
            "blob size changed mid-download: {known} then {total}"
        ));
    }
    if data.len() as u64 > BLOB_CHUNK_BYTES as u64
        || pending.data.len() as u64 + data.len() as u64 > total
        || (data.is_empty() && total > 0)
    {
        return Some(format!(
            "blob chunk at {offset} is not usable ({total} byte blob)"
        ));
    }
    None
}

/// Point `pending` at a fresh peer, restarting the download from byte zero.
///
/// Returns the new request id, or `None` when every connected guild peer has
/// been tried, in which case `pending` is left untouched so the caller can fail
/// the fetch with the last error it received.
fn next_blob_request(
    swarm: &mut Swarm<Behaviour>,
    state: &NodeState,
    pending: &mut PendingBlob,
) -> Option<OutboundRequestId> {
    let peer = next_blob_peer(swarm, state, &pending.tried)?;
    pending.tried.push(peer);
    pending.peer = peer;
    pending.offset = 0;
    pending.total = None;
    pending.data.clear();
    let request = WireRequest::Blob {
        hash: pending.hash,
        offset: 0,
    };
    Some(swarm.behaviour_mut().rr.send_request(&peer, request))
}

fn start_blob_fetch(
    swarm: &mut Swarm<Behaviour>,
    state: &mut NodeState,
    store: &SharedStorage,
    hash: AttachmentId,
    reply: oneshot::Sender<std::result::Result<Vec<u8>, String>>,
) {
    match store
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get_blob(hash)
    {
        Ok(Some(bytes)) => {
            let _ = reply.send(Ok(bytes));
            return;
        }
        Ok(None) => {}
        Err(error) => {
            let _ = reply.send(Err(error.to_string()));
            return;
        }
    }
    let Some(peer) = next_blob_peer(swarm, state, &[]) else {
        let _ = reply.send(Err("no connected peer is in this commune".to_string()));
        return;
    };
    let mut pending = PendingBlob {
        peer,
        tried: Vec::new(),
        hash,
        offset: 0,
        total: None,
        data: Vec::new(),
        reply,
    };
    match next_blob_request(swarm, state, &mut pending) {
        Some(request_id) => {
            state.fetch_blobs.insert(request_id, pending);
        }
        None => {
            let _ = pending
                .reply
                .send(Err("no connected peer is in this commune".to_string()));
        }
    }
}

/// A delivery that failed and is waiting to be sent again.
struct PendingDelivery {
    at: Instant,
    peer: PeerId,
    event: SignedEvent,
    attempts: u32,
}

fn send_delivery(
    swarm: &mut Swarm<Behaviour>,
    state: &mut NodeState,
    peer: PeerId,
    event: SignedEvent,
    attempts: u32,
) {
    let request = WireRequest::Deliver {
        event: event.clone(),
    };
    let request_id = swarm.behaviour_mut().rr.send_request(&peer, request);
    state.deliveries.insert(request_id, (peer, event, attempts));
}

/// How many forwarded deliveries this peer currently has outstanding.
fn deliveries_in_flight(state: &NodeState, peer: PeerId) -> usize {
    state
        .deliveries
        .values()
        .filter(|(queued_peer, _, _)| *queued_peer == peer)
        .count()
}

/// The IP address of a remote multiaddr, if it names one directly.
///
/// DNS addresses do not resolve here; a connection's remote address is always
/// an IP, so this is used for the per-IP admission bucket only.
fn remote_ip(address: &Multiaddr) -> Option<IpAddr> {
    for protocol in address.iter() {
        match protocol {
            Protocol::Ip4(ip) => return Some(IpAddr::V4(ip)),
            Protocol::Ip6(ip) => return Some(IpAddr::V6(ip)),
            _ => {}
        }
    }
    None
}

/// Return the cached bytes for `hash` and move the entry to the back (most
/// recently used).
fn take_cached_blob(state: &mut NodeState, hash: AttachmentId) -> Option<Arc<Vec<u8>>> {
    let index = state
        .blob_cache
        .iter()
        .position(|(cached, _)| *cached == hash)?;
    let entry = state.blob_cache.remove(index)?;
    let bytes = Arc::clone(&entry.1);
    state.blob_cache.push_back(entry);
    Some(bytes)
}

/// Cache bytes for `hash`, evicting the least recently used entry that is not
/// part of an active transfer. If every entry is active, the oldest is evicted;
/// that peer re-reads once instead of once per chunk.
fn cache_blob(state: &mut NodeState, hash: AttachmentId, bytes: Arc<Vec<u8>>) {
    if let Some(index) = state
        .blob_cache
        .iter()
        .position(|(cached, _)| *cached == hash)
    {
        state.blob_cache.remove(index);
    }
    while state.blob_cache.len() >= BLOB_CACHE_ENTRIES {
        let victim = state
            .blob_cache
            .iter()
            .position(|(cached, _)| !state.blob_transfers.values().any(|active| active == cached))
            .unwrap_or(0);
        state.blob_cache.remove(victim);
    }
    state.blob_cache.push_back((hash, bytes));
}

/// Mark a peer's attachment transfer as over and release its cache entry if no
/// other peer is still reading it.
fn end_blob_transfer(state: &mut NodeState, peer: PeerId) {
    let Some(hash) = state.blob_transfers.remove(&peer) else {
        return;
    };
    if state.blob_transfers.values().any(|active| *active == hash) {
        return;
    }
    state.blob_cache.retain(|(cached, _)| *cached != hash);
}

/// Trace a dropped media frame at most once per peer per interval.
fn log_media_mismatch(state: &mut NodeState, peer: PeerId) {
    let now = Instant::now();
    if let Some(last) = state.media_mismatch_logged.get(&peer)
        && now.saturating_duration_since(*last) < MEDIA_MISMATCH_LOG_INTERVAL
    {
        return;
    }
    state.media_mismatch_logged.insert(peer, now);
    trace_net!(
        "[{}] dropped media frame from {peer}: not a proven guild author",
        state.tag
    );
}

/// Exponential backoff shared by delivery, sync and reconnect retries.
///
/// Doubles from `base` for each attempt, caps the shift so the multiply cannot
/// overflow, and stops at [`RECONNECT_MAX`].
fn backoff_delay(base: Duration, attempts: u32) -> Duration {
    base.saturating_mul(1u32 << attempts.min(4))
        .min(RECONNECT_MAX)
}

/// Queue a failed delivery for another attempt.
///
/// The first few retries are close together so a transient failure is
/// invisible. After that the event stays in a slow retry lane rather than
/// being dropped: a peer that is connected but not answering must keep getting
/// the event until either it acknowledges, it disconnects (and the reconnect
/// sync recovers the gap), or the bounded queue evicts it. The periodic sync
/// is the final backstop, but it must not be the *first* recovery for a lost
/// broadcast.
fn schedule_delivery_retry(state: &mut NodeState, peer: PeerId, event: SignedEvent, attempts: u32) {
    if attempts >= DELIVERY_SLOW_ATTEMPTS {
        return;
    }
    let delay = if attempts < DELIVERY_MAX_ATTEMPTS {
        backoff_delay(DELIVERY_RETRY_BASE, attempts)
    } else {
        DELIVERY_SLOW_DELAY
    };
    // A peer that never answers must not grow this queue without bound. The
    // oldest entry is the least likely to still matter, and the periodic sync
    // still recovers it, so evicting it is safe.
    if state.delivery_retries.len() >= DELIVERY_QUEUE_CAP {
        state.delivery_retries.pop_front();
    }
    state.delivery_retries.push_back(PendingDelivery {
        at: Instant::now() + delay,
        peer,
        event,
        attempts: attempts + 1,
    });
}

fn hello_in_flight(state: &NodeState, peer: &PeerId) -> bool {
    state.hello_in_flight.values().any(|value| value == peer)
}

/// Queue one Hello retry at the shared handshake pace.
fn schedule_hello_retry(state: &mut NodeState, peer: PeerId, now: Instant) {
    state.hello_retry.insert(peer, now + HELLO_RETRY_DELAY);
}

/// Whether a Hello for `peer` can be sent without it possibly leaving over a
/// connection the peer dialled.
///
/// libp2p-request-response 0.29 picks the connection for a request by
/// `request_id % connections.len()` and has no API for targeting a specific
/// one. A Hello carries this node's guild id and listening addresses, and only
/// the dialer may introduce itself, so if the peer has both an inbound and an
/// outbound connection any send can leak them over the inbound one. With only
/// outbound connections every choice is safe. With only inbound connections
/// this node must not send at all: the peer's own Hello over the connection it
/// dialled is the proof.
fn hello_connection_is_safe(state: &NodeState, peer: &PeerId) -> bool {
    state.connections.get(peer).is_some_and(|connections| {
        !connections.outbound.is_empty() && connections.inbound.is_empty()
    })
}

/// What to do about proving the guild when a connection is established.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelloAction {
    /// Send the first Hello now.
    Send,
    /// Do nothing: the peer's own Hello, another connection event, or a queued
    /// retry will settle the guild.
    Wait,
    /// Both directions are connected and neither side has proved anything.
    /// The larger peer id closes its inbound connections, leaving only the
    /// outbound ones, and queues a retry that fires once those closes are
    /// processed.
    CloseInboundThenSend,
}

/// Decide whether a freshly established connection should carry a Hello.
///
/// This is the whole first-contact policy in one place, because the sequence
/// of `ConnectionEstablished` events is not under this node's control:
///
/// * Only the dialer introduces itself, or any network neighbour could learn
///   the guild id by connecting.
/// * A send is safe only when every tracked connection is outbound; see
///   `hello_connection_is_safe`.
/// * If both directions are connected before either side's Hello is accepted,
///   both nodes would otherwise wait forever. The event that makes the set
///   ambiguous can be the inbound or the outbound one, so the decision cannot
///   depend on which side of the pair this event happens to be. Comparing peer
///   ids gives both nodes the same answer without another round trip: the
///   larger id closes its inbound connections and then sends over the
///   outbound ones, and the smaller id keeps waiting and answers that Hello.
fn hello_action(
    state: &NodeState,
    local_peer: PeerId,
    peer: PeerId,
    dialer: bool,
    num_established: u32,
) -> HelloAction {
    if state.peer_guilds.contains_key(&peer) || hello_in_flight(state, &peer) {
        return HelloAction::Wait;
    }
    let (has_inbound, has_outbound) = state
        .connections
        .get(&peer)
        .map(|connections| {
            (
                !connections.inbound.is_empty(),
                !connections.outbound.is_empty(),
            )
        })
        .unwrap_or((false, false));
    if has_outbound && !has_inbound {
        // Every remaining connection is one this node dialled, so any
        // connection request-response picks is safe.
        return if dialer {
            HelloAction::Send
        } else {
            HelloAction::Wait
        };
    }
    if num_established > 1 && has_inbound && has_outbound && local_peer > peer {
        return HelloAction::CloseInboundThenSend;
    }
    // Only an inbound connection, or this is the smaller half of an ambiguous
    // pair. The peer's Hello over the connection it dialled is the proof.
    HelloAction::Wait
}

fn sync_in_flight(state: &NodeState, peer: &PeerId) -> bool {
    state
        .pending_sync
        .values()
        .any(|pending| pending.peer == *peer)
}

/// Whether `cursor` sorts strictly before `other`.
///
/// Used to accept the responder's `Events::next` only when it moves forward.
/// A `None` event id means "before every event at this Lamport", so a Lamport
/// comparison is enough.
fn cursor_is_before(cursor: &SyncCursor, other: &SyncCursor) -> bool {
    match other.event_id {
        Some(event_id) => cursor.is_before(other.lamport, event_id),
        None => cursor.lamport < other.lamport,
    }
}

fn send_hello(
    swarm: &mut Swarm<Behaviour>,
    state: &mut NodeState,
    guild_id: GuildId,
    listen_addrs: &HashSet<Multiaddr>,
    peer: &PeerId,
) {
    let request = WireRequest::Hello {
        guild_id,
        listen_addrs: hello_addrs(swarm, listen_addrs),
        admission: state.admission_proof.clone(),
    };
    let request_id = swarm.behaviour_mut().rr.send_request(peer, request);
    state.hello_in_flight.insert(request_id, *peer);
    state.hello_retry.remove(peer);
}

fn start_sync(
    swarm: &mut Swarm<Behaviour>,
    state: &mut NodeState,
    guild_id: GuildId,
    peer: &PeerId,
    cursor: SyncCursor,
    page: u32,
) {
    let request = WireRequest::Sync {
        guild_id,
        cursor,
        limit: SYNC_BATCH,
    };
    // A pending retry is superseded by this walk; leaving it queued would start
    // a second walk once the first is still in flight.
    state.sync_retry.remove(peer);
    let request_id = swarm.behaviour_mut().rr.send_request(peer, request);
    state.pending_sync.insert(
        request_id,
        PendingSync {
            peer: *peer,
            cursor,
            page,
        },
    );
}

fn schedule_sync_retry(state: &mut NodeState, peer: PeerId, cursor: SyncCursor, page: u32) {
    let attempts = state.sync_attempts.entry(peer).or_insert(0);
    let delay = backoff_delay(SYNC_RETRY_DELAY, *attempts);
    *attempts = attempts.saturating_add(1);
    state.sync_retry.insert(
        peer,
        SyncRetry {
            at: Instant::now() + delay,
            cursor,
            page,
        },
    );
}

/// Send `event` to every peer in this guild except `source`.
///
/// Excluding the sender both avoids an immediate echo and guarantees that
/// forwarding terminates: a peer that already has the event imports it as a
/// duplicate and does not forward it again.
fn forward_event(
    swarm: &mut Swarm<Behaviour>,
    state: &mut NodeState,
    store: &SharedStorage,
    guild_id: GuildId,
    event: &SignedEvent,
    source: Option<PeerId>,
) {
    let targets: Vec<PeerId> = state
        .peer_guilds
        .iter()
        .filter(|(peer, guild)| **guild == guild_id && Some(**peer) != source)
        .map(|(peer, _)| *peer)
        .collect();
    // Content forwarding is channel-scoped: a peer whose author lacks
    // `VIEW_CHANNEL` on the event's channel must not receive it, even though
    // the peer is a guild member. Structural events (no channel) go to every
    // peer. Visibility is resolved once per distinct author for this event.
    let event_channel = event.body.channel_id;
    let mut visible_authors: HashMap<AuthorId, bool> = HashMap::new();
    for peer in targets {
        if let Some(channel_id) = event_channel {
            let Some(author) = author_for_peer(peer) else {
                continue;
            };
            let visible = *visible_authors.entry(author).or_insert_with(|| {
                store
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .permissions_at(guild_id, author, Some(channel_id))
                    .map(|bits| bits & Permission::VIEW_CHANNEL != 0)
                    .unwrap_or(false)
            });
            if !visible {
                continue;
            }
        }
        // A peer already at its delivery cap must not be given more work. The
        // event is not lost: the receiver's periodic resync starts from its
        // last completed head and picks it up.
        if deliveries_in_flight(state, peer) >= MAX_INFLIGHT_DELIVERIES_PER_PEER {
            trace_net!(
                "[{}] not forwarding {} to {peer}: {} deliveries in flight",
                state.tag,
                event.id().map(|id| id.short()).unwrap_or_default(),
                MAX_INFLIGHT_DELIVERIES_PER_PEER
            );
            continue;
        }
        // Tracked so a rejected or lost delivery is retried instead of
        // silently losing the message until the periodic sweep.
        send_delivery(swarm, state, peer, event.clone(), 0);
    }
}

/// Send every coalesced value whose interval has passed.
///
/// This is the trailing edge of the coalescer: a suppressed read marker or
/// presence update is not lost when no further action follows. The send path
/// still runs through the ordinary forward functions, so visibility and
/// delivery-cap rules apply unchanged.
fn flush_coalesced(
    swarm: &mut Swarm<Behaviour>,
    state: &mut NodeState,
    store: &SharedStorage,
    guild_id: GuildId,
) {
    if state.low_bandwidth.is_none() {
        return;
    }
    let now = now_ms();
    let events: Vec<SignedEvent> = state
        .ephemeral
        .events
        .values_mut()
        .filter_map(|coalescer| coalescer.tick(now))
        .collect();
    for event in events {
        forward_event(swarm, state, store, guild_id, &event, None);
    }
    let controls: Vec<ControlFrame> = state
        .ephemeral
        .controls
        .values_mut()
        .filter_map(|coalescer| coalescer.tick(now))
        .collect();
    for frame in controls {
        forward_control(swarm, state, guild_id, &frame, None);
    }
}

/// Where one control frame should go.
#[derive(Debug, PartialEq, Eq)]
enum ControlRoute {
    /// Deliver only to this peer. A relayed targeted frame produces an empty
    /// broadcast instead, so it is never fanned out again.
    Targeted(PeerId),
    /// Deliver to every peer in the guild except the source.
    Broadcast(Vec<PeerId>),
}

/// Decide the peers for a control frame without touching the swarm.
fn control_route(
    state: &NodeState,
    guild_id: GuildId,
    frame: &ControlFrame,
    source: Option<PeerId>,
) -> ControlRoute {
    // WebRTC signalling names one author. A relay that receives it has already
    // delivered it to its own daemon, so it must not fan it out to the guild.
    if let Some((_, to)) = frame.kind.rtc_target() {
        if source.is_none()
            && let Some(peer) = peer_id_for_author(to)
            && state.peer_guilds.get(&peer) == Some(&guild_id)
        {
            return ControlRoute::Targeted(peer);
        }
        return ControlRoute::Broadcast(Vec::new());
    }

    let mut targets: Vec<PeerId> = state
        .peer_guilds
        .iter()
        .filter(|(peer, guild)| **guild == guild_id && Some(**peer) != source)
        .map(|(peer, _)| *peer)
        .collect();
    targets.sort();
    ControlRoute::Broadcast(targets)
}

fn forward_control(
    swarm: &mut Swarm<Behaviour>,
    state: &NodeState,
    guild_id: GuildId,
    frame: &ControlFrame,
    source: Option<PeerId>,
) {
    match control_route(state, guild_id, frame, source) {
        ControlRoute::Targeted(peer) => send_control_to(swarm, peer, frame.clone()),
        ControlRoute::Broadcast(targets) => {
            for peer in targets {
                let request = WireRequest::Control {
                    frame: frame.clone(),
                };
                // Control frames are ephemeral: a lost one is replaced by the
                // next heartbeat, typing tick or roster snapshot, so there is
                // no retry.
                swarm.behaviour_mut().rr.send_request(&peer, request);
            }
        }
    }
}

/// Send one control frame to exactly one peer, with no forwarding.
fn send_control_to(swarm: &mut Swarm<Behaviour>, target: PeerId, frame: ControlFrame) {
    let request = WireRequest::Control { frame };
    // Signalling has its own restart path in the RTC manager, so a lost frame
    // is recovered by the next reconcile rather than an unbounded retry here.
    swarm.behaviour_mut().rr.send_request(&target, request);
}

/// Send one media frame to each target, with no retry and no bookkeeping.
///
/// Media is lossy: a frame that never arrives is replaced by the next one, so
/// unlike a `Deliver` there is no in-flight entry and no retry. Targets are
/// deduplicated and capped at [`MAX_MEDIA_TARGETS`]. A peer that is not
/// connected is still handed to libp2p, which will dial it if it can.
fn send_media(
    swarm: &mut Swarm<Behaviour>,
    channel_id: ChannelId,
    packet: MediaPacket,
    targets: Vec<PeerId>,
) {
    if !media_packet_is_for_call(channel_id, &packet) {
        // A caller that built a packet for another call must not put it on the
        // wire, where every receiver would refuse it and report a fault.
        trace_net!(
            "dropped media packet for channel {channel_id}: call id {} does not belong to it",
            packet.call_id
        );
        return;
    }
    for peer in media_targets(targets) {
        let request = WireRequest::Media {
            channel_id,
            packet: packet.clone(),
        };
        swarm.behaviour_mut().rr.send_request(&peer, request);
    }
}

/// Deduplicate and cap a media target list, keeping the caller's order.
fn media_targets(targets: Vec<PeerId>) -> Vec<PeerId> {
    let mut unique = Vec::new();
    for peer in targets {
        if unique.len() >= MAX_MEDIA_TARGETS {
            break;
        }
        if !unique.contains(&peer) {
            unique.push(peer);
        }
    }
    unique
}

/// Whether a media packet belongs to the call negotiated for `channel_id`.
///
/// The call id is derived from the channel, so this is the network layer's
/// whole routing check: a frame addressed to one channel cannot be replayed
/// into another.
fn media_packet_is_for_call(channel_id: ChannelId, packet: &MediaPacket) -> bool {
    packet.call_id == CallId::for_channel(channel_id)
}

/// Import an event from `source`, tell the frontend, and forward it.
///
/// Returns whether the event was new (`Ok(false)` for a duplicate). An event
/// the store rejects is an error for the sender too: reporting it as an `Ack`
/// would tell the sender the message arrived while it was thrown away.
#[allow(clippy::too_many_arguments)]
fn import_and_announce(
    swarm: &mut Swarm<Behaviour>,
    state: &mut NodeState,
    store: &SharedStorage,
    event_tx: &mpsc::UnboundedSender<NodeEvent>,
    guild_id: GuildId,
    event: SignedEvent,
    source: Option<PeerId>,
    forward: bool,
) -> std::result::Result<bool, String> {
    // A store that joined through an invite is pinned to that invite's
    // founder. The first `GuildCreated` is what claims a guild id, so a
    // different author here is a takeover attempt, not a history race.
    if let Some(founder) = state.expected_founder
        && matches!(&event.body.kind, EventKind::GuildCreated { .. })
        && event.body.author != founder
    {
        let message = "guild founder does not match the invite".to_string();
        let _ = event_tx.send(NodeEvent::Error(format!("rejected event: {message}")));
        return Err(message);
    }
    // A live delivery is not a page: it must be durable before it is
    // acknowledged, so settle the store's open import batch in the same lock
    // that imported the event. A sync page imports in bulk and settles once at
    // the page boundary instead (see the `Events` response handler).
    let outcome = {
        let mut store = store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let outcome = store.import_event(event.clone());
        if outcome.is_ok() {
            // Reading the clock is an ordinary store call, and the store
            // commits an open import page before answering one.
            let _ = store.guild_lamport(guild_id);
        }
        outcome
    };
    match outcome {
        Ok(imported) => {
            if imported {
                // Every event kind reaches the frontend: messages render,
                // member events update names and presence, channel events
                // update panes.
                let _ = event_tx.send(NodeEvent::Event(event.clone()));
                // A page imported from a sync is not forwarded per event: the
                // receiver's own periodic resync repairs every other peer, and
                // one request per event per peer made a 500-event page to ten
                // peers 4500 queued requests.
                if forward {
                    forward_event(swarm, state, store, guild_id, &event, source);
                }
            }
            Ok(imported)
        }
        Err(error) => {
            let message = error.to_string();
            let from = source
                .map(|peer| format!(" from {peer}"))
                .unwrap_or_default();
            let _ = event_tx.send(NodeEvent::Error(format!("rejected event{from}: {message}")));
            Err(message)
        }
    }
}

fn run_maintenance(
    swarm: &mut Swarm<Behaviour>,
    state: &mut NodeState,
    guild_id: GuildId,
    listen_addrs: &HashSet<Multiaddr>,
    now: Instant,
) {
    let due_syncs: Vec<(PeerId, SyncCursor, u32)> = state
        .sync_retry
        .iter()
        .filter(|(_, retry)| retry.at <= now)
        .map(|(peer, retry)| (*peer, retry.cursor, retry.page))
        .collect();
    for (peer, cursor, page) in due_syncs {
        state.sync_retry.remove(&peer);
        let matches_guild = state.peer_guilds.get(&peer) == Some(&guild_id);
        if matches_guild && swarm.is_connected(&peer) && !sync_in_flight(state, &peer) {
            start_sync(swarm, state, guild_id, &peer, cursor, page);
        }
    }

    let due_hellos: Vec<PeerId> = state
        .hello_retry
        .iter()
        .filter(|(_, at)| **at <= now)
        .map(|(peer, _)| *peer)
        .collect();
    for peer in due_hellos {
        state.hello_retry.remove(&peer);
        if !swarm.is_connected(&peer) || hello_in_flight(state, &peer) {
            continue;
        }
        // A peer that proved this guild over a Hello already knows the guild
        // id and our listen addresses, so introducing ourselves over any
        // remaining connection leaks nothing. This is what lets a joiner
        // deliver its admission proof after a mutual dial closed the
        // connection the proof was first sent on.
        let proof_pending = proof_needs_announcing(state, &peer, guild_id);
        if state.peer_guilds.contains_key(&peer) && !proof_pending {
            continue;
        }
        if proof_pending || hello_connection_is_safe(state, &peer) {
            send_hello(swarm, state, guild_id, listen_addrs, &peer);
        } else {
            // Both directions are connected, or only an inbound connection
            // remains. request-response cannot target the outbound
            // connection, so sending now could introduce this node over the
            // connection the peer dialled. Keep the retry queued and let the
            // peer's own Hello prove it; if the inbound connection later
            // closes the retry becomes safe.
            schedule_hello_retry(state, peer, now);
        }
    }

    let mut due_deliveries = Vec::new();
    let mut later_deliveries = VecDeque::new();
    for retry in std::mem::take(&mut state.delivery_retries) {
        if retry.at <= now {
            due_deliveries.push(retry);
        } else {
            later_deliveries.push_back(retry);
        }
    }
    state.delivery_retries = later_deliveries;
    for retry in due_deliveries {
        if state.peer_guilds.get(&retry.peer) == Some(&guild_id) && swarm.is_connected(&retry.peer)
        {
            if deliveries_in_flight(state, retry.peer) >= MAX_INFLIGHT_DELIVERIES_PER_PEER {
                // The peer is saturated. Keep the retry for the next tick
                // instead of piling another request onto it; the queue cap
                // still bounds this.
                state.delivery_retries.push_back(PendingDelivery {
                    at: now + DELIVERY_RETRY_BASE,
                    ..retry
                });
            } else {
                send_delivery(swarm, state, retry.peer, retry.event, retry.attempts);
            }
        } else if state.wanted.contains(&retry.peer) {
            // The peer is temporarily away. Hold the retry until it is back
            // rather than dropping a message it has never seen.
            state.delivery_retries.push_back(PendingDelivery {
                at: now + RECONNECT_MIN,
                ..retry
            });
        }
    }

    // Wrong-guild addresses are also pruned here, not only when the peer is
    // dialled again: a peer that is never seen again must not leave a record
    // behind for the life of the process.
    state.wrong_guild_addrs.retain(|_, records| {
        records.retain(|(_, until)| now < *until);
        !records.is_empty()
    });

    // A peer that answered from another guild's address gets a few more
    // attempts at its remaining addresses. This waits for the refused
    // connection to close first: a dial to a peer that is still connected is
    // rejected by the peer condition, not attempted.
    let due_retries: Vec<PeerId> = state
        .mismatch_retry
        .iter()
        .filter(|(_, (at, _))| *at <= now)
        .map(|(peer, _)| *peer)
        .collect();
    for peer in due_retries {
        let attempts = state
            .mismatch_retry
            .get(&peer)
            .map(|(_, attempts)| *attempts)
            .unwrap_or(0);
        if attempts >= MISMATCH_RETRIES {
            state.mismatch_retry.remove(&peer);
            continue;
        }
        if swarm.is_connected(&peer) {
            if state.peer_guilds.get(&peer) == Some(&guild_id) {
                // A connection that did complete Hello survived the refusal.
                state.mismatch_retry.remove(&peer);
            } else if !hello_in_flight(state, &peer) {
                // The connection is still open but was never proven: the Hello
                // that failed travelled over the refused connection. Ask again
                // over the one that remains, but only when every remaining
                // connection is one this node dialled. An ambiguous peer must
                // not receive an unsolicited Hello over a connection it
                // dialled; its own Hello is the proof. Re-evaluate after the
                // cooldown either way, since closing an inbound connection can
                // make the remaining outbound one safe.
                if hello_connection_is_safe(state, &peer) {
                    send_hello(swarm, state, guild_id, listen_addrs, &peer);
                }
                state
                    .mismatch_retry
                    .insert(peer, (now + RECONNECT_MIN, attempts));
            }
            continue;
        }
        state
            .mismatch_retry
            .insert(peer, (now + RECONNECT_MIN, attempts + 1));
        let Some(addresses) = state.known_addrs.get(&peer).cloned() else {
            continue;
        };
        let _ = dial_peer_addrs(swarm, state, peer, addresses, false, false);
    }

    // Redial wanted guild peers that went away. Backoff doubles up to a
    // minute so a machine that is switched off costs one failed dial a
    // minute, not a tight loop.
    let due_redials: Vec<PeerId> = state
        .reconnect_at
        .iter()
        .filter(|(peer, at)| {
            **at <= now && state.wanted.contains(peer) && !swarm.is_connected(peer)
        })
        .map(|(peer, _)| *peer)
        .collect();
    for peer in due_redials {
        let attempts = state.reconnect_attempts.entry(peer).or_insert(0);
        let delay = backoff_delay(RECONNECT_MIN, *attempts);
        *attempts = attempts.saturating_add(1);
        state.reconnect_at.insert(peer, now + delay);
        let Some(addresses) = state.known_addrs.get(&peer).cloned() else {
            continue;
        };
        if addresses.is_empty() {
            continue;
        }
        let _ = dial_peer_addrs(swarm, state, peer, addresses, false, false);
    }
}

fn resync_all(swarm: &mut Swarm<Behaviour>, state: &mut NodeState, guild_id: GuildId) {
    let peers: Vec<PeerId> = state
        .peer_guilds
        .iter()
        .filter(|(_, guild)| **guild == guild_id)
        .map(|(peer, _)| *peer)
        .collect();
    for peer in peers {
        // A walk that is in flight or waiting to resume already owns the
        // cursor; restarting it from `sync_heads` here would discard the
        // progress it made.
        if !swarm.is_connected(&peer)
            || sync_in_flight(state, &peer)
            || state.sync_retry.contains_key(&peer)
        {
            continue;
        }
        let cursor = state
            .sync_heads
            .get(&peer)
            .copied()
            .unwrap_or_else(SyncCursor::start);
        start_sync(swarm, state, guild_id, &peer, cursor, 0);
    }
}

fn benign_dial_error(error: &DialError) -> bool {
    matches!(
        error,
        DialError::DialPeerConditionFalse(_) | DialError::Aborted | DialError::NoAddresses
    )
}

#[allow(clippy::too_many_arguments)]
fn handle_request_response(
    swarm: &mut Swarm<Behaviour>,
    store: &SharedStorage,
    event_tx: &mpsc::UnboundedSender<NodeEvent>,
    guild_id: GuildId,
    listen_addrs: &HashSet<Multiaddr>,
    state: &mut NodeState,
    event: request_response::Event<WireRequest, WireResponse>,
) {
    match event {
        request_response::Event::Message {
            peer,
            connection_id,
            message,
        } => match message {
            request_response::Message::Request {
                request_id,
                request,
                channel,
            } => {
                // `Blob` and `Media` are store/CPU work a peer can force as
                // easily as a `Sync`, so they share the admission budget.
                let limited = matches!(
                    &request,
                    WireRequest::Sync { .. }
                        | WireRequest::ChannelSync { .. }
                        | WireRequest::Deliver { .. }
                        | WireRequest::Blob { .. }
                        | WireRequest::Media { .. }
                );
                if limited {
                    let now = Instant::now();
                    let ip = state
                        .connection_addrs
                        .get(&connection_id)
                        .and_then(remote_ip);
                    if !state.requests.try_begin(peer, ip, request_id, now) {
                        let deferred = DeferredRequest {
                            peer,
                            remote_ip: ip,
                            connection_id,
                            request_id,
                            channel,
                            request,
                            queued_at: now,
                        };
                        match state.requests.defer(deferred) {
                            Ok(()) => {}
                            Err(deferred) => {
                                let deferred = *deferred;
                                // A full queue is expected under load, not a
                                // user-actionable fault; keep it in the trace
                                // instead of fanning an error to every
                                // frontend.
                                trace_net!("[{}] refusing {peer}: request queue full", state.tag);
                                let _ = swarm.behaviour_mut().rr.send_response(
                                    deferred.channel,
                                    WireResponse::Error {
                                        message: "request queue full".to_string(),
                                    },
                                );
                            }
                        }
                        return;
                    }
                }
                serve_request(
                    swarm,
                    store,
                    event_tx,
                    guild_id,
                    listen_addrs,
                    state,
                    peer,
                    connection_id,
                    request_id,
                    channel,
                    request,
                    limited,
                );
            }
            request_response::Message::Response {
                request_id,
                response,
            } => {
                handle_response(
                    swarm,
                    store,
                    event_tx,
                    guild_id,
                    state,
                    connection_id,
                    request_id,
                    peer,
                    response,
                );
            }
        },
        request_response::Event::OutboundFailure {
            connection_id,
            request_id,
            peer,
            error,
            ..
        } => {
            let was_hello = state.hello_in_flight.remove(&request_id).is_some();
            if let Some(mut pending) = state.fetch_blobs.remove(&request_id) {
                // A peer that timed out or dropped mid-download may simply not
                // have the blob, so ask the next guild peer before failing the
                // caller. Every partial chunk is discarded: the download
                // restarts from zero on the new peer.
                match next_blob_request(swarm, state, &mut pending) {
                    Some(request_id) => {
                        state.fetch_blobs.insert(request_id, pending);
                    }
                    None => {
                        let _ = pending
                            .reply
                            .send(Err(format!("blob fetch from {peer} failed: {error}")));
                    }
                }
            } else if let Some(pending) = state.pending_sync.remove(&request_id) {
                // A failed page is not data loss: retry from the same cursor.
                // Only report it while the peer is still reachable; a peer
                // that disconnected will re-sync through Hello on reconnect.
                if swarm.is_connected(&peer) {
                    state.sync_retry.insert(
                        peer,
                        SyncRetry {
                            at: Instant::now() + SYNC_RETRY_DELAY,
                            cursor: pending.cursor,
                            page: pending.page,
                        },
                    );
                    let _ = event_tx.send(NodeEvent::Error(format!(
                        "sync with {peer} interrupted ({error}); retrying"
                    )));
                }
            } else if was_hello {
                let unsupported = matches!(
                    &error,
                    request_response::OutboundFailure::UnsupportedProtocols
                );
                if unsupported {
                    // An unrelated libp2p node (for example one found by
                    // mDNS) will never answer this protocol. Drop this
                    // connection and, if the peer has never proved this
                    // guild, reject the peer for the short handshake
                    // cooldown. That peer-level record is what keeps
                    // discovery from redialling the address, so no
                    // wrong-guild address record is needed here; this is not
                    // a guild refusal and must not use the ten-minute
                    // mismatch quarantine. Closing only this connection
                    // matters: one daemon serves every guild from a single
                    // peer id, so a peer-level disconnect would also tear
                    // down the connection that serves this guild on another
                    // port.
                    if state.wanted.contains(&peer) && !state.peer_guilds.contains_key(&peer) {
                        // Only say this for a peer this node was asked to
                        // reach: routine mDNS neighbours that do not speak
                        // ovvc at all are not the user's problem.
                        let _ = event_tx.send(NodeEvent::Error(format!(
                            "peer {peer} does not speak {PROTOCOL}; older ovvc daemons speak {PROTOCOL_LEGACY}, so upgrade both ends instead of mixing versions"
                        )));
                    }
                    state.hello_retry.remove(&peer);
                    state.hello_attempts.remove(&peer);
                    let _ = swarm.close_connection(connection_id);
                    reject_peer_unless_proven(state, peer);
                } else if swarm.is_connected(&peer) {
                    let attempts = state.hello_attempts.entry(peer).or_insert(0);
                    *attempts = attempts.saturating_add(1);
                    if *attempts >= HELLO_MAX_ATTEMPTS {
                        let _ = event_tx.send(NodeEvent::Error(format!(
                            "giving up on the handshake with {peer} after {attempts} attempts"
                        )));
                        state.hello_retry.remove(&peer);
                        // A timeout or a dropped stream says nothing about
                        // the guild the address serves, so it is not recorded
                        // as a wrong-guild address. Close this connection and
                        // apply the short handshake cooldown instead of the
                        // ten-minute mismatch quarantine.
                        let _ = swarm.close_connection(connection_id);
                        reject_peer_unless_proven(state, peer);
                    } else {
                        schedule_hello_retry(state, peer, Instant::now());
                    }
                } else {
                    // The peer is gone; ConnectionClosed schedules the redial.
                    state.hello_retry.remove(&peer);
                }
            } else if let Some((peer, event, attempts)) = state.deliveries.remove(&request_id) {
                // A delivery that never got an answer is retried. The
                // receiver's periodic sync also recovers it, but the retry
                // lane gets it there without waiting for that sweep.
                schedule_delivery_retry(state, peer, event, attempts);
            }
        }
        request_response::Event::InboundFailure {
            peer,
            request_id,
            error,
            ..
        } => {
            state.requests.finish(request_id);
            // A peer hanging up mid-request, or one that does not speak the
            // protocol, is normal churn in a swarm; neither is actionable.
            if !matches!(
                error,
                request_response::InboundFailure::ConnectionClosed
                    | request_response::InboundFailure::UnsupportedProtocols
            ) {
                let _ = event_tx.send(NodeEvent::Error(format!(
                    "request from {peer} failed: {error}"
                )));
            }
        }
        request_response::Event::ResponseSent {
            request_id,
            connection_id,
            ..
        } => {
            state.requests.finish(request_id);
            // The refusal is on the wire now, so the connection can go. Left
            // open, a peer that never closes would hold it until the 120 s idle
            // timeout; closed earlier, the refusal is lost and the peer retries.
            if state.pending_close.remove(&connection_id) {
                let _ = swarm.close_connection(connection_id);
            }
        }
    }
}

/// Serve queued `Sync`/`Deliver`/`Blob`/`Media` requests once the budget
/// allows.
///
/// The queue is ordered globally, but a peer that is at its own in-flight cap
/// (or out of tokens) is skipped and the next peer's request is served. The old
/// strict-FIFO drain broke at the first blocked entry, so an attacker could hold
/// the front of the queue and have its own entries re-admitted first.
#[allow(clippy::too_many_arguments)]
fn drain_deferred_requests(
    swarm: &mut Swarm<Behaviour>,
    store: &SharedStorage,
    event_tx: &mpsc::UnboundedSender<NodeEvent>,
    guild_id: GuildId,
    listen_addrs: &HashSet<Multiaddr>,
    state: &mut NodeState,
) {
    let now = Instant::now();
    let mut index = 0;
    while index < state.requests.deferred.len() {
        let stale = {
            let entry = &state.requests.deferred[index];
            !entry.channel.is_open()
                || now.saturating_duration_since(entry.queued_at) > DEFERRED_REQUEST_MAX_AGE
        };
        if stale {
            state.requests.deferred.remove(index);
            continue;
        }
        let (peer, request_id, ip) = {
            let entry = &state.requests.deferred[index];
            (entry.peer, entry.request_id, entry.remote_ip)
        };
        if !state.requests.try_begin(peer, ip, request_id, now) {
            // This peer cannot be served right now. Leave its entry queued
            // and try the next one, so one saturated peer cannot starve the
            // rest of the guild.
            index += 1;
            continue;
        }
        let Some(deferred) = state.requests.deferred.remove(index) else {
            state.requests.finish(request_id);
            continue;
        };
        // Removing shifts the next entry into this slot, so do not advance.
        serve_request(
            swarm,
            store,
            event_tx,
            guild_id,
            listen_addrs,
            state,
            deferred.peer,
            deferred.connection_id,
            deferred.request_id,
            deferred.channel,
            deferred.request,
            true,
        );
    }
}

/// Handle one admitted inbound request and send its response.
///
/// Both the immediate path and the deferred drain call this, so the slot
/// release happens exactly once. The slot is freed as soon as the store work is
/// done: waiting for `ResponseSent` let a peer that never reads its response
/// hold the global cap indefinitely.
#[allow(clippy::too_many_arguments)]
fn serve_request(
    swarm: &mut Swarm<Behaviour>,
    store: &SharedStorage,
    event_tx: &mpsc::UnboundedSender<NodeEvent>,
    guild_id: GuildId,
    listen_addrs: &HashSet<Multiaddr>,
    state: &mut NodeState,
    peer: PeerId,
    connection_id: ConnectionId,
    request_id: InboundRequestId,
    channel: ResponseChannel<WireResponse>,
    request: WireRequest,
    limited: bool,
) {
    let (response, close) = handle_request(
        swarm,
        store,
        event_tx,
        guild_id,
        listen_addrs,
        state,
        &peer,
        connection_id,
        request,
    );
    // The store read/import is complete; the slot no longer needs to guard it.
    // Release it before the response is queued, because waiting for a peer to
    // read it (`ResponseSent`) let non-reading peers hold the global cap.
    // `ResponseSent` and `InboundFailure` still call `finish`, which is an
    // idempotent no-op now.
    state.requests.finish(request_id);
    if limited {
        trace_net!(
            "[{}] served {peer}: released in-flight slot (global {}/{})",
            state.tag,
            state.requests.in_flight_global(),
            MAX_INFLIGHT_GLOBAL
        );
    }
    let response = wrap_response(response, state.low_bandwidth);
    let sent = swarm
        .behaviour_mut()
        .rr
        .send_response(channel, response)
        .is_ok();
    if close && sent {
        // Close only the connection that was refused, and only once the
        // refusal has actually been flushed. Calling `close_connection` here
        // tears the connection down before the queued response leaves, so the
        // dialer sees a dropped connection instead of "guild mismatch" and
        // retries the same address forever. `ResponseSent` marks the flush.
        state.pending_close.insert(connection_id);
    }
}

/// Check the admission proof a peer presented in Hello.
///
/// The proof is bound to the transport key (through the author its peer id
/// pins), to this guild, to the invitee when the code names one, and to the
/// local clock for expiry. The extra check the structural proof cannot make is
/// that the invite names *this* guild's founder: any keypair can sign a code
/// for an arbitrary guild id, so without it a stranger could mint themselves an
/// admission and present it here.
fn verify_hello_admission(
    store: &SharedStorage,
    guild_id: GuildId,
    peer: PeerId,
    proof: &AdmissionProof,
) -> std::result::Result<AuthorId, String> {
    let Some(author) = author_for_peer(peer) else {
        return Err(format!(
            "admission proof rejected: peer {peer} does not pin a recoverable author"
        ));
    };
    proof
        .verify_for(guild_id, author, now_unix())
        .map_err(|error| format!("admission proof rejected: {error}"))?;
    let guild = {
        let store = store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        store
            .get_guild(guild_id)
            .map_err(|error| format!("admission proof rejected: {error}"))?
    };
    if let Some(guild) = guild
        && proof.invite.body.founder != guild.founder
    {
        return Err(format!(
            "admission proof rejected: invite names founder {} for commune {guild_id}, which belongs to {}",
            proof.invite.body.founder, guild.founder
        ));
    }
    Ok(author)
}

/// Refuse a request from a peer that has not been admitted to this guild.
///
/// Returns `None` when the peer's author is a current roster member or the
/// peer presented a valid Hello admission proof, and `Some(stable message)`
/// when it did not. A guild with no roster marker is legacy: it is allowed
/// through after printing the one-time diagnostic, because refusing would lock
/// out an upgraded guild before the founder adopts a roster.
fn membership_gate(
    store: &SharedStorage,
    guild_id: GuildId,
    state: &mut NodeState,
    peer: &PeerId,
) -> Option<String> {
    let Some(author) = author_for_peer(*peer) else {
        let message = format!(
            "membership required: cannot derive an author from peer {peer} for commune {guild_id}"
        );
        trace_net!("[{}] {peer} refused: {message}", state.tag);
        return Some(message);
    };
    let (established, member) = {
        let store = store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match store.roster_established(guild_id) {
            Err(error) => {
                let message = format!(
                    "membership required: cannot read the roster of commune {guild_id}: {error}"
                );
                trace_net!("[{}] {peer} refused: {message}", state.tag);
                return Some(message);
            }
            Ok(false) => (false, false),
            Ok(true) => match store.list_members(guild_id) {
                Ok(members) => (true, members.iter().any(|member| member.author == author)),
                Err(error) => {
                    let message = format!(
                        "membership required: cannot read the roster of commune {guild_id}: {error}"
                    );
                    trace_net!("[{}] {peer} refused: {message}", state.tag);
                    return Some(message);
                }
            },
        }
    };
    if !established {
        if !state.legacy_membership_logged {
            state.legacy_membership_logged = true;
            eprintln!(
                "ovvc-net: [{}] legacy membership mode: commune {guild_id} has no RosterAdopted marker and no MemberJoinedV2. Requests are NOT authenticated against a roster. Run `ovvc guild adopt-roster {guild_id}` as the founder to freeze the current roster and enforce admission.",
                state.tag
            );
        }
        return None;
    }
    if peer_is_admitted(state, peer, member) {
        return None;
    }
    let message =
        format!("membership required: author {author} is not on the roster of commune {guild_id}");
    trace_net!("[{}] {peer} ({author}) refused: {message}", state.tag);
    Some(message)
}

/// Whether a request from `peer` may proceed in this guild.
///
/// A peer is admitted either because its author is on the roster, or because
/// it presented a valid Hello admission proof. The proof is identity-bound, so
/// it admits the peer on every connection, not only the one that carried the
/// Hello: libp2p request-response may route the next request over any
/// established connection, and two peers that dial each other at the same time
/// hold one connection in each direction.
fn peer_is_admitted(state: &NodeState, peer: &PeerId, roster_member: bool) -> bool {
    roster_member || state.admitted_peers.contains(peer)
}

/// Whether this node must still send its admission proof to `peer`.
///
/// A join presents the proof in its own `Hello`. A mutual dial can leave the
/// joiner only answering the founder's `Hello`, whose response has no proof
/// field, and a `Hello` written to a connection the other side closed is never
/// seen. So the proof stays pending until a `Hello` response from that peer
/// comes back. Only the invite's own peers may receive it: a peer that merely
/// names this guild in a `Hello` must not make this node hand it the invite.
fn proof_needs_announcing(state: &NodeState, peer: &PeerId, guild_id: GuildId) -> bool {
    state.admission_proof.is_some()
        && state.invite_peers.contains(peer)
        && !state.admission_announced.contains(peer)
        && state.peer_guilds.get(peer) == Some(&guild_id)
}

/// Refuse a voice frame whose author lacks `required` on `channel`.
///
/// This is the role half of the `Control` and `Media` gates (§5.3). The
/// membership half runs first, in `membership_gate`, so a non-member is always
/// refused with the membership error and never learns whether a role exists.
/// The check is made at the head: a control frame has no log position.
fn role_gate(
    store: &SharedStorage,
    guild_id: GuildId,
    author: AuthorId,
    channel_id: ChannelId,
    required: u64,
    class: &'static str,
) -> Option<String> {
    let bits = {
        let store = store
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match store.permissions_at(guild_id, author, Some(channel_id)) {
            Ok(bits) => bits,
            Err(error) => {
                return Some(format!(
                    "{}: the role state could not be read: {error}",
                    PermissionDenied::new(class, guild_id, Some(channel_id))
                ));
            }
        }
    };
    if bits & required != 0 {
        return None;
    }
    Some(PermissionDenied::new(class, guild_id, Some(channel_id)).to_string())
}

/// The `VIEW_CHANNEL` half of the channel-scoped gates (§5.3, Q1b).
///
/// Membership runs first in the caller, so a non-member is refused with the
/// membership error before this reveals whether a channel exists. The class is
/// always [`denied::VIEW_CHANNEL`], so the stable refusal text is
/// `permission denied: view channel (commune …, channel …)`.
fn channel_view_gate(
    store: &SharedStorage,
    guild_id: GuildId,
    author: AuthorId,
    channel_id: ChannelId,
) -> Option<String> {
    role_gate(
        store,
        guild_id,
        author,
        channel_id,
        Permission::VIEW_CHANNEL,
        denied::VIEW_CHANNEL,
    )
}

/// Refuse a delivered content event whose author may not view its channel.
///
/// Structural events carry no channel and are not gated here. The event author,
/// not the forwarding peer, is the subject: a peer may relay another member's
/// event, and the author is the one who must hold `VIEW_CHANNEL`.
fn deliver_channel_gate(
    store: &SharedStorage,
    guild_id: GuildId,
    event: &SignedEvent,
) -> Option<String> {
    let channel_id = event.body.channel_id?;
    channel_view_gate(store, guild_id, event.body.author, channel_id)
}

/// Refuse to import content into a channel the *local* identity may not view.
///
/// An honest forwarding peer already filters recipients, but a malicious or
/// buggy peer could still send a hidden channel's event. This keeps the local
/// store from accepting it. Structural events are unaffected.
fn receiver_channel_gate(
    store: &SharedStorage,
    guild_id: GuildId,
    local_author: AuthorId,
    event: &SignedEvent,
) -> Option<String> {
    let channel_id = event.body.channel_id?;
    channel_view_gate(store, guild_id, local_author, channel_id)
}

/// Refuse a channel cursor minted for another channel.
///
/// The wire cursor is `(lamport, event_id)` with no channel. If the id is a
/// known event, its envelope names the channel, so a cursor from `#general`
/// cannot be replayed against `#secret`. An unknown id is allowed: the event
/// may simply not have reached this node yet, and refusing would break a peer
/// that is legitimately ahead. The channel range itself still returns only the
/// requested channel's events.
fn channel_cursor_gate(
    store: &SharedStorage,
    guild_id: GuildId,
    channel_id: ChannelId,
    cursor: SyncCursor,
) -> Option<String> {
    let event_id = cursor.event_id?;
    let event = store
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get_event(guild_id, event_id);
    match event {
        Ok(Some(event)) if event.body.channel_id != Some(channel_id) => Some(format!(
            "sync cursor does not belong to channel {channel_id}"
        )),
        Ok(_) => None,
        Err(error) => Some(format!("sync cursor could not be checked: {error}")),
    }
}

/// The guild structure a `Sync` must always carry, whatever the requester may
/// view: channels, members, roles and the guild's own metadata.
///
/// Content kinds (messages, edits, deletes, reactions, read markers, purges)
/// are deliberately absent. They travel through the channel-scoped path, or
/// through the visibility-filtered part of the guild page.
fn is_guild_skeleton(kind: &EventKind) -> bool {
    if let EventKind::Unknown { tag, .. } = kind
        && *tag == ROSTER_ADOPTED_KIND_TAG
    {
        return true;
    }
    matches!(
        kind,
        EventKind::GuildCreated { .. }
            | EventKind::ChannelCreated { .. }
            | EventKind::ChannelCreatedV2 { .. }
            | EventKind::ChannelCreatedV3 { .. }
            | EventKind::ChannelRenamed { .. }
            | EventKind::ChannelMoved { .. }
            | EventKind::CategoryCreated { .. }
            | EventKind::MemberJoined { .. }
            | EventKind::MemberJoinedV2 { .. }
            | EventKind::MemberLeft
            | EventKind::MemberRenamed { .. }
            | EventKind::MemberProfileUpdated { .. }
            | EventKind::MemberProfileUpdatedV2 { .. }
            | EventKind::MemberKicked { .. }
            | EventKind::MemberBanned { .. }
            | EventKind::MemberTimedOut { .. }
            | EventKind::RoleCreated { .. }
            | EventKind::RoleUpdated { .. }
            | EventKind::RoleDeleted { .. }
            | EventKind::RoleAssigned { .. }
            | EventKind::RoleRevoked { .. }
            | EventKind::ChannelOverrideSet { .. }
            | EventKind::ChannelOverrideCleared { .. }
            | EventKind::DirectMessageOpened { .. }
            | EventKind::OwnershipTransferred { .. }
    )
}

/// Build a bounded guild sync page for `requester`.
///
/// The page always carries the guild skeleton. A content event is included
/// only when the requester holds `VIEW_CHANNEL` on its channel. The scan is
/// bounded by [`SYNC_SCAN_PAGES`], and `next` names the cursor after the last
/// event examined (returned or skipped), so a page full of hidden content still
/// advances the caller instead of looping on an empty result.
fn guild_sync_page(
    store: &SharedStorage,
    guild_id: GuildId,
    requester: AuthorId,
    cursor: SyncCursor,
    limit: usize,
) -> Result<(Vec<SignedEvent>, bool, Option<SyncCursor>)> {
    let storage = store
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut from = cursor;
    let mut next: Option<SyncCursor> = None;
    let mut events = Vec::new();
    let mut bytes = 0usize;
    let mut more = false;
    let mut visible_channels: HashMap<ChannelId, bool> = HashMap::new();

    for _ in 0..SYNC_SCAN_PAGES {
        let page = storage.events_after(guild_id, from, SYNC_BATCH as usize, SYNC_MAX_BYTES)?;
        if page.events.is_empty() {
            more = false;
            break;
        }
        for event in &page.events {
            let visible = is_guild_skeleton(&event.body.kind)
                || match event.body.channel_id {
                    None => true,
                    Some(channel_id) => *visible_channels.entry(channel_id).or_insert_with(|| {
                        storage
                            .permissions_at(guild_id, requester, Some(channel_id))
                            .map(|bits| bits & Permission::VIEW_CHANNEL != 0)
                            .unwrap_or(false)
                    }),
                };
            if visible {
                let size = event.to_bytes().map(|encoded| encoded.len()).unwrap_or(0);
                if events.len() >= limit || (!events.is_empty() && bytes + size > SYNC_MAX_BYTES) {
                    more = true;
                    return Ok((events, more, next));
                }
                events.push(event.clone());
                bytes += size;
            }
            next = Some(SyncCursor::after(event)?);
        }
        if !page.more {
            more = false;
            break;
        }
        from = next.expect("a non-empty page advances the scan");
        more = true;
    }
    Ok((events, more, next))
}

/// The permission a control frame needs, if this build gates it.
///
/// `VOICE_CONNECT` covers joining a call; `VOICE_SPEAK` covers the microphone
/// state (mute, deafen, push-to-talk, speaking). RTC signalling and key
/// exchange frames are not gated here: they only route inside a call whose
/// membership already implies a successful join.
fn control_permission(kind: &ControlKind) -> Option<(ChannelId, u64, &'static str)> {
    match kind {
        ControlKind::VoiceJoin { channel_id, .. } => Some((
            *channel_id,
            Permission::VOICE_CONNECT,
            denied::VOICE_CONNECT,
        )),
        ControlKind::VoiceState { channel_id, .. } => {
            Some((*channel_id, Permission::VOICE_SPEAK, denied::VOICE_SPEAK))
        }
        _ => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_request(
    swarm: &mut Swarm<Behaviour>,
    store: &SharedStorage,
    event_tx: &mpsc::UnboundedSender<NodeEvent>,
    guild_id: GuildId,
    listen_addrs: &HashSet<Multiaddr>,
    state: &mut NodeState,
    peer: &PeerId,
    connection_id: ConnectionId,
    request: WireRequest,
) -> (WireResponse, bool) {
    match request {
        WireRequest::Hello {
            guild_id: peer_guild,
            listen_addrs: peer_addrs,
            admission,
        } => {
            if peer_guild != guild_id {
                // Do not answer a guild probe with our own guild id. Two
                // nodes in different guilds must not keep a connection alive:
                // every sync or delivery between them would fail. Only the
                // address is refused, though: the same peer id can serve this
                // guild on another listening port, so the peer stays dialable
                // and only the ports it announced here are set aside.
                trace_net!(
                    "[{}] hello from {peer} names guild {peer_guild}, this node serves {guild_id}",
                    state.tag
                );
                mark_wrong_guild(state, *peer, parse_addrs(&peer_addrs));
                return (WireResponse::GuildMismatch, true);
            }
            if let Some(proof) = &admission {
                match verify_hello_admission(store, guild_id, *peer, proof) {
                    Ok(_author) => {
                        state.admitted_peers.insert(*peer);
                    }
                    Err(message) => {
                        // A bad proof is not a guild mismatch: the address may
                        // still serve this guild, and the caller has to fix the
                        // invite rather than dial elsewhere.
                        trace_net!("[{}] hello from {peer} refused: {message}", state.tag);
                        return (WireResponse::Error { message }, false);
                    }
                }
            }
            trace_net!(
                "[{}] hello from {peer} accepted for guild {guild_id}",
                state.tag
            );
            state.peer_guilds.insert(*peer, peer_guild);
            state
                .proven_connections
                .entry(*peer)
                .or_default()
                .insert(connection_id);
            state.rejected.remove(peer);
            state.mismatch_retry.remove(peer);
            state.wanted.insert(*peer);
            // A completed Hello is the signal that a peer is healthy, so the
            // reconnect and handshake backoffs start fresh, exactly as in the
            // response path.
            state.reconnect_at.remove(peer);
            state.reconnect_attempts.remove(peer);
            state.hello_attempts.remove(peer);
            // The Hello arrived over a connection the peer dialled, so its
            // remote address is the peer's ephemeral source port, not a
            // listening address. Only the announced listeners below go into
            // Kademlia; adding the source port would teach the routing table
            // an address that cannot be dialled.
            //
            // A Hello is the peer's own account of where it listens now, so it
            // replaces whatever was remembered before. After a restart on an
            // ephemeral port the old list is every address the peer no longer
            // answers on, and a reconnect that prefers it never reaches the
            // peer again.
            replace_known_addrs(swarm, state, *peer, parse_addrs(&peer_addrs), None);
            if !state.bootstrapped {
                state.bootstrapped = true;
                let _ = swarm.behaviour_mut().kad.bootstrap();
            }
            state.announce_pending = true;
            // A joiner that lost the mutual-dial tie-break only answers the
            // founder's Hello. The response has no admission proof, so the
            // founder would see this peer as an unadmitted stranger and refuse
            // its `Sync` until the join timed out. Introduce ourselves over
            // the connection the founder dialled; it already named this guild,
            // so this leaks nothing new.
            if proof_needs_announcing(state, peer, guild_id) {
                if !hello_in_flight(state, peer) {
                    send_hello(swarm, state, guild_id, listen_addrs, peer);
                } else {
                    // A Hello is already on the wire. Wait for its response;
                    // if the connection that carried it closes instead, the
                    // retry below resends over whatever remains.
                    schedule_hello_retry(state, *peer, Instant::now());
                }
            }
            if !sync_in_flight(state, peer) {
                start_sync(swarm, state, guild_id, peer, SyncCursor::start(), 0);
            }
            (
                WireResponse::Hello {
                    guild_id,
                    listen_addrs: hello_addrs(swarm, listen_addrs),
                },
                false,
            )
        }
        WireRequest::Sync {
            guild_id: requested_guild,
            cursor,
            limit,
        } => {
            if requested_guild != guild_id {
                return (WireResponse::GuildMismatch, false);
            }
            if let Some(message) = membership_gate(store, guild_id, state, peer) {
                return (WireResponse::Error { message }, false);
            }
            let Some(author) = author_for_peer(*peer) else {
                return (
                    WireResponse::Error {
                        message: format!(
                            "membership required: cannot derive an author from peer {peer} for commune {guild_id}"
                        ),
                    },
                    false,
                );
            };
            // The guild page always carries channels, members and roles. A
            // content event is included only when the requester holds
            // `VIEW_CHANNEL` on its channel, so guild-wide sync cannot be used
            // to read a hidden channel's history. `ChannelSync` is the explicit
            // channel-scoped form of the same gate.
            let limit = (limit.max(1) as usize).min(SYNC_BATCH as usize);
            match guild_sync_page(store, guild_id, author, cursor, limit) {
                Ok((events, more, next)) => (WireResponse::Events { events, more, next }, false),
                Err(error) => (
                    WireResponse::Error {
                        message: error.to_string(),
                    },
                    false,
                ),
            }
        }
        WireRequest::ChannelSync {
            guild_id: requested_guild,
            channel_id,
            cursor,
            limit,
        } => {
            if requested_guild != guild_id {
                return (WireResponse::GuildMismatch, false);
            }
            if let Some(message) = membership_gate(store, guild_id, state, peer) {
                return (WireResponse::Error { message }, false);
            }
            let Some(author) = author_for_peer(*peer) else {
                return (
                    WireResponse::Error {
                        message: format!(
                            "membership required: cannot derive an author from peer {peer} for commune {guild_id}"
                        ),
                    },
                    false,
                );
            };
            if let Some(message) = channel_view_gate(store, guild_id, author, channel_id) {
                return (WireResponse::Error { message }, false);
            }
            if let Some(message) = channel_cursor_gate(store, guild_id, channel_id, cursor) {
                return (WireResponse::Error { message }, false);
            }
            let limit = (limit.max(1) as usize).min(SYNC_BATCH as usize);
            let page = store
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .channel_events_after(guild_id, channel_id, cursor, limit, SYNC_MAX_BYTES);
            match page {
                Ok(page) => {
                    let next = page
                        .events
                        .last()
                        .map(SyncCursor::after)
                        .transpose()
                        .ok()
                        .flatten();
                    (
                        WireResponse::Events {
                            events: page.events,
                            more: page.more,
                            next,
                        },
                        false,
                    )
                }
                Err(error) => (
                    WireResponse::Error {
                        message: error.to_string(),
                    },
                    false,
                ),
            }
        }
        WireRequest::Control { frame } => {
            if frame.guild_id != guild_id {
                return (WireResponse::GuildMismatch, false);
            }
            if let Some(message) = membership_gate(store, guild_id, state, peer) {
                return (WireResponse::Error { message }, false);
            }
            let now = now_ms();
            if let Err(error) = frame.verify().and_then(|()| frame.check_freshness(now)) {
                return (
                    WireResponse::Error {
                        message: format!("invalid control frame: {error}"),
                    },
                    false,
                );
            }
            if let Err(error) = state.control_replay.check_and_record(&frame, now) {
                return (
                    WireResponse::Error {
                        message: format!("control frame rejected: {error}"),
                    },
                    false,
                );
            }
            // The role half runs after membership (§5.3) and after the frame's
            // signature, so the author named below is authenticated.
            if let Some((channel_id, required, class)) = control_permission(&frame.kind)
                && let Some(message) =
                    role_gate(store, guild_id, frame.from, channel_id, required, class)
            {
                return (WireResponse::Error { message }, false);
            }
            forward_control(swarm, state, guild_id, &frame, Some(*peer));
            let _ = event_tx.send(NodeEvent::Control(frame));
            (WireResponse::Ack, false)
        }
        WireRequest::Blob { hash, offset } => {
            // A peer that has not completed Hello is not known to be in this
            // guild, so it must not learn whether a given blob exists here.
            if state.peer_guilds.get(peer) != Some(&guild_id) {
                return (
                    WireResponse::Error {
                        message: "commune not verified".to_string(),
                    },
                    false,
                );
            }
            if let Some(message) = membership_gate(store, guild_id, state, peer) {
                return (WireResponse::Error { message }, false);
            }
            // Attachments are content-addressed and carry no channel on the
            // wire, so the scope is derived: serve a blob only when a message
            // the peer may view (or a guild-level profile) references it. The
            // lookup is conservative and scans the guild log, so it runs once
            // per transfer rather than once per chunk. A blob reachable only
            // from a hidden channel is refused; one also referenced from a
            // visible channel stays fetchable.
            if state.blob_transfers.get(peer) != Some(&hash) {
                end_blob_transfer(state, *peer);
                let Some(author) = author_for_peer(*peer) else {
                    return (
                        WireResponse::Error {
                            message: format!(
                                "membership required: cannot derive an author from peer {peer} for commune {guild_id}"
                            ),
                        },
                        false,
                    );
                };
                let visible = store
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .attachment_visible_to(guild_id, author, hash);
                match visible {
                    Ok(true) => {}
                    Ok(false) => {
                        return (
                            WireResponse::Error {
                                message: BLOB_NOT_VISIBLE.to_string(),
                            },
                            false,
                        );
                    }
                    Err(error) => {
                        return (
                            WireResponse::Error {
                                message: format!(
                                    "attachment visibility could not be checked: {error}"
                                ),
                            },
                            false,
                        );
                    }
                }
                state.blob_transfers.insert(*peer, hash);
            }
            // A peer that moved to a different attachment has finished its
            // previous transfer; release that cache entry if nobody else is
            // reading it.
            let (bytes, hit) = match take_cached_blob(state, hash) {
                Some(bytes) => {
                    state.blob_cache_hits = state.blob_cache_hits.saturating_add(1);
                    (bytes, true)
                }
                None => {
                    let stored = match store
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .get_blob(hash)
                    {
                        Ok(Some(bytes)) => bytes,
                        Ok(None) => {
                            end_blob_transfer(state, *peer);
                            return (
                                WireResponse::Error {
                                    message: "blob not found".to_string(),
                                },
                                false,
                            );
                        }
                        Err(error) => {
                            end_blob_transfer(state, *peer);
                            return (
                                WireResponse::Error {
                                    message: error.to_string(),
                                },
                                false,
                            );
                        }
                    };
                    let bytes = Arc::new(stored);
                    state.blob_store_reads = state.blob_store_reads.saturating_add(1);
                    cache_blob(state, hash, Arc::clone(&bytes));
                    (bytes, false)
                }
            };
            let total = bytes.len() as u64;
            if offset > total {
                end_blob_transfer(state, *peer);
                return (
                    WireResponse::Error {
                        message: format!("blob offset {offset} past {total}"),
                    },
                    false,
                );
            }
            let start = offset as usize;
            let end = start.saturating_add(BLOB_CHUNK_BYTES).min(bytes.len());
            let last = end as u64 >= total;
            let data = bytes[start..end].to_vec();
            trace_net!(
                "[{}] blob {hash} for {peer} offset {offset}: {} bytes, {}, store reads {}, cache hits {}, in-flight {}/{}",
                state.tag,
                data.len(),
                if hit { "cache hit" } else { "cache miss" },
                state.blob_store_reads,
                state.blob_cache_hits,
                state.requests.in_flight_global(),
                MAX_INFLIGHT_GLOBAL
            );
            if last {
                end_blob_transfer(state, *peer);
            }
            (
                WireResponse::Blob {
                    hash,
                    offset,
                    total,
                    data,
                },
                false,
            )
        }
        WireRequest::Media { channel_id, packet } => {
            // Media is only accepted from a peer that proved this guild, and
            // only when the packet's claimed author is the key that peer id
            // pins. Any other connection could otherwise inject frames and,
            // through the old error path, fan a diagnostic into every
            // frontend and the log.
            if state.peer_guilds.get(peer) != Some(&guild_id)
                || peer_id_for_author(packet.author) != Some(*peer)
            {
                log_media_mismatch(state, *peer);
                return (
                    WireResponse::Error {
                        message: "media not accepted".to_string(),
                    },
                    false,
                );
            }
            if let Some(message) = membership_gate(store, guild_id, state, peer) {
                return (WireResponse::Error { message }, false);
            }
            // The packet is not signed at this layer, but the call it claims
            // to belong to is checked against the channel the sender named.
            // A mismatch is a routing bug or a replay into the wrong call.
            if !media_packet_is_for_call(channel_id, &packet) {
                return (
                    WireResponse::Error {
                        message: "media packet belongs to another call".to_string(),
                    },
                    false,
                );
            }
            // The role half runs after membership (§5.3): the packet's author
            // must hold `VOICE_SPEAK` on the call's channel. The packet is not
            // signed at this layer (D3), so this is as strong as the
            // peer-to-author pin checked above.
            if let Some(message) = role_gate(
                store,
                guild_id,
                packet.author,
                channel_id,
                Permission::VOICE_SPEAK,
                denied::VOICE_SPEAK,
            ) {
                return (WireResponse::Error { message }, false);
            }
            let _ = event_tx.send(NodeEvent::Media {
                channel_id,
                packet,
                from: *peer,
            });
            (WireResponse::Ack, false)
        }
        WireRequest::Deliver { event } => {
            if event.body.guild_id != guild_id {
                return (WireResponse::GuildMismatch, false);
            }
            if let Some(message) = membership_gate(store, guild_id, state, peer) {
                return (WireResponse::Error { message }, false);
            }
            // Content delivery is channel-scoped (Q1b): the event's author must
            // hold `VIEW_CHANNEL` on the channel they wrote into, and the local
            // identity must be able to view it too. Structural events carry no
            // channel and pass. The role half still runs again inside
            // `validate_import`, where it is evaluated at the event's position.
            if let Some(message) = deliver_channel_gate(store, guild_id, &event) {
                return (WireResponse::Error { message }, false);
            }
            if let Some(local_author) = state.local_author
                && let Some(message) = receiver_channel_gate(store, guild_id, local_author, &event)
            {
                return (WireResponse::Error { message }, false);
            }
            match import_and_announce(
                swarm,
                state,
                store,
                event_tx,
                guild_id,
                event,
                Some(*peer),
                true,
            ) {
                // Ok includes duplicates: delivery is idempotent.
                Ok(_) => (WireResponse::Ack, false),
                // Tell the sender the event was rejected so it can resync
                // from the peer that actually has it, instead of assuming the
                // message landed.
                Err(message) => (WireResponse::Error { message }, false),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
/// Wrap a response in a compressed transport frame when the profile is on and
/// the payload is worth compressing.
///
/// The wrapper is additive and only used by `/ovvc/5` peers, so a default
/// node returns the response untouched.
fn wrap_response(response: WireResponse, profile: Option<LowBandwidthTransport>) -> WireResponse {
    if !profile.is_some_and(|profile| profile.compress) {
        return response;
    }
    if matches!(response, WireResponse::Compressed { .. }) {
        return response;
    }
    let Ok(bytes) = postcard::to_allocvec(&response) else {
        return response;
    };
    let Some(frame) = crate::frame::compress(&bytes) else {
        return response;
    };
    WireResponse::Compressed {
        algorithm: frame.algorithm,
        original_len: frame.original_len,
        payload: frame.payload,
    }
}

/// Unwrap one compressed response, refusing a corrupt frame instead of
/// panicking or handing a partial value to the caller.
fn unwrap_response(response: WireResponse) -> std::result::Result<WireResponse, String> {
    let WireResponse::Compressed {
        algorithm,
        original_len,
        payload,
    } = response
    else {
        return Ok(response);
    };
    let frame = crate::frame::CompressedFrame {
        algorithm,
        original_len,
        payload,
    };
    let bytes = crate::frame::decompress(&frame).map_err(|error| error.to_string())?;
    let inner: WireResponse =
        postcard::from_bytes(&bytes).map_err(|_| "compressed frame payload did not decode")?;
    if matches!(inner, WireResponse::Compressed { .. }) {
        return Err("compressed frame must not nest another compressed frame".to_string());
    }
    Ok(inner)
}

#[allow(clippy::too_many_arguments)]
fn handle_response(
    swarm: &mut Swarm<Behaviour>,
    store: &SharedStorage,
    event_tx: &mpsc::UnboundedSender<NodeEvent>,
    guild_id: GuildId,
    state: &mut NodeState,
    connection_id: ConnectionId,
    request_id: OutboundRequestId,
    peer: PeerId,
    response: WireResponse,
) {
    state.hello_in_flight.remove(&request_id);
    let pending = state.pending_sync.remove(&request_id);
    let delivered = state.deliveries.remove(&request_id);
    let fetching = state.fetch_blobs.remove(&request_id);
    let response = match unwrap_response(response) {
        Ok(response) => response,
        Err(message) => {
            let _ = event_tx.send(NodeEvent::Error(format!(
                "refused compressed response from {peer}: {message}"
            )));
            // The request is complete, so it will not time out and retry on
            // its own. Release each in-flight entry and schedule the same
            // retry path a transport failure uses, or one bad frame would
            // block this peer's sync forever.
            if let Some(pending) = pending {
                schedule_sync_retry(state, peer, pending.cursor, pending.page);
            } else if let Some((peer, event, attempts)) = delivered {
                schedule_delivery_retry(state, peer, event, attempts);
            } else if let Some(pending) = fetching {
                retry_blob_or_fail(swarm, state, pending, message);
            }
            return;
        }
    };

    match response {
        WireResponse::Hello {
            guild_id: peer_guild,
            listen_addrs,
        } => {
            if peer_guild != guild_id {
                // The responder served another guild on the address this
                // connection reached. Its announced listen addresses are its
                // own ports, so they are all wrong for this guild, and so is
                // the address the connection was opened to. Set those aside and
                // try the peer's other addresses shortly; the peer itself is
                // not refused, because the same daemon may serve this guild on
                // a different port.
                let mut wrong = parse_addrs(&listen_addrs);
                if let Some(address) = state.connection_addrs.get(&connection_id).cloned() {
                    wrong.push(address);
                }
                mark_wrong_guild(state, peer, wrong);
                trace_net!(
                    "[{}] hello from {peer} answered guild {peer_guild}, this node serves {guild_id}",
                    state.tag
                );
                // Discovery finds every ovvc node on the LAN, not only the ones
                // in this guild, so a mismatch is routine and cannot be fixed
                // from the frontend. Only a peer this node was explicitly told
                // to reach, and that has never proved this guild, is worth
                // showing: that is a wrong invite or dial address, and the user
                // can correct it.
                if state.wanted.contains(&peer) && !state.peer_guilds.contains_key(&peer) {
                    let _ = event_tx.send(NodeEvent::Error(format!(
                        "{peer} serves a different commune at that address; trying its other addresses"
                    )));
                }
                let _ = swarm.close_connection(connection_id);
                schedule_mismatch_retry(state, peer);
                return;
            }
            state.peer_guilds.insert(peer, peer_guild);
            state
                .proven_connections
                .entry(peer)
                .or_default()
                .insert(connection_id);
            // The responder processed our Hello, and every Hello this node
            // sends carries its admission proof when it has one. Mark the
            // proof as delivered only now, not when the request is written: a
            // request lost to a closed connection was never seen by the peer,
            // and that peer would keep refusing our `Sync`.
            if state.admission_proof.is_some() {
                state.admission_announced.insert(peer);
            }
            state.rejected.remove(&peer);
            state.mismatch_retry.remove(&peer);
            state.wanted.insert(peer);
            state.reconnect_at.remove(&peer);
            state.reconnect_attempts.remove(&peer);
            // A completed Hello is the signal that a peer is healthy, so its
            // reconnect backoff starts fresh.
            state.hello_attempts.remove(&peer);
            // The response is the responder's own account of where it listens,
            // so it replaces the addresses remembered from before. A reconnect
            // after the responder restarts must dial the new ports, not a full
            // list of the old ones.
            //
            // The address that completed Hello is kept outside the announced
            // cap. `replace_known_addrs` removes every old known address (and
            // its Kademlia entry) that is not in the new set, and the
            // responder may not announce the exact port or interface this
            // connection reached (NAT, a relay, a single-interface listener).
            // It must survive even when the peer announced a full list of
            // higher-ranked addresses.
            let proving = state.connection_addrs.get(&connection_id).cloned();
            replace_known_addrs(swarm, state, peer, parse_addrs(&listen_addrs), proving);
            if !state.bootstrapped {
                state.bootstrapped = true;
                let _ = swarm.behaviour_mut().kad.bootstrap();
            }
            state.announce_pending = true;
            if !sync_in_flight(state, &peer) {
                start_sync(swarm, state, guild_id, &peer, SyncCursor::start(), 0);
            }
        }
        WireResponse::Events {
            events,
            more,
            next: server_next,
        } => {
            let Some(pending) = pending else {
                // A late page from a walk we already gave up on.
                return;
            };
            let mut cursor = pending.cursor;
            let mut usable = 0u32;
            let mut blocked = false;
            // One lock for the whole page. The store batches a page's log
            // fsync and its guild+meta transactions internally, so importing
            // the page does not interleave a commit per event with the event
            // loop. The lock is released after the page-boundary settle below.
            let mut store = store
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for event in events {
                if event.body.guild_id != guild_id {
                    let _ = event_tx.send(NodeEvent::Error(format!(
                        "ignored event for a different commune from {peer}"
                    )));
                    continue;
                }
                let event_next = match SyncCursor::after(&event) {
                    Ok(next) => next,
                    Err(error) => {
                        let _ = event_tx.send(NodeEvent::Error(format!(
                            "ignored malformed event from {peer}: {error}"
                        )));
                        continue;
                    }
                };
                let Ok(event_id) = event.id() else {
                    // `SyncCursor::after` already rejects undecodable events,
                    // so this is unreachable in practice.
                    continue;
                };
                // A store that joined through an invite is pinned to that
                // invite's founder. The first `GuildCreated` is what claims a
                // guild id, so a different author here is a takeover attempt.
                let invited_founder_mismatch = state.expected_founder.is_some_and(|founder| {
                    matches!(&event.body.kind, EventKind::GuildCreated { .. })
                        && event.body.author != founder
                });
                let outcome = if invited_founder_mismatch {
                    let _ = event_tx.send(NodeEvent::Error(
                        "rejected event: guild founder does not match the invite".to_string(),
                    ));
                    Err(())
                } else {
                    match store.import_event(event.clone()) {
                        Ok(imported) => {
                            if imported {
                                let _ = event_tx.send(NodeEvent::Event(event.clone()));
                            }
                            Ok(imported)
                        }
                        Err(error) => {
                            let _ = event_tx.send(NodeEvent::Error(format!(
                                "rejected event from {peer}: {error}"
                            )));
                            Err(())
                        }
                    }
                };
                match outcome {
                    Ok(_) => {
                        state.sync_rejects.remove(&event_id);
                        cursor = event_next;
                        usable += 1;
                    }
                    Err(()) => {
                        let attempts = state.sync_rejects.entry(event_id).or_insert(0);
                        *attempts = attempts.saturating_add(1);
                        if *attempts >= SYNC_REJECT_MAX_ATTEMPTS {
                            // The store keeps refusing this event. Holding the
                            // cursor here would block every later event from
                            // this peer, so skip it having reported each
                            // attempt. A later resync can still re-fetch it.
                            state.sync_rejects.remove(&event_id);
                            cursor = event_next;
                            usable += 1;
                        } else {
                            // Do not advance past an event the store refused:
                            // the rejection may be transient, and the retry
                            // must offer it again.
                            blocked = true;
                            break;
                        }
                    }
                }
            }
            // The page is a durability boundary. Settle any batch the store is
            // still holding before the cursor moves past it; reading the clock
            // is an ordinary store call and the store commits an open import
            // page before answering one.
            let _ = store.guild_lamport(guild_id);
            drop(store);

            // The responder may have examined events it did not return because
            // the requester may not view their channel. `next` carries that
            // progress so a page with no visible event cannot stall the walk.
            // A blocked import keeps the local cursor: the refused event must
            // be offered again, and jumping over it would lose it.
            if !blocked
                && let Some(server_next) = server_next
                && cursor_is_before(&cursor, &server_next)
            {
                cursor = server_next;
            }
            let advanced = cursor != pending.cursor;

            if usable > 0 {
                trace_net!(
                    "[{}] imported {usable} events from {peer} (page {}), forwarded none: resync covers other peers",
                    state.tag,
                    pending.page
                );
            }

            if usable > 0 && !blocked {
                state.sync_attempts.remove(&peer);
            }

            if blocked {
                // Resume from the last accepted event so the refused one is
                // retried instead of being left behind the cursor.
                schedule_sync_retry(state, peer, cursor, pending.page);
            } else if more {
                if usable == 0 && !advanced {
                    // The peer claims more but sent nothing we can advance
                    // past. Retry the same cursor later instead of spinning.
                    schedule_sync_retry(state, peer, pending.cursor, pending.page);
                } else if pending.page + 1 >= SYNC_MAX_PAGES {
                    // Safety valve: pause a walk that is taking a very long
                    // time, then continue from where it stopped. Restarting
                    // from zero (as this used to) means a history larger than
                    // the page budget never finishes syncing at all.
                    schedule_sync_retry(state, peer, cursor, 0);
                } else if !sync_in_flight(state, &peer) {
                    start_sync(swarm, state, guild_id, &peer, cursor, pending.page + 1);
                }
            } else {
                state.sync_heads.insert(peer, cursor);
                state.sync_retry.remove(&peer);
                state.sync_attempts.remove(&peer);
                state.synced.insert(peer);
                let _ = event_tx.send(NodeEvent::Synced(peer));
            }
        }
        WireResponse::Blob {
            hash,
            offset,
            total,
            data,
        } => {
            let Some(mut pending) = fetching else {
                // A late chunk from a fetch whose caller went away.
                return;
            };
            if let Some(message) = blob_response_problem(&pending, hash, offset, total, &data) {
                retry_blob_or_fail(swarm, state, pending, message);
                return;
            }
            pending.total = Some(total);
            pending.data.extend_from_slice(&data);
            if pending.data.len() as u64 == total {
                if hash_bytes(&pending.data) != hash {
                    retry_blob_or_fail(
                        swarm,
                        state,
                        pending,
                        "blob contents do not match its hash".to_string(),
                    );
                    return;
                }
                if let Err(error) = store
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .put_blob(hash, &pending.data)
                {
                    let _ = event_tx.send(NodeEvent::Error(format!(
                        "fetched blob {hash} could not be cached: {error}"
                    )));
                }
                let _ = pending.reply.send(Ok(pending.data));
                return;
            }
            // More to come. Request the next chunk from the same peer: it
            // proved it has the blob, and switching peers mid-download would
            // only make partial progress harder to reason about.
            pending.offset = pending.data.len() as u64;
            let request = WireRequest::Blob {
                hash,
                offset: pending.offset,
            };
            let request_id = swarm
                .behaviour_mut()
                .rr
                .send_request(&pending.peer, request);
            state.fetch_blobs.insert(request_id, pending);
        }
        WireResponse::Ack => {}
        WireResponse::GuildMismatch => {
            // A guild mismatch names the connection, not the request, so a blob
            // fetch in flight over it is moved to another peer.
            let retried_blob = fetching.is_some();
            if let Some(pending) = fetching {
                retry_blob_or_fail(swarm, state, pending, "guild mismatch".to_string());
            }
            show_guild_mismatch(state, event_tx, &peer, retried_blob);
            quarantine_guild_mismatch(swarm, state, connection_id, peer, pending, delivered);
        }
        // `unwrap_response` refuses a nested wrapper and decodes the inner
        // value before this match, so this arm is unreachable by construction.
        WireResponse::Compressed { .. } => {}
        WireResponse::Error { message } => {
            let mut retried_blob = false;
            if let Some(mut pending) = fetching {
                match next_blob_request(swarm, state, &mut pending) {
                    Some(request_id) => {
                        state.fetch_blobs.insert(request_id, pending);
                        retried_blob = true;
                    }
                    None => {
                        let _ = pending.reply.send(Err(message.clone()));
                    }
                }
            }
            // A retried blob fetch is a normal miss, not a guild-level fault,
            // so it must not reach the daemon as an error line. The same goes
            // for a guild mismatch: one daemon serves every guild it hosts
            // from a single peer id, request-response may route a request over
            // any connection to that peer, and this one reached a port of
            // another guild. The request is retried over the peer's other
            // addresses, so the refusal belongs in the trace, not in a banner
            // the user can do nothing about.
            //
            // A peer older than the typed `GuildMismatch` still reports this as
            // text, so the sentinel stays accepted for compatibility. Our own
            // nodes send the typed refusal and never depend on this match.
            let guild_mismatch = message.contains("guild mismatch");
            let worth_showing = !retried_blob
                && (!guild_mismatch
                    || (state.wanted.contains(&peer) && !state.peer_guilds.contains_key(&peer)));
            if worth_showing {
                let _ = event_tx.send(NodeEvent::Error(format!("{peer}: {message}")));
            }
            if guild_mismatch {
                quarantine_guild_mismatch(swarm, state, connection_id, peer, pending, delivered);
            } else if let Some(pending) = pending {
                schedule_sync_retry(state, peer, pending.cursor, pending.page);
            } else if let Some(delivery) = delivered {
                let (delivered_peer, event, attempts) = delivery;
                schedule_delivery_retry(state, delivered_peer, event, attempts);
            }
        }
    }
}

/// Send a node-level error for a refusal the user may be able to act on.
///
/// A mismatch on a peer the user explicitly asked for, which has never proved
/// this guild, is a wrong invite or dial address. Everything else is routine
/// discovery noise and stays in the trace.
fn show_guild_mismatch(
    state: &NodeState,
    event_tx: &mpsc::UnboundedSender<NodeEvent>,
    peer: &PeerId,
    retried_blob: bool,
) {
    if !retried_blob && state.wanted.contains(peer) && !state.peer_guilds.contains_key(peer) {
        let _ = event_tx.send(NodeEvent::Error(format!("{peer}: guild mismatch")));
    }
}

/// Set the refusing address aside and retry the request through the normal
/// path.
///
/// The connection this request travelled over reached a node of another guild,
/// which means the address behind it is one this guild does not answer on. Set
/// that address aside and close only this connection: the peer may hold a good
/// one too. Retrying the same address cannot work, but the peer's other
/// addresses may.
fn quarantine_guild_mismatch(
    swarm: &mut Swarm<Behaviour>,
    state: &mut NodeState,
    connection_id: ConnectionId,
    peer: PeerId,
    pending: Option<PendingSync>,
    delivered: Option<(PeerId, SignedEvent, u32)>,
) {
    let address = state.connection_addrs.get(&connection_id).cloned();
    trace_net!(
        "[{}] {peer} answered guild mismatch over {address:?}",
        state.tag
    );
    if let Some(address) = address {
        mark_wrong_guild(state, peer, [address]);
    }
    let _ = swarm.close_connection(connection_id);
    state.sync_retry.remove(&peer);
    match (pending, delivered) {
        (Some(pending), _) => schedule_sync_retry(state, peer, pending.cursor, pending.page),
        (None, Some((delivered_peer, event, attempts))) => {
            schedule_delivery_retry(state, delivered_peer, event, attempts)
        }
        (None, None) => schedule_mismatch_retry(state, peer),
    }
}

/// Continue a blob fetch on another peer, or report the failure to the caller
/// when every candidate has been tried.
///
/// An integrity failure (a chunk outside the request, a changed size, or bytes
/// that do not hash to the attachment id) says this peer is buggy or hostile,
/// not that the blob is unavailable. Moving to the next peer keeps one bad
/// source from denying a fetch the rest of the guild could serve.
fn retry_blob_or_fail(
    swarm: &mut Swarm<Behaviour>,
    state: &mut NodeState,
    mut pending: PendingBlob,
    message: String,
) {
    match next_blob_request(swarm, state, &mut pending) {
        Some(request_id) => {
            state.fetch_blobs.insert(request_id, pending);
        }
        None => {
            let _ = pending.reply.send(Err(message));
        }
    }
}

fn handle_kad_event(
    swarm: &mut Swarm<Behaviour>,
    event_tx: &mpsc::UnboundedSender<NodeEvent>,
    state: &mut NodeState,
    event: kad::Event,
) {
    let kad::Event::OutboundQueryProgressed { id, result, .. } = event else {
        return;
    };

    match result {
        kad::QueryResult::GetRecord(Ok(kad::GetRecordOk::FoundRecord(peer_record))) => {
            let Some(author) = state.lookups.remove(&id) else {
                return;
            };
            let announcement = match Announcement::decode(&peer_record.record.value) {
                Ok(announcement) => announcement,
                Err(error) => {
                    let _ = event_tx.send(NodeEvent::LookupFailed {
                        author,
                        reason: format!("invalid announcement: {error}"),
                    });
                    return;
                }
            };
            if let Err(error) = announcement.verify(author) {
                let _ = event_tx.send(NodeEvent::LookupFailed {
                    author,
                    reason: format!("unverifiable announcement: {error}"),
                });
                return;
            }
            let Some(peer) = peer_id_for_author(author) else {
                let _ = event_tx.send(NodeEvent::LookupFailed {
                    author,
                    reason: "author key is not a valid peer identity".to_string(),
                });
                return;
            };
            let addresses = parse_dialable(&announcement.body.addresses);
            let _ = dial_peer_addrs(swarm, state, peer, addresses.iter().cloned(), false, false);
            let _ = event_tx.send(NodeEvent::PeerFound { author, addresses });
        }
        kad::QueryResult::GetRecord(Ok(kad::GetRecordOk::FinishedWithNoAdditionalRecord {
            ..
        })) => {
            if let Some(author) = state.lookups.remove(&id) {
                let _ = event_tx.send(NodeEvent::LookupFailed {
                    author,
                    reason: "no announcement found".to_string(),
                });
            }
        }
        kad::QueryResult::GetRecord(Err(error)) => {
            if let Some(author) = state.lookups.remove(&id) {
                let _ = event_tx.send(NodeEvent::LookupFailed {
                    author,
                    reason: error.to_string(),
                });
            }
        }
        kad::QueryResult::PutRecord(Err(error)) => {
            let _ = event_tx.send(NodeEvent::Error(format!(
                "publishing peer announcement failed: {error}"
            )));
        }
        _ => {}
    }
}

fn record_key_for_author(author: AuthorId) -> kad::RecordKey {
    kad::RecordKey::new(author.as_bytes())
}

fn publish_announcement(
    swarm: &mut Swarm<Behaviour>,
    author: &Identity,
    listen_addrs: &HashSet<Multiaddr>,
    state: &NodeState,
) -> bool {
    // A connected peer is not enough: it only counts once Hello has shown that
    // it serves this guild. An unverified peer has no routing entry, so a put
    // here would query nobody and report QuorumFailed to the frontend, which
    // reads as a fault on a machine that is simply alone.
    if state.peer_guilds.is_empty() {
        return false;
    }
    let external: HashSet<String> = swarm
        .external_addresses()
        .map(ToString::to_string)
        .collect();
    let mut addresses: Vec<String> = listen_addrs.iter().map(ToString::to_string).collect();
    addresses.extend(external.iter().cloned());
    addresses = ranked_addresses(addresses, &external);
    if addresses.is_empty() {
        return false;
    }

    let Ok(announcement) = Announcement::sign(author, addresses, ANNOUNCE_TTL_SECS) else {
        return false;
    };
    let Ok(value) = announcement.encode() else {
        return false;
    };
    let mut record = kad::Record::new(record_key_for_author(author.author_id()), value);
    record.expires = Some(Instant::now() + Duration::from_secs(ANNOUNCE_TTL_SECS));
    swarm
        .behaviour_mut()
        .kad
        .put_record(record, kad::Quorum::One)
        .is_ok()
}

fn parse_dialable(values: &[String]) -> Vec<Multiaddr> {
    let mut seen = HashSet::new();
    let mut scored: Vec<(i32, Multiaddr)> = values
        .iter()
        .filter_map(|address| address.parse::<Multiaddr>().ok())
        .filter(is_dialable_addr)
        .filter(|address| seen.insert(address.to_string()))
        .map(|address| (address_score(&address, false), address))
        .collect();
    scored.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| left.1.to_string().cmp(&right.1.to_string()))
    });
    scored
        .into_iter()
        .take(MAX_ANNOUNCED_ADDRESSES)
        .map(|(_, address)| address)
        .collect()
}

/// Parse the addresses a Hello announced.
///
/// No cap is applied here. A peer can put junk or unusable addresses in the
/// first entries and a real listener last, so filtering must happen before
/// truncation: `replace_known_addrs` filters, dedupes, ranks and only then
/// truncates to `MAX_ANNOUNCED_ADDRESSES`, and `dial_peer_addrs` does the same
/// for dial candidates.
fn parse_addrs(values: &[String]) -> Vec<Multiaddr> {
    values
        .iter()
        .filter_map(|address| address.parse::<Multiaddr>().ok())
        .collect()
}

/// Stop treating a peer as a guild member until `HELLO_FAILURE_COOLDOWN` has
/// passed. It never answered the handshake or does not speak this protocol, so
/// a reconnect can only fail again for a while. This short cooldown is not the
/// guild-mismatch quarantine: a timeout does not identify the guild the
/// address serves. Guild mismatches are not handled here: one daemon can serve
/// several guilds from one peer id, and only the address that refused is at
/// fault. See `mark_wrong_guild`.
///
/// The peer itself and its addresses are kept. One daemon serves every guild
/// from one peer id on its own port, so an address that timed out says nothing
/// about the peer's other ports. Dropping `wanted` and `known_addrs` here took
/// a healthy port out of the automatic redial loop until mDNS happened to find
/// the peer again, and an explicitly wanted peer never came back at all. The
/// cooldown only postpones the next automatic dial: discovery may still try
/// another port immediately, and `due_redials` resumes from `known_addrs` when
/// `reconnect_at` arrives.
fn reject_peer(state: &mut NodeState, peer: PeerId) {
    state.peer_guilds.remove(&peer);
    state.proven_connections.remove(&peer);
    state.admitted_peers.remove(&peer);
    state.admission_announced.remove(&peer);
    state.mismatch_retry.remove(&peer);
    let until = Instant::now() + HELLO_FAILURE_COOLDOWN;
    state.rejected.insert(peer, until);
    state.reconnect_at.insert(peer, until);
}

/// Reject a peer that never proved this guild, unless another connection has
/// already proved it.
///
/// Proof is peer-wide, so a failure on one address must not discard the guild
/// state of a healthy connection on another port of the same peer id.
fn reject_peer_unless_proven(state: &mut NodeState, peer: PeerId) {
    if !state.peer_guilds.contains_key(&peer) {
        reject_peer(state, peer);
    }
}

/// Remember that these addresses belong to a node of another guild.
///
/// Called with what the peer said about itself (its own listening addresses)
/// as well as, where it is known, the address the refusing connection reached.
/// Records expire after `MISMATCH_QUARANTINE`: a port that serves another guild
/// today may serve this one after a configuration change, and a peer that is
/// later invited here must not be blocked for good.
fn mark_wrong_guild(
    state: &mut NodeState,
    peer: PeerId,
    addresses: impl IntoIterator<Item = Multiaddr>,
) {
    let now = Instant::now();
    let until = now + MISMATCH_QUARANTINE;
    let records = state.wrong_guild_addrs.entry(peer).or_default();
    records.retain(|(_, expiry)| now < *expiry);
    for address in addresses {
        let address = without_peer(&address);
        if address.is_empty() {
            continue;
        }
        if let Some(record) = records.iter_mut().find(|(known, _)| *known == address) {
            record.1 = until;
        } else if records.len() < MAX_WRONG_GUILD_ADDRS {
            records.push((address, until));
        }
    }
}

/// Whether this exact address recently answered for another guild, pruning
/// expired records on the way through.
fn wrong_guild_at(state: &mut NodeState, peer: PeerId, address: &Multiaddr) -> bool {
    let now = Instant::now();
    let mut empty = false;
    let found = match state.wrong_guild_addrs.get_mut(&peer) {
        Some(records) => {
            records.retain(|(_, until)| now < *until);
            empty = records.is_empty();
            records.iter().any(|(known, _)| known == address)
        }
        None => false,
    };
    if empty {
        state.wrong_guild_addrs.remove(&peer);
    }
    found
}

/// Arrange one more attempt at a peer that answered from another guild's
/// address. The delay lets the refused connection close first, so the redial
/// is not rejected as still connected.
fn schedule_mismatch_retry(state: &mut NodeState, peer: PeerId) {
    if state.known_addrs.get(&peer).is_none_or(Vec::is_empty) {
        // Nothing known to try, and discovery will call `dial_peer_addrs` by
        // itself when it learns something new.
        return;
    }
    state
        .mismatch_retry
        .entry(peer)
        .or_insert_with(|| (Instant::now() + RECONNECT_MIN, 0));
}

/// Replace a peer's remembered addresses with the listening addresses it
/// announced over a connection that completed Hello.
///
/// A Hello comes from the peer itself and names its current listeners, so at
/// the moment it is accepted it replaces everything learned earlier. That
/// matters most after a restart: a node that listens on an ephemeral port
/// comes back on a new one, and the addresses remembered from before the
/// restart are dead. Kept alongside the new ones they fill the capped list and
/// become the only thing a reconnect has to dial, which is how a restarted
/// machine ended up unreachable while mDNS kept finding it. The replaced
/// addresses leave the routing table too, or every DHT query would keep
/// dialling them.
///
/// The replacement is not permanent, and it is not a promise that the list
/// stays equal to the Hello's announcement. Discovery and DHT announcements
/// merge addresses back in through `dial_peer_addrs`, which appends to this
/// list and re-adds them to the routing table. That is deliberate: a completed
/// Hello is the best evidence of where the peer listens now, but another
/// source may know a path the Hello did not announce, such as a newly opened
/// relay. A stale or newly learned address can therefore reappear after the
/// Hello and remain until the next completed Hello replaces the list again.
///
/// `proving` is the address of the connection that completed Hello. It is
/// kept outside the announced cap and placed at the front: the peer may
/// announce eight higher-ranked addresses, and the path that actually worked
/// must not then be the one truncated away. This is what makes the
/// proving-address invariant absolute instead of merely likely.
fn replace_known_addrs(
    swarm: &mut Swarm<Behaviour>,
    state: &mut NodeState,
    peer: PeerId,
    announced: impl IntoIterator<Item = Multiaddr>,
    proving: Option<Multiaddr>,
) {
    let allow_local = state.allow_local_addresses;
    // The proving address is the remote address of a connection that actually
    // completed, not a value taken from a Hello, mDNS or DHT record. A peer
    // cannot choose it the way it chooses an announced multiaddr, so it is
    // trusted for the class check like a configured dial: only a structurally
    // dialable address is kept, without the own-host refusal. It is still
    // stripped of `/p2p/<peer>`, deduped and kept outside the announced cap.
    let proving = proving
        .map(|address| without_peer(&address))
        .filter(|address| !address.is_empty() && is_dialable_addr(address));
    let mut seen = HashSet::new();
    let mut fresh: Vec<Multiaddr> = announced
        .into_iter()
        .map(|address| without_peer(&address))
        .filter(|address| !address.is_empty() && address_allowed(address, allow_local))
        .filter(|address| proving.as_ref() != Some(address))
        .filter(|address| seen.insert(address.clone()))
        .collect();
    if fresh.is_empty() && proving.is_none() {
        // Nothing usable was announced (a wildcard-only listener, say).
        // Dropping the old list on that evidence would leave no way back.
        return;
    }
    fresh.sort_by(|left, right| {
        address_score(right, false)
            .cmp(&address_score(left, false))
            .then_with(|| left.to_string().cmp(&right.to_string()))
    });
    fresh.truncate(MAX_ANNOUNCED_ADDRESSES);
    if let Some(proving) = proving {
        fresh.insert(0, proving);
    }
    let old = state
        .known_addrs
        .insert(peer, fresh.clone())
        .unwrap_or_default();
    for address in old {
        if !fresh.contains(&address) {
            swarm.behaviour_mut().kad.remove_address(&peer, &address);
        }
    }
    for address in &fresh {
        add_routing_address(swarm, &state.tag, peer, address);
    }
}

/// Record a peer's addresses and, if that peer is not already connected or
/// being dialed, open exactly one connection to it.
///
/// Every dial in the node goes through here. The previous code dialed each
/// address directly, which meant a peer's Identify event (received over an
/// existing connection) opened a new connection for every advertised address;
/// each of those produced another Identify event, doubling the connection
/// count each generation until the process ran out of file descriptors.
///
/// `trusted` marks invite-derived `config.dial` addresses: they are
/// user/founder-authorised, so the address-class policy is not applied and a
/// loopback target still works. Every discovery, DHT, Identify and mDNS source
/// passes `false`, so it cannot make this node dial an own-host service.
fn dial_peer_addrs(
    swarm: &mut Swarm<Behaviour>,
    state: &mut NodeState,
    peer: PeerId,
    addresses: impl IntoIterator<Item = Multiaddr>,
    wanted: bool,
    trusted: bool,
) -> Option<String> {
    let now = Instant::now();
    if let Some(until) = state.rejected.get(&peer).copied() {
        if now < until && !state.wanted.contains(&peer) {
            trace_net!(
                "[{}] dial {peer} skipped: quarantined after a failed handshake",
                state.tag
            );
            return None;
        }
        if now >= until {
            state.rejected.remove(&peer);
        }
    }
    // The cooldown is keyed per address, so every peer ever dialled leaves an
    // entry behind. One is useless once the cooldown has passed, and the map is
    // swept here to keep a long-running daemon from remembering thousands of
    // addresses from peers that are long gone.
    if state.dialled_at.len() > 64 {
        state
            .dialled_at
            .retain(|_, at| now.duration_since(*at) < DISCOVERY_DIAL_COOLDOWN * 30);
    }
    // A discovery source that keeps reporting the same address must not become
    // a dial storm. The cooldown is per address, not per peer: one daemon
    // advertises a different port for each guild it hosts under the same peer
    // id, and each port has to be tried once when it is first discovered. It
    // applies to wanted peers too: their redials are already spaced by
    // `reconnect_at` (never under three seconds), so the cooldown never delays
    // a healthy reconnect.
    let own: HashSet<Multiaddr> = swarm
        .listeners()
        .chain(swarm.external_addresses())
        .cloned()
        .collect();
    let allow_local = state.allow_local_addresses;
    let mut seen = HashSet::new();
    let mut candidates: Vec<Multiaddr> = Vec::new();
    let mut wrong_guild = 0usize;
    for address in addresses {
        let address = without_peer(&address);
        if address.is_empty() {
            continue;
        }
        if !trusted && !address_allowed(&address, allow_local) {
            // An untrusted source announced this address. Private/link-local
            // peers pass; a DNS name is always refused because it can resolve
            // anywhere; an own-host target is refused unless
            // OVVC_NET_ALLOW_LOCAL is set. Trace only, so a chatty discovery
            // source cannot flood the log.
            let reason = if is_dns_name(&address) {
                "DNS name"
            } else {
                "own-host target"
            };
            trace_net!(
                "[{}] dial {peer} at {address} refused: {reason} not allowed from an untrusted source",
                state.tag
            );
            continue;
        }
        if own.contains(&address) || !seen.insert(address.clone()) {
            continue;
        }
        if wrong_guild_at(state, peer, &address) {
            // This port answered for another guild the last time it was tried.
            // The daemon behind the peer id may still serve this guild on a
            // different port, so the rest of the addresses stay in play.
            trace_net!(
                "[{}] dial {peer} at {address} skipped: that address serves another guild",
                state.tag
            );
            wrong_guild += 1;
            continue;
        }
        if state
            .dialled_at
            .get(&(peer, address.clone()))
            .is_some_and(|at| now.duration_since(*at) < DISCOVERY_DIAL_COOLDOWN)
        {
            trace_net!(
                "[{}] dial {peer} at {address} skipped: inside the discovery cooldown",
                state.tag
            );
            continue;
        }
        candidates.push(address);
        // Rank before truncating, so a long tail of Docker or loopback
        // addresses cannot push the one routable address out of the list.
        if candidates.len() >= MAX_ANNOUNCED_ADDRESSES * 8 {
            break;
        }
    }
    candidates.sort_by(|left, right| {
        address_score(right, false)
            .cmp(&address_score(left, false))
            .then_with(|| left.to_string().cmp(&right.to_string()))
    });
    candidates.truncate(MAX_ANNOUNCED_ADDRESSES);
    // Only a peer that completed Hello belongs in the routing table. Adding
    // any address that merely got dialled is what let a refused peer be
    // redialled by every subsequent DHT query.
    if state.peer_guilds.contains_key(&peer) {
        for address in &candidates {
            add_routing_address(swarm, &state.tag, peer, address);
        }
    }
    if wanted {
        state.wanted.insert(peer);
    }
    if !candidates.is_empty() {
        // Keep every address we have ever been told about. A reconnect may
        // need a different one than the dial that originally worked.
        let known = state.known_addrs.entry(peer).or_default();
        for address in &candidates {
            if !known.contains(address) && known.len() < MAX_ANNOUNCED_ADDRESSES {
                known.push(address.clone());
            }
        }
    }
    if candidates.is_empty() {
        // Filtering can legitimately leave nothing (a QUIC-only peer, a
        // wildcard listen address, or only addresses that served another
        // guild). For a peer we are meant to stay connected to, that must not
        // be silent: schedule a retry and report it, or the peer would never be
        // revisited.
        if state.wanted.contains(&peer) && !swarm.is_connected(&peer) {
            state
                .reconnect_at
                .entry(peer)
                .or_insert(Instant::now() + RECONNECT_MIN);
            if wrong_guild > 0 {
                return Some(format!(
                    "no address for {peer} answers for this commune yet; waiting for discovery"
                ));
            }
            return Some(format!("no dialable address for {peer}"));
        }
        return None;
    }
    if swarm.is_connected(&peer) {
        return None;
    }
    trace_net!("[{}] dialling {peer} at {candidates:?}", state.tag);
    for address in &candidates {
        state
            .dialled_at
            .insert((peer, address.clone()), Instant::now());
    }
    match swarm.dial(
        DialOpts::peer_id(peer)
            .addresses(candidates)
            .condition(PeerCondition::DisconnectedAndNotDialing)
            .build(),
    ) {
        Ok(()) => None,
        Err(error) => {
            trace_net!("[{}] dial {peer} failed immediately: {error}", state.tag);
            if state.wanted.contains(&peer) {
                state
                    .reconnect_at
                    .entry(peer)
                    .or_insert(Instant::now() + RECONNECT_MIN);
            }
            Some(format!("failed to dial {peer}: {error}"))
        }
    }
}

/// Whether an untrusted source's dial target passes the address-class policy.
///
/// Private and link-local peers are allowed: they are ordinary guild peers on a
/// home or office LAN, and the product's serverless topology runs there. Only
/// own-host targets are denied, so a remote peer cannot make this node dial a
/// service on its own host (the SSRF/port-scan shape). `OVVC_NET_ALLOW_LOCAL`
/// (or an explicitly configured target) admits own-host dialing too, for
/// two-daemon testing on one machine.
///
/// DNS names are not resolved here, so an untrusted source may not supply one:
/// a name is refused before any dial, because the class check cannot see which
/// address it resolves to (an attacker domain can resolve to loopback or a LAN
/// address, and can change between the check and the dial). Refusing is smaller
/// than resolving first and has no TOCTOU window. Explicitly configured
/// targets (`config.dial`, `config.relay`) never reach this function: they are
/// user/founder-authorised and may be any class, including loopback and DNS.
fn address_allowed(address: &Multiaddr, allow_local: bool) -> bool {
    if !is_dialable_addr(address) {
        return false;
    }
    // A peer-supplied name defeats a class check: it can resolve anywhere, and
    // may resolve differently by the time the dial runs. Refuse it outright.
    if is_dns_name(address) {
        return false;
    }
    // Private and link-local peers are the normal LAN case: allow them without
    // the escape hatch.
    if is_private_target(address) {
        return true;
    }
    allow_local || !is_own_host_target(address)
}

/// Whether the address names its host by DNS instead of an IP literal.
fn is_dns_name(address: &Multiaddr) -> bool {
    address.iter().any(|protocol| {
        matches!(
            protocol,
            Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_)
        )
    })
}

/// Whether an address names this host itself: loopback, unspecified, their
/// IPv4-mapped forms, or the obvious `localhost` DNS spellings.
///
/// These are the SSRF-shaped targets a remote peer must not be able to make
/// this node dial. They are still dialable when explicitly configured or when
/// `OVVC_NET_ALLOW_LOCAL` is set.
fn is_own_host_target(address: &Multiaddr) -> bool {
    for protocol in address.iter() {
        match protocol {
            Protocol::Ip4(ip) => {
                if ip.is_loopback() || ip.is_unspecified() {
                    return true;
                }
            }
            Protocol::Ip6(ip) => {
                if let Some(mapped) = ip.to_ipv4_mapped() {
                    if mapped.is_loopback() || mapped.is_unspecified() {
                        return true;
                    }
                } else if ip.is_loopback() || ip.is_unspecified() {
                    return true;
                }
            }
            Protocol::Dns(name) | Protocol::Dns4(name) | Protocol::Dns6(name) => {
                // A name that is not resolved here can still be an obvious
                // local alias; refuse the well-known spelling outright.
                if name.eq_ignore_ascii_case("localhost") || name.ends_with(".localhost") {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

/// Whether an address names a private or link-local peer: RFC1918, IPv6 ULA
/// (`fc00::/7`), or link-local (`169.254/16`, `fe80::/10`).
///
/// These are legitimate guild peers on a LAN, not SSRF targets, so the
/// untrusted-source policy allows them.
fn is_private_target(address: &Multiaddr) -> bool {
    for protocol in address.iter() {
        match protocol {
            Protocol::Ip4(ip) => {
                if ip.is_private() || ip.is_link_local() {
                    return true;
                }
            }
            Protocol::Ip6(ip) => {
                if let Some(mapped) = ip.to_ipv4_mapped() {
                    if mapped.is_private() || mapped.is_link_local() {
                        return true;
                    }
                } else if ip.is_unique_local() || ip.is_unicast_link_local() {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}

fn allow_local_addresses_from_env() -> bool {
    std::env::var_os("OVVC_NET_ALLOW_LOCAL").is_some()
}

/// Addresses worth dialing: IP (or DNS name) + TCP.
///
/// Loopback and private addresses are allowed here so same-host and LAN use
/// still work; this only rejects structurally unusable classes (wildcard,
/// multicast, reserved). Link-local is also dropped: `fe80::/10` and
/// `169.254/16` need an interface scope this transport cannot carry, so a dial
/// would fail anyway. The source-aware class policy that actually decides a
/// dial is `address_allowed`: private and link-local peers are allowed, and
/// own-host targets are denied unless configured or `OVVC_NET_ALLOW_LOCAL` is
/// set
fn is_dialable_addr(address: &Multiaddr) -> bool {
    let mut saw_host = false;
    let mut saw_tcp = false;
    for protocol in address.iter() {
        match protocol {
            Protocol::Ip4(ip) => {
                if !is_usable_v4(ip) {
                    return false;
                }
                saw_host = true;
            }
            Protocol::Ip6(ip) => {
                if !is_usable_v6(ip) {
                    return false;
                }
                saw_host = true;
            }
            // Hostnames need the `dns` transport, which is enabled.
            Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_) => saw_host = true,
            Protocol::Tcp(_) => saw_tcp = true,
            // Relay hops are still dialable: the TCP connection goes to the
            // relay, and the circuit is opened from there.
            Protocol::P2p(_) | Protocol::P2pCircuit => {}
            // This transport only speaks TCP; QUIC/WebSocket addresses would
            // just produce dial errors.
            _ => return false,
        }
    }
    saw_host && saw_tcp
}

fn is_usable_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    let unspecified = a == 0;
    let multicast = (224..=239).contains(&a);
    let reserved = a >= 240;
    let link_local = a == 169 && b == 254;
    !(unspecified || multicast || reserved || link_local)
}

fn is_usable_v6(ip: Ipv6Addr) -> bool {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return is_usable_v4(mapped);
    }
    let first = ip.segments()[0];
    let multicast = first & 0xff00 == 0xff00;
    let link_local = first & 0xffc0 == 0xfe80;
    !(ip.is_unspecified() || multicast || link_local)
}

fn add_routing_address(swarm: &mut Swarm<Behaviour>, tag: &str, peer: PeerId, address: &Multiaddr) {
    let address = without_peer(address);
    if address.is_empty() {
        return;
    }
    trace_net!("[{tag}] kad add {peer} {address}");
    swarm.behaviour_mut().kad.add_address(&peer, address);
}

/// The destination peer of an address.
///
/// A relayed address looks like `/ip4/…/tcp/…/p2p/<relay>/p2p-circuit/p2p/<dest>`:
/// the *last* `/p2p` is the peer to dial, the first is the relay. Taking the
/// first one identified the relay as the destination and made relayed peers
/// unreachable.
fn peer_of(address: &Multiaddr) -> Option<PeerId> {
    address
        .iter()
        .filter_map(|protocol| match protocol {
            Protocol::P2p(peer) => Some(peer),
            _ => None,
        })
        .last()
}

/// Strip only a trailing `/p2p/<peer>`.
///
/// The previous version truncated at the first `/p2p`, which turned a relayed
/// address into `/ip4/<relay>` and produced a dial to an address with no
/// port.
fn without_peer(address: &Multiaddr) -> Multiaddr {
    let protocols: Vec<Protocol<'_>> = address.iter().collect();
    if !matches!(protocols.last(), Some(Protocol::P2p(_))) {
        return address.clone();
    }
    let mut out = Multiaddr::empty();
    for protocol in &protocols[..protocols.len() - 1] {
        out.push(protocol.clone());
    }
    out
}

fn tcp_port(address: &Multiaddr) -> Option<u16> {
    address.iter().find_map(|protocol| match protocol {
        Protocol::Tcp(port) => Some(port),
        _ => None,
    })
}

/// Which router mapping protocols the configuration asks for.
///
/// PCP is tried whenever mapping is enabled at all. It is the newer version of
/// the same router service as NAT-PMP, so a router that speaks only PCP still
/// gets a mapping when either legacy option is on.
fn mapping_protocols(enable_upnp: bool, enable_natpmp: bool) -> MappingProtocols {
    MappingProtocols {
        upnp: enable_upnp,
        pcp: enable_upnp || enable_natpmp,
        nat_pmp: enable_natpmp,
        transport: TransportProtocol::Tcp,
    }
}

/// Ask the router for an explicit TCP mapping for one listen port.
///
/// `portmapper` probes every enabled protocol and reports the first external
/// address it obtains, so this replaces both libp2p's UPnP behaviour and the
/// hand-rolled NAT-PMP worker. The `Mapping` is held for as long as the node
/// runs, which keeps the lease renewed; dropping it releases the mapping.
async fn mapping_worker(
    protocols: MappingProtocols,
    port: u16,
    command_tx: mpsc::UnboundedSender<NodeCommand>,
    event_tx: mpsc::UnboundedSender<NodeEvent>,
    mut shutdown: tokio::sync::watch::Receiver<()>,
) {
    loop {
        let mapping = tokio::select! {
            result = map_port(protocols, port, Duration::from_secs(10)) => result,
            _ = shutdown.changed() => return,
        };
        match mapping {
            Ok(mapping) => {
                let address: Multiaddr = format!(
                    "/ip4/{}/tcp/{}",
                    mapping.external.ip(),
                    mapping.external.port()
                )
                .parse()
                .expect("valid mapping multiaddr");
                let _ = command_tx.send(NodeCommand::AddExternalAddr(address));
                // Hold the lease until the node stops, then let it drop.
                let _ = shutdown.changed().await;
                return;
            }
            Err(error) => {
                let _ = event_tx.send(NodeEvent::Error(format!("port mapping failed: {error}")));
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1800)) => {}
            // The node is shutting down; stop holding its channels open.
            _ = shutdown.changed() => return,
        }
    }
}

/// Classify this machine's NAT from the configured STUN observers.
///
/// Best effort: an offline machine, a LAN with no STUN, or one unreachable
/// observer simply leaves the profile unset. The work runs beside the swarm
/// and never blocks startup.
async fn discover_nat(stun_servers: Vec<String>, status: NodeStatus) {
    let mut observers = Vec::new();
    for server in stun_servers {
        if let Ok(addresses) = tokio::net::lookup_host(server.as_str()).await
            && let Some(address) = addresses.into_iter().find(|address| address.is_ipv4())
        {
            observers.push(address);
        }
    }
    if observers.len() < 2 {
        return;
    }
    let Ok(socket) = UdpSocket::bind("0.0.0.0:0").await else {
        return;
    };
    let Ok(observations) = ovvc_nat::observe(&socket, &observers, Duration::from_secs(2)).await
    else {
        return;
    };
    status.set_nat(ovvc_nat::classify(&observations));
}

#[cfg(test)]
mod mapping_tests {
    use super::{NodeStatus, mapping_protocols};
    use ovvc_nat::TransportProtocol;

    #[test]
    fn upnp_and_natpmp_map_to_their_own_protocols() {
        let both = mapping_protocols(true, true);
        assert!(both.upnp && both.nat_pmp && both.pcp);
        assert_eq!(both.transport, TransportProtocol::Tcp);

        let upnp_only = mapping_protocols(true, false);
        assert!(upnp_only.upnp && !upnp_only.nat_pmp && upnp_only.pcp);

        let natpmp_only = mapping_protocols(false, true);
        assert!(!natpmp_only.upnp && natpmp_only.nat_pmp && natpmp_only.pcp);
    }

    #[test]
    fn a_classified_nat_profile_reaches_the_status_snapshot() {
        let status = NodeStatus::default();
        assert!(status.snapshot().nat.is_none());

        let profile = ovvc_nat::classify(&[
            ovvc_nat::Observation {
                observer: "192.0.2.1:3478".parse().expect("observer"),
                external: "198.51.100.7:5000".parse().expect("external"),
            },
            ovvc_nat::Observation {
                observer: "192.0.2.2:3478".parse().expect("observer"),
                external: "198.51.100.7:5000".parse().expect("external"),
            },
        ]);
        status.set_nat(profile);
        assert_eq!(status.snapshot().nat, Some(profile));
    }
}

fn hello_addrs(swarm: &Swarm<Behaviour>, listen_addrs: &HashSet<Multiaddr>) -> Vec<String> {
    let mut addresses = listen_addrs.clone();
    // External addresses (UPnP, NAT-PMP, manually added) are the ones a peer
    // on another machine can actually reach; listening addresses alone are
    // often a wildcard or a LAN address.
    addresses.extend(swarm.external_addresses().cloned());
    shareable_addrs(&addresses)
}

fn shareable_addrs(addresses: &HashSet<Multiaddr>) -> Vec<String> {
    ranked_addresses(
        addresses.iter().map(ToString::to_string).collect(),
        &HashSet::new(),
    )
}

/// Order addresses by how likely they are to be reachable from another host,
/// then cap them for an announcement or a Hello.
///
/// Observed external addresses come first because they survived a round trip
/// through the network. DNS names are stable across address changes, public IPs
/// beat private ones, and private LAN addresses beat Docker bridge addresses.
/// Loopback is advertised only when there is nothing else, and relay circuits
/// sit above Docker bridges because a relay hop works through NAT by design.
fn ranked_addresses(addresses: Vec<String>, external: &HashSet<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut scored: Vec<(i32, String)> = addresses
        .into_iter()
        .filter(|address| seen.insert(address.clone()))
        .filter_map(|address| {
            let parsed = address.parse::<Multiaddr>().ok()?;
            // Use the same dialability rule as the dial path, so an address
            // this node would refuse does not take an announcement slot from
            // one every receiver could use.
            if !is_dialable_addr(&parsed) {
                return None;
            }
            let score = address_score(&parsed, external.contains(&address));
            Some((score, address))
        })
        .collect();
    if scored.iter().any(|(_, address)| !is_loopback_str(address)) {
        scored.retain(|(_, address)| !is_loopback_str(address));
    }
    scored.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    scored
        .into_iter()
        .take(MAX_ANNOUNCED_ADDRESSES)
        .map(|(_, address)| address)
        .collect()
}

/// Higher is more reachable. The absolute values only matter relative to each
/// other; tests pin the ordering.
fn address_score(address: &Multiaddr, external: bool) -> i32 {
    let mut score = if external { 1000 } else { 0 };
    let mut relayed = false;
    let mut host = 0;
    for protocol in address.iter() {
        match protocol {
            Protocol::P2pCircuit => relayed = true,
            Protocol::Dns(_) | Protocol::Dns4(_) | Protocol::Dns6(_) => host = 250,
            Protocol::Ip4(ip) => host = ipv4_score(ip),
            Protocol::Ip6(ip) => host = ipv6_score(ip),
            _ => {}
        }
    }
    score += if relayed { 100 } else { host };
    score
}

fn ipv4_score(ip: Ipv4Addr) -> i32 {
    if ip.is_loopback() {
        10
    } else if is_docker_bridge(ip) {
        -400
    } else if ip.is_private() {
        150
    } else {
        200
    }
}

fn ipv6_score(ip: Ipv6Addr) -> i32 {
    if let Some(mapped) = ip.to_ipv4_mapped() {
        return ipv4_score(mapped);
    }
    if ip.is_loopback() {
        10
    } else if ip.is_unique_local() {
        100
    } else if ip.is_unicast_link_local() {
        -400
    } else {
        120
    }
}

/// Docker's private range (172.16.0.0/12), which includes the default bridge
/// and the first compose networks. These are real addresses inside one host,
/// but they are usually the least useful thing to announce, so they rank below
/// loopback's score plus every LAN address.
fn is_docker_bridge(ip: Ipv4Addr) -> bool {
    let [first, second, ..] = ip.octets();
    first == 172 && (16..=31).contains(&second)
}

fn is_loopback_str(address: &str) -> bool {
    address.starts_with("/ip4/127.") || address.starts_with("/ip6/::1/")
}

#[cfg(test)]
mod blob_tests {
    use super::*;

    fn pending_blob(peer: PeerId, tried: Vec<PeerId>, hash: AttachmentId) -> PendingBlob {
        let (reply, _receiver) = oneshot::channel();
        PendingBlob {
            peer,
            tried,
            hash,
            offset: 0,
            total: None,
            data: Vec::new(),
            reply,
        }
    }

    /// A peer that answers with the wrong bytes must not fail the fetch while
    /// other peers could still serve it. The handler marks the bad peer as
    /// tried, and the next candidate is chosen from the remainder.
    #[test]
    fn an_integrity_failure_moves_to_the_next_peer() {
        let mut peers = vec![PeerId::random(), PeerId::random()];
        peers.sort();
        let hash = AttachmentId([9u8; 32]);
        let pending = pending_blob(peers[0], vec![peers[0]], hash);

        let problem = blob_response_problem(&pending, AttachmentId([8u8; 32]), 0, 4, b"junk")
            .expect("a response for another hash is an integrity failure");
        assert!(problem.contains("did not match the request"));
        assert_eq!(
            next_blob_peer_from(peers.clone(), &pending.tried),
            Some(peers[1]),
            "the peer that sent unusable bytes must not be asked again"
        );

        let mut all_tried = pending;
        all_tried.tried.push(peers[1]);
        assert_eq!(
            next_blob_peer_from(peers, &all_tried.tried),
            None,
            "once every peer has been tried the fetch must fail instead of looping"
        );
    }

    #[test]
    fn oversized_missized_and_empty_chunks_are_integrity_failures() {
        let peer = PeerId::random();
        let hash = AttachmentId([7u8; 32]);

        let pending = pending_blob(peer, vec![peer], hash);
        assert!(
            blob_response_problem(&pending, hash, 0, MAX_ATTACHMENT_BYTES + 1, b"x").is_some(),
            "a blob over the attachment limit must not be accepted"
        );
        assert!(
            blob_response_problem(&pending, hash, 1, 4, b"data").is_some(),
            "a chunk at the wrong offset must not be accepted"
        );
        assert!(
            blob_response_problem(&pending, hash, 0, 4, b"").is_some(),
            "an empty chunk for a non-empty blob must not be accepted"
        );

        let mut partial = pending_blob(peer, vec![peer], hash);
        partial.total = Some(4);
        partial.data = vec![1, 2, 3];
        assert!(
            blob_response_problem(&partial, hash, 0, 4, b"xx").is_some(),
            "a chunk that would overrun the announced total must not be accepted"
        );
        assert!(
            blob_response_problem(&partial, hash, 0, 5, b"x").is_some(),
            "a size that changes mid-download must not be accepted"
        );
        assert!(
            blob_response_problem(&partial, hash, 0, 4, b"x").is_none(),
            "a usable final byte must be accepted"
        );
    }
}

#[cfg(test)]
mod address_tests {
    use super::*;

    fn ranked(values: &[&str], external: &[&str]) -> Vec<String> {
        let external: HashSet<String> = external.iter().map(|value| value.to_string()).collect();
        ranked_addresses(
            values.iter().map(|value| value.to_string()).collect(),
            &external,
        )
    }

    #[test]
    fn external_and_lan_rank_above_dns_public_docker_and_loopback() {
        let order = ranked(
            &[
                "/ip4/172.17.0.1/tcp/41000",
                "/ip4/127.0.0.1/tcp/41000",
                "/ip4/192.0.2.5/tcp/41000",
                "/ip4/10.0.0.5/tcp/41000",
                "/dns4/peer.example/tcp/41000",
                "/ip4/203.0.113.9/tcp/41000",
            ],
            &["/ip4/192.0.2.5/tcp/41000"],
        );
        assert_eq!(order[0], "/ip4/192.0.2.5/tcp/41000");
        assert_eq!(order[1], "/dns4/peer.example/tcp/41000");
        assert_eq!(order[2], "/ip4/203.0.113.9/tcp/41000");
        assert_eq!(order[3], "/ip4/10.0.0.5/tcp/41000");
        assert_eq!(order[4], "/ip4/172.17.0.1/tcp/41000");
        assert!(
            !order.iter().any(|address| address.starts_with("/ip4/127.")),
            "loopback must be dropped when a routable address exists: {order:?}"
        );
    }

    #[test]
    fn relay_circuits_rank_between_a_lan_address_and_docker() {
        let relay = Multiaddr::empty()
            .with(Protocol::Ip4(Ipv4Addr::new(203, 0, 113, 9)))
            .with(Protocol::Tcp(41000))
            .with(Protocol::P2pCircuit)
            .to_string();
        let order = ranked(
            &[
                "/ip4/172.17.0.1/tcp/41000",
                "/ip4/10.0.0.5/tcp/41000",
                &relay,
            ],
            &[],
        );
        assert_eq!(order[0], "/ip4/10.0.0.5/tcp/41000");
        assert_eq!(order[1], relay);
        assert_eq!(order[2], "/ip4/172.17.0.1/tcp/41000");
    }

    #[test]
    fn dial_order_is_deterministic_and_deduped() {
        let values = vec![
            "/ip4/172.17.0.1/tcp/41000".to_string(),
            "/ip4/192.0.2.5/tcp/41000".to_string(),
            "/ip4/192.0.2.5/tcp/41000".to_string(),
            "/ip4/127.0.0.1/tcp/41000".to_string(),
        ];
        let parsed = parse_dialable(&values);
        assert_eq!(parsed[0].to_string(), "/ip4/192.0.2.5/tcp/41000");
        assert_eq!(
            parsed
                .iter()
                .filter(|address| address.to_string() == "/ip4/192.0.2.5/tcp/41000")
                .count(),
            1
        );
        assert_eq!(
            parsed.last().unwrap().to_string(),
            "/ip4/172.17.0.1/tcp/41000"
        );
        assert_eq!(parsed, parse_dialable(&values));
    }

    fn state_with_connection(peer: PeerId, dialer: bool) -> NodeState {
        let mut state = NodeState::default();
        state
            .connections
            .entry(peer)
            .or_default()
            .insert(ConnectionId::new_unchecked(1), dialer);
        state
    }

    #[test]
    fn hello_is_safe_only_while_every_connection_is_outbound() {
        let peer = PeerId::random();
        let mut state = state_with_connection(peer, true);
        assert!(hello_connection_is_safe(&state, &peer));

        // Adding an inbound connection makes the choice of connection
        // ambiguous: request-response may route the Hello over it, handing
        // this node's guild and listen addresses to a peer that never
        // introduced itself.
        state
            .connections
            .get_mut(&peer)
            .unwrap()
            .insert(ConnectionId::new_unchecked(2), false);
        assert!(!hello_connection_is_safe(&state, &peer));

        // A peer reached only over a connection it dialled is never sent an
        // unsolicited Hello; its own Hello is the proof.
        let inbound_only = PeerId::random();
        let state = state_with_connection(inbound_only, false);
        assert!(!hello_connection_is_safe(&state, &inbound_only));

        assert!(!hello_connection_is_safe(&state, &PeerId::random()));
    }

    #[test]
    fn dialability_filters_wildcard_multicast_link_local_and_non_tcp() {
        let cases = [
            ("/ip4/192.0.2.5/tcp/41000", true),
            ("/ip4/127.0.0.1/tcp/41000", true),
            ("/dns4/peer.example/tcp/41000", true),
            ("/ip6/::1/tcp/41000", true),
            ("/ip4/0.0.0.0/tcp/41000", false),
            ("/ip6/::/tcp/41000", false),
            ("/ip4/239.1.1.1/tcp/41000", false),
            ("/ip4/240.0.0.1/tcp/41000", false),
            ("/ip4/169.254.1.1/tcp/41000", false),
            ("/ip6/fe80::1/tcp/41000", false),
            ("/ip6/ff02::1/tcp/41000", false),
            ("/ip4/192.0.2.5/udp/41000/quic-v1", false),
            ("/ip4/192.0.2.5", false),
        ];
        for (address, expected) in cases {
            let parsed: Multiaddr = address.parse().unwrap();
            assert_eq!(
                is_dialable_addr(&parsed),
                expected,
                "{address} should be dialable={expected}"
            );
        }

        let relayed: Multiaddr = "/ip4/203.0.113.9/tcp/41000/p2p/12D3KooWDtbHHqPnjCDwAdqRaSees1KbQtC7jAmUHFyuCxihP8Lo/p2p-circuit"
            .parse()
            .unwrap();
        assert!(is_dialable_addr(&relayed));
    }

    #[test]
    fn usable_v4_and_v6_reject_only_unroutable_classes() {
        assert!(is_usable_v4(Ipv4Addr::new(10, 0, 0, 5)));
        assert!(is_usable_v4(Ipv4Addr::new(127, 0, 0, 1)));
        assert!(!is_usable_v4(Ipv4Addr::new(0, 0, 0, 0)));
        assert!(!is_usable_v4(Ipv4Addr::new(169, 254, 1, 1)));
        assert!(!is_usable_v4(Ipv4Addr::new(224, 0, 0, 1)));
        assert!(!is_usable_v4(Ipv4Addr::new(250, 0, 0, 1)));

        assert!(is_usable_v6("2001:db8::1".parse().unwrap()));
        assert!(is_usable_v6("::1".parse().unwrap()));
        assert!(!is_usable_v6("::".parse().unwrap()));
        assert!(!is_usable_v6("fe80::1".parse().unwrap()));
        assert!(!is_usable_v6("ff02::1".parse().unwrap()));
        assert!(!is_usable_v6("::ffff:169.254.1.1".parse().unwrap()));
        assert!(is_usable_v6("::ffff:192.0.2.5".parse().unwrap()));
    }

    #[test]
    fn addresses_keep_only_the_trailing_peer_and_expose_the_tcp_port() {
        let plain: Multiaddr = "/ip4/192.0.2.5/tcp/41000".parse().unwrap();
        assert_eq!(tcp_port(&plain), Some(41000));
        assert_eq!(without_peer(&plain), plain);
        assert_eq!(peer_of(&plain), None);

        let direct = format!("{}/p2p/{}", plain, PeerId::random())
            .parse::<Multiaddr>()
            .unwrap();
        assert_eq!(without_peer(&direct), plain);
        assert!(peer_of(&direct).is_some());

        let relay = PeerId::random();
        let destination = PeerId::random();
        let relayed: Multiaddr =
            format!("/ip4/203.0.113.9/tcp/41000/p2p/{relay}/p2p-circuit/p2p/{destination}")
                .parse()
                .unwrap();
        assert_eq!(peer_of(&relayed), Some(destination));
        assert_eq!(
            without_peer(&relayed).to_string(),
            format!("/ip4/203.0.113.9/tcp/41000/p2p/{relay}/p2p-circuit")
        );

        assert_eq!(tcp_port(&"/ip6/::1".parse().unwrap()), None);
    }

    #[test]
    fn ipv6_scores_rank_global_above_ula_loopback_and_link_local() {
        assert!(
            ipv6_score("2001:db8::1".parse().unwrap()) > ipv6_score("fd00::1".parse().unwrap())
        );
        assert!(ipv6_score("fd00::1".parse().unwrap()) > ipv6_score("::1".parse().unwrap()));
        assert!(ipv6_score("::1".parse().unwrap()) > ipv6_score("fe80::1".parse().unwrap()));
        assert_eq!(
            ipv6_score("::ffff:192.0.2.5".parse().unwrap()),
            ipv4_score(Ipv4Addr::new(192, 0, 2, 5))
        );
    }

    #[test]
    fn shareable_addresses_drop_loopback_only_when_another_host_exists() {
        let mut addresses = HashSet::new();
        addresses.insert("/ip4/127.0.0.1/tcp/41000".parse().unwrap());
        assert_eq!(
            shareable_addrs(&addresses),
            vec!["/ip4/127.0.0.1/tcp/41000".to_string()]
        );

        addresses.insert("/ip4/192.0.2.5/tcp/41000".parse().unwrap());
        addresses.insert("/ip4/0.0.0.0/tcp/41000".parse().unwrap());
        assert_eq!(
            shareable_addrs(&addresses),
            vec!["/ip4/192.0.2.5/tcp/41000".to_string()]
        );
    }

    #[test]
    fn dial_parsing_ignores_garbage_wildcards_and_duplicates() {
        let values = vec![
            "not a multiaddr".to_string(),
            "/ip4/0.0.0.0/tcp/41000".to_string(),
            "/ip4/192.0.2.5/tcp/41000".to_string(),
            "/ip4/192.0.2.5/tcp/41000".to_string(),
        ];
        let parsed = parse_dialable(&values);
        assert_eq!(
            parsed.iter().map(ToString::to_string).collect::<Vec<_>>(),
            vec!["/ip4/192.0.2.5/tcp/41000".to_string()]
        );
        assert_eq!(parse_addrs(&values).len(), 3);
    }

    #[test]
    fn announced_addresses_are_not_capped_before_filtering() {
        // Eight parseable but undialable addresses used to fill the cap
        // before `replace_known_addrs` could drop them, losing the listener
        // that followed.
        let mut values: Vec<String> = (0..MAX_ANNOUNCED_ADDRESSES)
            .map(|port| format!("/ip4/0.0.0.0/tcp/{}", 4000 + port))
            .collect();
        let listener = "/ip4/127.0.0.1/tcp/5000".to_string();
        values.push(listener.clone());
        let parsed = parse_addrs(&values);
        assert_eq!(parsed.len(), values.len());
        assert_eq!(parsed.last().unwrap().to_string(), listener);
    }

    #[test]
    fn handshake_rejection_keeps_wanted_peer_and_schedules_its_redial() {
        let peer = PeerId::random();
        let mut state = NodeState::default();
        state.wanted.insert(peer);
        let address: Multiaddr = "/ip4/127.0.0.1/tcp/5000".parse().unwrap();
        state.known_addrs.insert(peer, vec![address.clone()]);

        let before = Instant::now();
        reject_peer(&mut state, peer);

        // One timed-out or unsupported address says nothing about the peer's
        // other ports: the daemon serves every guild from the same peer id.
        assert!(state.wanted.contains(&peer));
        assert_eq!(state.known_addrs.get(&peer), Some(&vec![address]));

        // The peer is left alone until the cooldown expires, but then it is
        // dialled from the addresses already known instead of waiting for
        // mDNS to find it again.
        let until = state
            .rejected
            .get(&peer)
            .copied()
            .expect("cooldown recorded");
        assert!(until >= before + HELLO_FAILURE_COOLDOWN);
        assert_eq!(state.reconnect_at.get(&peer).copied(), Some(until));
    }

    #[test]
    fn mutual_dial_without_proof_is_resolved_by_the_larger_peer_id() {
        let first = PeerId::random();
        let second = PeerId::random();
        let (larger, smaller) = if first > second {
            (first, second)
        } else {
            (second, first)
        };
        let inbound = ConnectionId::new_unchecked(1);
        let outbound = ConnectionId::new_unchecked(2);

        // Each side handled its inbound connection first and did nothing, as
        // it must: only a dialer introduces itself. Then the outbound
        // connection completed before either side's Hello was accepted.
        let mut larger_state = NodeState::default();
        larger_state
            .connections
            .entry(smaller)
            .or_default()
            .insert(inbound, false);
        assert_eq!(
            hello_action(&larger_state, larger, smaller, false, 1),
            HelloAction::Wait
        );
        larger_state
            .connections
            .get_mut(&smaller)
            .unwrap()
            .insert(outbound, true);

        let mut smaller_state = NodeState::default();
        smaller_state
            .connections
            .entry(larger)
            .or_default()
            .insert(inbound, false);
        smaller_state
            .connections
            .get_mut(&larger)
            .unwrap()
            .insert(outbound, true);

        // Before the deterministic tie-break both sides returned Wait here,
        // leaving the pair connected in both directions and never proven.
        // Now exactly one side acts: the larger peer id closes its inbound
        // connections, and the smaller side waits to answer that Hello.
        assert_eq!(
            hello_action(&larger_state, larger, smaller, true, 2),
            HelloAction::CloseInboundThenSend
        );
        assert_eq!(
            hello_action(&smaller_state, smaller, larger, true, 2),
            HelloAction::Wait
        );

        // Once the larger side's inbound close is processed, only outbound
        // connections remain, so request-response cannot pick an inbound
        // connection and the queued retry can send safely.
        larger_state
            .connections
            .get_mut(&smaller)
            .unwrap()
            .remove(inbound);
        assert!(hello_connection_is_safe(&larger_state, &smaller));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn proving_address_survives_the_announced_cap_in_known_addrs_and_kademlia() {
        let (mut swarm, _) = build_swarm([7u8; 32]).expect("building the swarm");
        let mut state = NodeState::default();
        let peer = PeerId::random();

        // Every announced address outranks loopback, so without the exemption
        // the proving address would be the ninth entry and be truncated.
        let announced: Vec<Multiaddr> = (1..=MAX_ANNOUNCED_ADDRESSES)
            .map(|index| format!("/ip4/203.0.113.{index}/tcp/4000").parse().unwrap())
            .collect();
        let proving: Multiaddr = "/ip4/127.0.0.1/tcp/5000".parse().unwrap();

        replace_known_addrs(
            &mut swarm,
            &mut state,
            peer,
            announced,
            Some(proving.clone()),
        );

        let known = state.known_addrs.get(&peer).expect("addresses recorded");
        assert_eq!(known.first(), Some(&proving));
        assert_eq!(
            known.iter().filter(|address| **address == proving).count(),
            1,
            "the proving address is kept once, outside the cap: {known:?}"
        );

        // Kademlia stores fully-qualified addresses, so strip `/p2p/<peer>`
        // before comparing.
        let routing_addrs: Vec<Multiaddr> = swarm
            .behaviour_mut()
            .kad
            .kbucket(peer)
            .map(|bucket| {
                bucket
                    .iter()
                    .flat_map(|entry| entry.node.value.iter().cloned())
                    .collect()
            })
            .unwrap_or_default();
        assert!(
            routing_addrs
                .iter()
                .any(|address| without_peer(address) == proving),
            "proving address missing from the routing table: {routing_addrs:?}"
        );
    }
    fn signed_message() -> SignedEvent {
        use ovvc_core::model::{ChannelId, EVENT_VERSION, EventBody, EventKind};
        let identity = Identity::from_seed([7u8; 32]);
        identity
            .sign_body(EventBody {
                version: EVENT_VERSION,
                guild_id: GuildId([1u8; 32]),
                channel_id: Some(ChannelId([2u8; 16])),
                author: identity.author_id(),
                seq: 1,
                lamport: 1,
                timestamp: 0,
                prev: None,
                kind: EventKind::Message {
                    body: "hello".to_string(),
                },
            })
            .unwrap()
    }

    #[test]
    fn hello_action_only_introduces_over_outbound_connections() {
        let peer = PeerId::random();
        let local = PeerId::random();
        let mut state = NodeState::default();
        assert_eq!(
            hello_action(&state, local, peer, true, 1),
            HelloAction::Wait,
            "no tracked connection waits"
        );

        state
            .connections
            .entry(peer)
            .or_default()
            .insert(ConnectionId::new_unchecked(1), true);
        assert_eq!(
            hello_action(&state, local, peer, true, 1),
            HelloAction::Send
        );
        assert_eq!(
            hello_action(&state, local, peer, false, 1),
            HelloAction::Wait,
            "the non-dialer answers the Hello"
        );

        state
            .connections
            .entry(peer)
            .or_default()
            .insert(ConnectionId::new_unchecked(2), false);
        // Ambiguous pair: only the larger peer id closes its inbound leg.
        let (bigger, smaller) = if local > peer {
            (local, peer)
        } else {
            (peer, local)
        };
        let mut larger_side = NodeState::default();
        larger_side
            .connections
            .entry(smaller)
            .or_default()
            .insert(ConnectionId::new_unchecked(1), true);
        larger_side
            .connections
            .entry(smaller)
            .or_default()
            .insert(ConnectionId::new_unchecked(2), false);
        assert_eq!(
            hello_action(&larger_side, bigger, smaller, true, 2),
            HelloAction::CloseInboundThenSend
        );
        assert_eq!(
            hello_action(&larger_side, smaller, bigger, true, 2),
            HelloAction::Wait
        );
        assert_eq!(
            hello_action(&larger_side, bigger, smaller, true, 1),
            HelloAction::Wait,
            "a single connection cannot be an ambiguous pair"
        );

        larger_side.peer_guilds.insert(smaller, GuildId([1u8; 32]));
        assert_eq!(
            hello_action(&larger_side, bigger, smaller, true, 2),
            HelloAction::Wait,
            "a proven peer needs no Hello"
        );
    }

    #[test]
    fn delivery_retries_back_off_then_move_to_the_slow_lane() {
        let mut state = NodeState::default();
        let peer = PeerId::random();
        let event = signed_message();

        schedule_delivery_retry(&mut state, peer, event.clone(), 0);
        schedule_delivery_retry(&mut state, peer, event.clone(), 2);
        assert_eq!(state.delivery_retries.len(), 2);
        assert_eq!(state.delivery_retries[0].attempts, 1);
        assert_eq!(state.delivery_retries[1].attempts, 3);
        assert!(state.delivery_retries[0].at <= state.delivery_retries[1].at);

        // Past the fast cap the event is still retried, just slowly, so a
        // lost broadcast is not abandoned to the periodic sweep.
        schedule_delivery_retry(&mut state, peer, event.clone(), DELIVERY_MAX_ATTEMPTS);
        let slow = state.delivery_retries.back().expect("a slow retry");
        assert_eq!(slow.attempts, DELIVERY_MAX_ATTEMPTS + 1);
        assert!(slow.at >= Instant::now() + DELIVERY_SLOW_DELAY - Duration::from_secs(1));

        // The lane ends at a fixed attempt count.
        schedule_delivery_retry(&mut state, peer, event.clone(), DELIVERY_SLOW_ATTEMPTS);
        assert_eq!(state.delivery_retries.len(), 3, "the slow lane is finite");

        // A peer that never answers cannot grow the queue without bound.
        for _ in 0..DELIVERY_QUEUE_CAP {
            schedule_delivery_retry(&mut state, peer, event.clone(), 0);
        }
        assert_eq!(state.delivery_retries.len(), DELIVERY_QUEUE_CAP);
    }

    #[test]
    fn mismatch_retry_needs_a_known_address_and_quarantine_is_per_address() {
        let mut state = NodeState::default();
        let peer = PeerId::random();
        schedule_mismatch_retry(&mut state, peer);
        assert!(!state.mismatch_retry.contains_key(&peer));

        let address: Multiaddr = "/ip4/192.0.2.5/tcp/41000".parse().unwrap();
        state.known_addrs.insert(peer, vec![address.clone()]);
        schedule_mismatch_retry(&mut state, peer);
        assert!(state.mismatch_retry.contains_key(&peer));

        let direct = format!("{address}/p2p/{peer}")
            .parse::<Multiaddr>()
            .unwrap();
        mark_wrong_guild(&mut state, peer, [direct, address.clone()]);
        assert!(wrong_guild_at(&mut state, peer, &address));
        assert!(!wrong_guild_at(
            &mut state,
            peer,
            &"/ip4/192.0.2.6/tcp/41000".parse().unwrap()
        ));
        assert!(!wrong_guild_at(&mut state, PeerId::random(), &address));

        // A past expiry is pruned and drops the empty peer entry.
        state
            .wrong_guild_addrs
            .get_mut(&peer)
            .unwrap()
            .iter_mut()
            .for_each(|(_, until)| *until = Instant::now() - Duration::from_secs(1));
        assert!(!wrong_guild_at(&mut state, peer, &address));
        assert!(!state.wrong_guild_addrs.contains_key(&peer));
    }

    #[test]
    fn proven_peers_survive_rejection() {
        let mut state = NodeState::default();
        let proven = PeerId::random();
        let unknown = PeerId::random();
        state.peer_guilds.insert(proven, GuildId([1u8; 32]));

        reject_peer_unless_proven(&mut state, proven);
        assert!(state.peer_guilds.contains_key(&proven));
        assert!(!state.rejected.contains_key(&proven));

        reject_peer_unless_proven(&mut state, unknown);
        assert!(!state.peer_guilds.contains_key(&unknown));
        assert!(state.rejected.contains_key(&unknown));
    }

    #[test]
    fn record_keys_and_address_class_helpers_are_stable() {
        let author = AuthorId([9u8; 32]);
        assert_eq!(
            record_key_for_author(author).to_vec(),
            author.as_bytes().to_vec()
        );

        assert!(is_docker_bridge(Ipv4Addr::new(172, 16, 0, 1)));
        assert!(is_docker_bridge(Ipv4Addr::new(172, 17, 0, 1)));
        assert!(is_docker_bridge(Ipv4Addr::new(172, 18, 0, 1)));
        assert!(is_docker_bridge(Ipv4Addr::new(172, 19, 0, 1)));
        assert!(is_docker_bridge(Ipv4Addr::new(172, 31, 255, 1)));
        assert!(!is_docker_bridge(Ipv4Addr::new(172, 32, 0, 1)));
        assert!(!is_docker_bridge(Ipv4Addr::new(192, 168, 1, 1)));
        assert!(is_loopback_str("/ip4/127.0.0.1/tcp/1"));
        assert!(is_loopback_str("/ip6/::1/tcp/1"));
        assert!(!is_loopback_str("/ip4/192.0.2.5/tcp/1"));
        assert!(!is_dialable_addr(&"/ip4/0.0.0.0/tcp/1".parse().unwrap()));
        assert!(is_dialable_addr(&"/ip4/192.0.2.5/tcp/1".parse().unwrap()));
        assert!(!is_dialable_addr(
            &"/ip4/192.0.2.5/udp/1/quic-v1".parse().unwrap()
        ));

        assert!(benign_dial_error(&DialError::NoAddresses));
        assert!(benign_dial_error(&DialError::Aborted));
        assert!(!benign_dial_error(&DialError::LocalPeerId {
            address: "/ip4/127.0.0.1/tcp/1".parse().unwrap(),
        }));
    }
}

#[cfg(test)]
mod admission_tests {
    use super::*;
    use ovvc_core::Invite;

    #[test]
    fn a_hello_proof_admits_a_peer_on_every_connection() {
        let peer = PeerId::random();
        let mut state = NodeState::default();
        assert!(!peer_is_admitted(&state, &peer, false));

        // A Hello carrying a valid proof records the peer once. The connection
        // that carried it is deliberately not part of the decision: a mutual
        // dial leaves one connection in each direction, and request-response
        // may send the following `Sync` over either one.
        state.admitted_peers.insert(peer);
        assert!(peer_is_admitted(&state, &peer, false));

        // A roster member never needs the proof, and an unrelated peer gains
        // nothing from another peer's admission.
        let member = PeerId::random();
        assert!(peer_is_admitted(&state, &member, true));
        let stranger = PeerId::random();
        assert!(!peer_is_admitted(&state, &stranger, false));

        // The last connection closing clears the peer's admission.
        state.admitted_peers.remove(&peer);
        assert!(!peer_is_admitted(&state, &peer, false));
    }

    #[test]
    fn a_join_keeps_its_proof_pending_until_a_hello_response() {
        let guild_id = GuildId([7u8; 32]);
        let founder = Identity::from_seed([9u8; 32]);
        let invite = Invite::new(
            guild_id,
            "join flake".to_string(),
            &founder,
            Vec::new(),
            None,
        )
        .expect("mint admission invite");
        let invite_peer = PeerId::random();
        let other_peer = PeerId::random();
        let mut state = NodeState {
            admission_proof: Some(AdmissionProof::new(invite)),
            ..NodeState::default()
        };
        state.invite_peers.insert(invite_peer);
        state.peer_guilds.insert(invite_peer, guild_id);
        state.peer_guilds.insert(other_peer, guild_id);

        // The proof is pending for the peer in the invite until a Hello
        // response proves the peer saw it. It is never offered to another peer
        // that merely proved it knows this guild.
        assert!(proof_needs_announcing(&state, &invite_peer, guild_id));
        assert!(!proof_needs_announcing(&state, &other_peer, guild_id));
        state.admission_announced.insert(invite_peer);
        assert!(!proof_needs_announcing(&state, &invite_peer, guild_id));

        // A peer that has not proved this guild is not a Hello target yet.
        let unproven = PeerId::random();
        state.invite_peers.insert(unproven);
        assert!(!proof_needs_announcing(&state, &unproven, guild_id));
    }
}

#[cfg(test)]
mod role_gate_tests {
    use super::*;
    use ovvc_control::ControlKind;
    use ovvc_core::{
        DEFAULT_EVERYONE, EVENT_VERSION, EventBody, EventKind, Permission, Storage, SyncCursor,
        now_unix, shared_storage,
    };
    use ovvc_store::Store;

    fn control_join(channel_id: ChannelId) -> ControlKind {
        ControlKind::VoiceJoin {
            channel_id,
            profiles: Default::default(),
            muted: false,
            deafened: false,
            push_to_talk: false,
            video: false,
            screen_share: false,
        }
    }

    fn control_state(channel_id: ChannelId) -> ControlKind {
        ControlKind::VoiceState {
            channel_id,
            muted: true,
            deafened: false,
            push_to_talk: false,
            speaking: false,
            video: false,
            screen_share: false,
        }
    }

    /// Remove both voice bits from `@everyone`, so only a role (or the
    /// founder) can pass the voice gates.
    fn store_without_voice_bits() -> (
        SharedStorage,
        tempfile::TempDir,
        GuildId,
        ChannelId,
        Identity,
        Identity,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let alice = Identity::from_seed([71u8; 32]);
        let bob = Identity::from_seed([72u8; 32]);
        let created = store.create_guild("voice-roles", &alice).unwrap();
        let guild = created.guild.id;
        let channel = created.general.id;
        store.append_member_joined(guild, "bob", &bob).unwrap();
        store.adopt_roster(guild, &alice).unwrap();

        let events = store
            .events_after(guild, SyncCursor::start(), 1_000, usize::MAX)
            .unwrap()
            .events;
        let last = events
            .iter()
            .rev()
            .find(|event| event.body.author == alice.author_id())
            .expect("the founder signed something");
        let update = alice
            .sign_body(EventBody {
                version: EVENT_VERSION,
                guild_id: guild,
                channel_id: None,
                author: alice.author_id(),
                seq: last.body.seq + 1,
                lamport: store.guild_lamport(guild).unwrap() + 1,
                timestamp: now_unix(),
                prev: Some(last.id().unwrap()),
                kind: EventKind::RoleUpdated {
                    role_id: ovvc_core::everyone_role_id(guild),
                    name: "@everyone".to_string(),
                    colour: 0,
                    position: 0,
                    permissions: DEFAULT_EVERYONE
                        & !(Permission::VOICE_CONNECT | Permission::VOICE_SPEAK),
                    hoist: false,
                },
            })
            .unwrap();
        store.import_event(update).unwrap();
        let shared = shared_storage(store);
        (shared, dir, guild, channel, alice, bob)
    }

    /// The control mapping gates joining on `VOICE_CONNECT` and the microphone
    /// state on `VOICE_SPEAK`; the founder bypasses both, a plain member passes
    /// neither after `@everyone` loses the bits.
    #[test]
    fn control_join_and_state_use_the_voice_bits() {
        let (store, _dir, guild, channel, alice, bob) = store_without_voice_bits();

        let (join_channel, join_bit, join_class) =
            control_permission(&control_join(channel)).expect("a join is gated");
        assert_eq!(join_channel, channel);
        assert_eq!(join_bit, Permission::VOICE_CONNECT);
        assert_eq!(join_class, denied::VOICE_CONNECT);

        let (state_channel, state_bit, state_class) =
            control_permission(&control_state(channel)).expect("a state frame is gated");
        assert_eq!(state_channel, channel);
        assert_eq!(state_bit, Permission::VOICE_SPEAK);
        assert_eq!(state_class, denied::VOICE_SPEAK);

        assert!(control_permission(&ControlKind::Ping { nonce: 1 }).is_none());

        let error = role_gate(
            &store,
            guild,
            bob.author_id(),
            channel,
            Permission::VOICE_CONNECT,
            denied::VOICE_CONNECT,
        )
        .expect("a member without the bit is refused");
        assert!(
            error.contains("permission denied: connect to voice"),
            "{error}"
        );
        assert!(error.contains(&guild.to_string()), "{error}");
        assert!(
            role_gate(
                &store,
                guild,
                alice.author_id(),
                channel,
                Permission::VOICE_CONNECT,
                denied::VOICE_CONNECT,
            )
            .is_none(),
            "the founder is never gated"
        );
    }

    /// A media packet is refused for want of `VOICE_SPEAK` and accepted for
    /// the founder, through the same helper `handle_request` calls.
    #[test]
    fn media_speaking_needs_voice_speak() {
        let (store, _dir, guild, channel, alice, bob) = store_without_voice_bits();

        let error = role_gate(
            &store,
            guild,
            bob.author_id(),
            channel,
            Permission::VOICE_SPEAK,
            denied::VOICE_SPEAK,
        )
        .expect("a member without the bit is refused");
        assert!(
            error.contains("permission denied: speak in voice"),
            "{error}"
        );

        assert!(
            role_gate(
                &store,
                guild,
                alice.author_id(),
                channel,
                Permission::VOICE_SPEAK,
                denied::VOICE_SPEAK,
            )
            .is_none(),
            "the founder is never gated"
        );
    }
}

#[cfg(test)]
mod control_routing_tests {
    use super::*;
    use ovvc_control::ControlKind;

    fn signed(identity: &Identity, guild_id: GuildId, kind: ControlKind) -> ControlFrame {
        ControlFrame::sign(
            identity,
            guild_id,
            ovvc_control::SessionId::for_guild(guild_id),
            0,
            kind,
            1,
        )
        .expect("sign the control frame")
    }

    fn guild_with_peers() -> (
        GuildId,
        Identity,
        PeerId,
        PeerId,
        PeerId,
        AuthorId,
        AuthorId,
    ) {
        let guild_id = GuildId([7; 32]);
        let identity = Identity::generate();
        let local = peer_id_for_author(identity.author_id()).expect("local peer id");
        let b_identity = Identity::generate();
        let c_identity = Identity::generate();
        let b_author = b_identity.author_id();
        let c_author = c_identity.author_id();
        let b = peer_id_for_author(b_author).expect("peer b");
        let c = peer_id_for_author(c_author).expect("peer c");
        (guild_id, identity, local, b, c, b_author, c_author)
    }

    fn state_with(b: PeerId, c: PeerId, guild_id: GuildId) -> NodeState {
        let mut state = NodeState::default();
        state.peer_guilds.insert(b, guild_id);
        state.peer_guilds.insert(c, guild_id);
        state
    }

    #[test]
    fn rtc_signalling_is_targeted_and_never_reforwarded() {
        let (guild_id, identity, local, b, c, b_author, _) = guild_with_peers();
        let state = state_with(b, c, guild_id);
        let offer = signed(
            &identity,
            guild_id,
            ControlKind::RtcOffer {
                channel_id: ChannelId([1; 16]),
                to: b_author,
                sdp: "v=0\r\n".to_owned(),
            },
        );

        // Locally originated: only the named author gets it.
        assert_eq!(
            control_route(&state, guild_id, &offer, None),
            ControlRoute::Targeted(b)
        );
        // Received from a relay: deliver locally, fan out nowhere.
        assert_eq!(
            control_route(&state, guild_id, &offer, Some(local)),
            ControlRoute::Broadcast(Vec::new())
        );
        // A target known only in another guild gets nothing.
        let other = GuildId([9; 32]);
        assert_eq!(
            control_route(&state, other, &offer, None),
            ControlRoute::Broadcast(Vec::new())
        );
    }

    #[test]
    fn non_rtc_control_still_broadcasts_to_the_guild() {
        let (guild_id, identity, local, b, c, _, _) = guild_with_peers();
        let state = state_with(b, c, guild_id);
        let typing = signed(
            &identity,
            guild_id,
            ControlKind::Typing {
                channel_id: ChannelId([1; 16]),
                until_ms: 10,
            },
        );

        let mut expected = vec![b, c];
        expected.sort();
        assert_eq!(
            control_route(&state, guild_id, &typing, None),
            ControlRoute::Broadcast(expected.clone())
        );
        // The source never receives its own broadcast back.
        assert_eq!(
            control_route(&state, guild_id, &typing, Some(b)),
            ControlRoute::Broadcast(vec![c])
        );
        assert_eq!(
            control_route(&state, guild_id, &typing, Some(local)),
            ControlRoute::Broadcast(expected)
        );
    }
}

#[cfg(test)]
mod channel_gate_tests {
    use ovvc_core::roles::everyone_role_id;
    use ovvc_core::{EVENT_VERSION, EventBody, RoleWrite, Storage, now_unix, shared_storage};
    use ovvc_store::Store;
    use tempfile::tempdir;

    use super::*;

    struct Fixture {
        store: SharedStorage,
        guild_id: GuildId,
        general: ChannelId,
        secret: ChannelId,
        alice: Identity,
        bob: Identity,
    }

    /// Alice's guild with a visible #general and a hidden #secret, a member
    /// Bob and a role. The #secret deny is on @everyone, so it applies to Bob
    /// without needing a second role-level override.
    fn fixture() -> Fixture {
        let dir = tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let alice = Identity::from_seed([21u8; 32]);
        let bob = Identity::from_seed([22u8; 32]);
        let created = store.create_guild("channel gates", &alice).unwrap();
        let guild_id = created.guild.id;
        let general = created.general.id;
        let (secret, _) = store
            .create_channel_in(
                guild_id,
                "secret",
                ovvc_core::ChannelKind::Text,
                None,
                &alice,
            )
            .unwrap();
        let secret = secret.id;
        store.append_member_joined(guild_id, "bob", &bob).unwrap();
        store.adopt_roster(guild_id, &alice).unwrap();

        let role_event = store
            .append_role_write(
                guild_id,
                RoleWrite::Create {
                    name: "member".to_string(),
                    colour: 0,
                    position: 1,
                    permissions: Permission::VIEW_CHANNEL,
                },
                &alice,
            )
            .unwrap();
        let role_id = match role_event.body.kind {
            EventKind::RoleCreated { role_id, .. } => role_id,
            other => panic!("expected RoleCreated, got {other:?}"),
        };
        store
            .append_role_write(
                guild_id,
                RoleWrite::Assign {
                    role_id,
                    target: bob.author_id(),
                },
                &alice,
            )
            .unwrap();
        store
            .append_role_write(
                guild_id,
                RoleWrite::OverrideSet {
                    role_id: everyone_role_id(guild_id),
                    target_channel: secret,
                    allow: 0,
                    deny: Permission::VIEW_CHANNEL,
                },
                &alice,
            )
            .unwrap();

        store
            .post_message(guild_id, general, "hello general", &alice)
            .unwrap();
        store
            .post_message(guild_id, secret, "hello secret", &alice)
            .unwrap();
        std::mem::forget(dir);
        Fixture {
            store: shared_storage(store),
            guild_id,
            general,
            secret,
            alice,
            bob,
        }
    }

    fn message_by(
        identity: &Identity,
        guild_id: GuildId,
        channel_id: ChannelId,
        body: &str,
        seq: u64,
        lamport: u64,
    ) -> SignedEvent {
        identity
            .sign_body(EventBody {
                version: EVENT_VERSION,
                guild_id,
                channel_id: Some(channel_id),
                author: identity.author_id(),
                seq,
                lamport,
                timestamp: now_unix(),
                prev: None,
                kind: EventKind::Message {
                    body: body.to_string(),
                },
            })
            .unwrap()
    }

    /// A member with `VIEW_CHANNEL` on #general but not #secret syncs #general
    /// and is refused #secret with the stable refusal; the founder gets both.
    #[test]
    fn view_channel_gates_a_channel_sync() {
        let fixture = fixture();
        let Fixture {
            store,
            guild_id,
            general,
            secret,
            alice,
            bob,
        } = &fixture;

        assert!(
            channel_view_gate(store, *guild_id, bob.author_id(), *general).is_none(),
            "bob can view #general"
        );
        let refusal = channel_view_gate(store, *guild_id, bob.author_id(), *secret)
            .expect("bob cannot view #secret");
        assert!(
            refusal.contains("permission denied: view channel"),
            "{refusal}"
        );
        assert!(refusal.contains(&secret.to_string()), "{refusal}");

        // The founder is at u64::MAX on every channel.
        assert!(channel_view_gate(store, *guild_id, alice.author_id(), *general).is_none());
        assert!(channel_view_gate(store, *guild_id, alice.author_id(), *secret).is_none());

        // The gate is what refuses: the store range itself is correct for a
        // caller that may see the channel.
        let page = store
            .lock()
            .unwrap()
            .channel_events_after(*guild_id, *general, SyncCursor::start(), 500, 8 << 20)
            .unwrap();
        assert!(
            page.events
                .iter()
                .any(|event| event.body.kind.message_body() == Some("hello general"))
        );
    }

    /// A cursor minted in #general cannot be replayed against #secret.
    #[test]
    fn a_channel_cursor_is_bound_to_its_channel() {
        let fixture = fixture();
        let Fixture {
            store,
            guild_id,
            general,
            secret,
            ..
        } = &fixture;
        let event = store
            .lock()
            .unwrap()
            .channel_events_after(*guild_id, *general, SyncCursor::start(), 500, 8 << 20)
            .unwrap()
            .events
            .into_iter()
            .find(|event| event.body.kind.message_body() == Some("hello general"))
            .expect("general message");
        let cursor = SyncCursor::after(&event).unwrap();

        assert!(channel_cursor_gate(store, *guild_id, *general, cursor).is_none());
        let refusal = channel_cursor_gate(store, *guild_id, *secret, cursor)
            .expect("a #general cursor must not be accepted for #secret");
        assert!(refusal.contains("does not belong to channel"), "{refusal}");

        // A start cursor has no event id and is valid for any channel.
        assert!(channel_cursor_gate(store, *guild_id, *secret, SyncCursor::start()).is_none());
    }

    /// `Deliver` refuses an event whose author cannot view the channel, and the
    /// receiving node refuses a content event its own identity cannot view.
    #[test]
    fn deliver_is_channel_gated_on_both_ends() {
        let fixture = fixture();
        let Fixture {
            store,
            guild_id,
            general,
            secret,
            alice,
            bob,
        } = &fixture;
        let from_bob = message_by(bob, *guild_id, *secret, "bob in secret", 0, 10);
        assert!(
            deliver_channel_gate(store, *guild_id, &from_bob).is_some(),
            "bob may not write into #secret"
        );
        let in_general = message_by(bob, *guild_id, *general, "bob in general", 0, 11);
        assert!(deliver_channel_gate(store, *guild_id, &in_general).is_none());

        // The founder's event in #secret is valid for its author, but the
        // receiving member still cannot view the channel.
        let from_alice = message_by(alice, *guild_id, *secret, "alice in secret", 0, 12);
        assert!(deliver_channel_gate(store, *guild_id, &from_alice).is_none());
        assert!(
            receiver_channel_gate(store, *guild_id, bob.author_id(), &from_alice).is_some(),
            "bob's local store must not accept #secret content"
        );
        assert!(receiver_channel_gate(store, *guild_id, alice.author_id(), &from_alice).is_none());
    }

    /// Guild-wide sync still carries channels, members and roles, keeps a
    /// hidden channel's content out, and includes visible content.
    #[test]
    fn guild_sync_is_skeleton_plus_visible_content() {
        let fixture = fixture();
        let Fixture {
            store,
            guild_id,
            general,
            secret: _,
            alice,
            bob,
        } = &fixture;

        let (events, _more, _next) =
            guild_sync_page(store, *guild_id, bob.author_id(), SyncCursor::start(), 500).unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event.body.kind, EventKind::ChannelCreated { .. })),
            "a member still gets the channel structure"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event.body.kind, EventKind::MemberJoined { .. })),
            "a member still gets the roster"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event.body.kind, EventKind::RoleCreated { .. })),
            "a member still gets the roles"
        );
        assert!(
            events
                .iter()
                .any(|event| event.body.channel_id == Some(*general)
                    && event.body.kind.message_body() == Some("hello general")),
            "a visible channel's content is still delivered"
        );
        assert!(
            !events
                .iter()
                .any(|event| event.body.kind.message_body() == Some("hello secret")),
            "a hidden channel's content must not ride guild-wide sync"
        );

        // The founder sees both channels' content.
        let (founder_events, _more, _next) = guild_sync_page(
            store,
            *guild_id,
            alice.author_id(),
            SyncCursor::start(),
            500,
        )
        .unwrap();
        assert!(
            founder_events
                .iter()
                .any(|event| event.body.kind.message_body() == Some("hello secret"))
        );
    }
}

#[cfg(test)]
mod media_tests {
    use futures::io::Cursor;
    use libp2p::request_response::Codec as _;
    use ovvc_media::MediaKind;

    use super::*;

    fn channel() -> ChannelId {
        ChannelId([3; 16])
    }

    fn packet(channel_id: ChannelId, seq: u16) -> MediaPacket {
        MediaPacket::new(
            MediaKind::Audio,
            CallId::for_channel(channel_id),
            AuthorId([4; 32]),
            seq,
            1_700_000_000_000,
            vec![9, 8, 7, 6],
        )
        .expect("packet")
    }

    /// Media rides the same cbor codec as the rest of the protocol, so the
    /// packet must survive the exact encode/decode path `rr` uses.
    #[tokio::test]
    async fn media_request_round_trips_through_the_cbor_codec() {
        let channel_id = channel();
        let packet = packet(channel_id, 513);
        let request = WireRequest::Media {
            channel_id,
            packet: packet.clone(),
        };

        let mut codec = cbor::codec::Codec::<WireRequest, WireResponse>::default();
        let protocol = StreamProtocol::new(PROTOCOL);
        let mut out = Cursor::new(Vec::new());
        codec
            .write_request(&protocol, &mut out, request)
            .await
            .expect("encode media request");
        let encoded = out.into_inner();
        assert!(!encoded.is_empty());

        let mut input = Cursor::new(encoded);
        let decoded = codec
            .read_request(&protocol, &mut input)
            .await
            .expect("decode media request");
        match decoded {
            WireRequest::Media {
                channel_id: decoded_channel,
                packet: decoded_packet,
            } => {
                assert_eq!(decoded_channel, channel_id);
                assert_eq!(decoded_packet, packet);
            }
            other => panic!("expected a media request, got {other:?}"),
        }
    }

    #[test]
    fn a_wrong_call_id_fails_the_inbound_check() {
        let other_channel = ChannelId([7; 16]);
        // A packet whose call id belongs to another channel is refused for
        // this one, which is what `handle_request` does before emitting it.
        let foreign = packet(other_channel, 1);
        assert!(!media_packet_is_for_call(channel(), &foreign));
        // The genuine pairing passes the same check.
        let genuine = packet(channel(), 1);
        assert!(media_packet_is_for_call(channel(), &genuine));
    }

    #[test]
    fn media_targets_are_deduped_and_capped() {
        let peers: Vec<PeerId> = (0..MAX_MEDIA_TARGETS + 8)
            .map(|_| PeerId::random())
            .collect();
        let mut targets = peers.clone();
        targets.extend(peers.iter().copied());
        let unique = media_targets(targets);
        assert_eq!(unique.len(), MAX_MEDIA_TARGETS);
        let mut seen = HashSet::new();
        for peer in &unique {
            assert!(seen.insert(*peer), "a duplicate target survived");
        }
        assert_eq!(unique, peers[..MAX_MEDIA_TARGETS].to_vec());
    }
}

#[cfg(test)]
mod low_bandwidth_tests {
    use super::*;
    use ovvc_core::EVENT_VERSION;

    fn event(body_text: &str) -> SignedEvent {
        let identity = Identity::from_seed([11u8; 32]);
        identity
            .sign_body(ovvc_core::EventBody {
                version: EVENT_VERSION,
                guild_id: GuildId([1u8; 32]),
                channel_id: Some(ChannelId([2u8; 16])),
                author: identity.author_id(),
                seq: 0,
                lamport: 0,
                timestamp: 0,
                prev: None,
                kind: EventKind::Message {
                    body: body_text.to_string(),
                },
            })
            .expect("sign")
    }

    fn page() -> WireResponse {
        WireResponse::Events {
            events: vec![event(&"a compressible sync page ".repeat(200))],
            more: false,
            next: None,
        }
    }

    #[test]
    fn the_guild_protocol_is_five_and_names_four_as_legacy() {
        assert_eq!(PROTOCOL, "/ovvc/5");
        assert_eq!(PROTOCOL_LEGACY, "/ovvc/4");
    }

    #[test]
    fn compression_round_trips_a_sync_page_identically() {
        let original = page();
        let wrapped = wrap_response(original.clone(), Some(LowBandwidthTransport::new()));
        assert!(
            matches!(wrapped, WireResponse::Compressed { .. }),
            "a large page must compress"
        );
        let decoded = unwrap_response(wrapped).expect("decompress");
        assert_eq!(decoded, original);
    }

    #[test]
    fn default_settings_never_wrap_a_page() {
        let original = page();
        // `None` means the profile is off, which is the default node.
        assert_eq!(wrap_response(original.clone(), None), original);
    }

    #[test]
    fn a_small_response_is_not_wrapped() {
        let response = WireResponse::Ack;
        assert_eq!(
            wrap_response(response.clone(), Some(LowBandwidthTransport::new())),
            response
        );
    }

    #[test]
    fn a_corrupt_compressed_frame_is_refused_not_a_panic() {
        let wrapped = wrap_response(page(), Some(LowBandwidthTransport::new()));
        let WireResponse::Compressed {
            algorithm,
            original_len,
            mut payload,
        } = wrapped
        else {
            panic!("expected a compressed frame");
        };
        let middle = payload.len() / 2;
        payload[middle] ^= 0xff;
        let corrupt = WireResponse::Compressed {
            algorithm,
            original_len,
            payload,
        };
        assert!(unwrap_response(corrupt).is_err());
    }

    #[test]
    fn a_nested_compressed_frame_is_refused() {
        let inner = page();
        let bytes = postcard::to_allocvec(&inner).unwrap();
        let frame = crate::frame::compress(&bytes).expect("compresses");
        let inner_wrapped = WireResponse::Compressed {
            algorithm: frame.algorithm,
            original_len: frame.original_len,
            payload: frame.payload,
        };
        let bytes = postcard::to_allocvec(&inner_wrapped).unwrap();
        // Encode the outer frame directly: the inner payload is already
        // compressed, so the size-aware helper would (correctly) decline to
        // wrap it again. The receiver must still refuse it.
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut encoder, &bytes).unwrap();
        let payload = encoder.finish().unwrap();
        let outer = WireResponse::Compressed {
            algorithm: crate::frame::ALGORITHM_DEFLATE,
            original_len: bytes.len() as u32,
            payload,
        };
        assert!(unwrap_response(outer).is_err());
    }
}
