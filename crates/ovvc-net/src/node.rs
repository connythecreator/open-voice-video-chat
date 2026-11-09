use std::collections::{HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use futures::StreamExt;
use libp2p::connection_limits::{self, ConnectionLimits};
use libp2p::kad::store::MemoryStore;
use libp2p::multiaddr::Protocol;
use libp2p::request_response::OutboundRequestId;
use libp2p::request_response::{self, ProtocolSupport, cbor};
use libp2p::swarm::DialError;
use libp2p::swarm::behaviour::toggle::Toggle;
use libp2p::swarm::dial_opts::{DialOpts, PeerCondition};
use libp2p::swarm::{NetworkBehaviour, SwarmEvent};
use libp2p::{
    Multiaddr, PeerId, StreamProtocol, Swarm, SwarmBuilder, dcutr, identify, kad, mdns, noise,
    ping, relay, tcp, upnp, yamux,
};
use ovvc_control::{ControlFrame, ReplayGuard, now_ms};
use ovvc_core::{AuthorId, EventId, GuildId, Identity, SharedStorage, SignedEvent, SyncCursor};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::announce::{Announcement, MAX_ANNOUNCED_ADDRESSES};
use crate::peer_id_for_author;

const PROTOCOL: &str = "/ovvc/1";
const SYNC_BATCH: u32 = 500;
/// Keep one sync response comfortably below the request-response codec's
/// response limit (10 MiB) and small enough that a slow page does not stall
/// the event loop. A single oversized event is still sent on its own.
const SYNC_MAX_BYTES: usize = 768 * 1024;
/// A single sync walk may not page forever. If it does, restart from the
/// beginning after a pause; duplicate events are cheap because imports dedupe.
const SYNC_MAX_PAGES: u32 = 200;
const SYNC_RETRY_DELAY: Duration = Duration::from_secs(2);
/// Safety net: periodically re-walk a peer's history even when nothing failed.
/// Incoming deliveries are already live; this closes any gap left by a lost
/// delivery or a page that raced a concurrent write.
const SYNC_RESYNC_INTERVAL: Duration = Duration::from_secs(300);
const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(1);
/// A guild peer that drops is redialled automatically, with exponential
/// backoff. Without this a chat left open overnight stays silent after one
/// network blip: mDNS re-announces a peer roughly every six minutes and only
/// for hosts on the same link.
const RECONNECT_MIN: Duration = Duration::from_secs(3);
const RECONNECT_MAX: Duration = Duration::from_secs(60);
/// A rejected or lost `Deliver` is retried a few times with backoff. Most
/// rejections are ordering: a message can arrive before the `ChannelCreated`
/// event it depends on, and the retry succeeds once that lands. The periodic
/// resync is the final backstop.
const DELIVERY_RETRY_BASE: Duration = Duration::from_secs(2);
const DELIVERY_MAX_ATTEMPTS: u32 = 6;
/// A connected peer that never completes Hello (it does not speak the
/// protocol, or keeps failing the exchange) is dropped after this many tries
/// instead of being asked every two seconds forever.
const HELLO_MAX_ATTEMPTS: u32 = 5;
/// An event the store keeps rejecting while syncing is skipped only after this
/// many attempts. A transient failure (disk, ordering) must not silently lose
/// an event that a later attempt would accept.
const SYNC_REJECT_MAX_ATTEMPTS: u32 = 3;
/// Private Kademlia namespace: ovvc nodes never join the public IPFS DHT.
const KAD_PROTOCOL: &str = "/ovvc/kad/1";
const ANNOUNCE_TTL_SECS: u64 = 3600;
const ANNOUNCE_REPUBLISH: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Serialize, Deserialize)]
enum WireRequest {
    Hello {
        guild_id: GuildId,
        listen_addrs: Vec<String>,
    },
    Sync {
        guild_id: GuildId,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum WireResponse {
    Hello {
        guild_id: GuildId,
        listen_addrs: Vec<String>,
    },
    Events {
        events: Vec<SignedEvent>,
        more: bool,
    },
    Ack,
    Error {
        message: String,
    },
}

#[derive(NetworkBehaviour)]
struct Behaviour {
    mdns: mdns::tokio::Behaviour,
    identify: identify::Behaviour,
    ping: ping::Behaviour,
    upnp: Toggle<upnp::tokio::Behaviour>,
    relay_client: relay::client::Behaviour,
    dcutr: dcutr::Behaviour,
    kad: kad::Behaviour<MemoryStore>,
    rr: cbor::Behaviour<WireRequest, WireResponse>,
    limits: connection_limits::Behaviour,
}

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
    AddExternalAddr(Multiaddr),
    Lookup(AuthorId),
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
}

pub struct NodeHandle {
    pub peer_id: PeerId,
    command_tx: mpsc::UnboundedSender<NodeCommand>,
}

impl NodeHandle {
    pub fn broadcast(&self, event: SignedEvent) {
        let _ = self.command_tx.send(NodeCommand::Broadcast(event));
    }

    /// Send an ephemeral control frame to every connected peer in this guild.
    pub fn send_control(&self, frame: ControlFrame) {
        let _ = self.command_tx.send(NodeCommand::Control(frame));
    }

    /// Look up an author's announced addresses in the DHT and dial them.
    pub fn lookup(&self, author: AuthorId) {
        let _ = self.command_tx.send(NodeCommand::Lookup(author));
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

pub async fn start(
    config: NodeConfig,
    event_tx: mpsc::UnboundedSender<NodeEvent>,
) -> Result<NodeHandle> {
    // The author identity and the transport identity are derived from the same
    // ed25519 seed, which is what lets a peer id pin an author id.
    let author = Identity::from_seed(config.identity_seed);
    let mut seed = config.identity_seed;
    let keypair = libp2p::identity::Keypair::ed25519_from_bytes(&mut seed)
        .context("creating libp2p identity")?;
    let peer_id = keypair.public().to_peer_id();
    let enable_upnp = config.enable_upnp;

    let mut swarm = SwarmBuilder::with_existing_identity(keypair)
        .with_tokio()
        .with_tcp(
            tcp::Config::default(),
            noise::Config::new,
            yamux::Config::default,
        )?
        .with_relay_client(noise::Config::new, yamux::Config::default)?
        .with_behaviour(move |key, relay_client| {
            let mdns =
                mdns::tokio::Behaviour::new(mdns::Config::default(), key.public().to_peer_id())
                    .map_err(|error| Box::new(error) as Box<dyn std::error::Error + Send + Sync>)?;
            let identify = identify::Behaviour::new(identify::Config::new(
                "/ovvc/identify/1".to_string(),
                key.public(),
            ));
            let ping = ping::Behaviour::new(ping::Config::new());
            let upnp = Toggle::from(enable_upnp.then(upnp::tokio::Behaviour::default));
            let dcutr = dcutr::Behaviour::new(key.public().to_peer_id());
            let mut kad_config = kad::Config::new(StreamProtocol::new(KAD_PROTOCOL));
            kad_config.set_query_timeout(Duration::from_secs(60));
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
            let limits = connection_limits::Behaviour::new(
                ConnectionLimits::default()
                    .with_max_pending_outgoing(Some(8))
                    .with_max_pending_incoming(Some(16))
                    .with_max_established_incoming(Some(64))
                    .with_max_established_outgoing(Some(64))
                    .with_max_established(Some(128))
                    .with_max_established_per_peer(Some(2)),
            );
            Ok(Behaviour {
                mdns,
                identify,
                ping,
                upnp,
                relay_client,
                dcutr,
                kad,
                rr,
                limits,
            })
        })?
        .with_swarm_config(|cfg| cfg.with_idle_connection_timeout(Duration::from_secs(120)))
        .build();

    if config.listen.is_empty() {
        swarm.listen_on("/ip4/0.0.0.0/tcp/0".parse()?)?;
    } else {
        for address in &config.listen {
            swarm.listen_on(address.clone())?;
        }
    }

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
    let mut initial: HashMap<PeerId, Vec<Multiaddr>> = HashMap::new();
    for address in &config.dial {
        add_routing_multiaddr(&mut swarm, address);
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
    // Seeds the routing table once at least one address is known; a no-op
    // otherwise and re-attempted on every established connection.
    let _ = swarm.behaviour_mut().kad.bootstrap();

    let (command_tx, command_rx) = mpsc::unbounded_channel();
    let guild_id = config.guild_id;
    let store = config.store;
    let enable_natpmp = config.enable_natpmp;
    tokio::spawn(run(
        swarm,
        guild_id,
        store,
        author,
        command_rx,
        command_tx.clone(),
        event_tx,
        initial,
        HashSet::new(),
        enable_natpmp,
    ));

    Ok(NodeHandle {
        peer_id,
        command_tx,
    })
}

#[allow(clippy::too_many_arguments)]
async fn run(
    mut swarm: Swarm<Behaviour>,
    guild_id: GuildId,
    store: SharedStorage,
    author: Identity,
    mut command_rx: mpsc::UnboundedReceiver<NodeCommand>,
    command_tx: mpsc::UnboundedSender<NodeCommand>,
    event_tx: mpsc::UnboundedSender<NodeEvent>,
    initial: HashMap<PeerId, Vec<Multiaddr>>,
    mut listen_addrs: HashSet<Multiaddr>,
    enable_natpmp: bool,
) {
    let local_peer = *swarm.local_peer_id();
    let mut state = NodeState::default();
    for (peer, addresses) in initial {
        state.wanted.insert(peer);
        if let Some(error) = dial_peer_addrs(&mut swarm, &mut state, peer, addresses, false) {
            let _ = event_tx.send(NodeEvent::Error(error));
        }
    }
    let mut natpmp_ports = HashSet::new();
    // Dropped when `run` exits. NAT-PMP workers watch it so a shutdown does
    // not leave one task (holding channel senders open) per listen port.
    let (_natpmp_shutdown, natpmp_shutdown_rx) = tokio::sync::watch::channel(());
    let mut publish_interval = tokio::time::interval(ANNOUNCE_REPUBLISH);
    publish_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut maintenance_interval = tokio::time::interval(MAINTENANCE_INTERVAL);
    maintenance_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_resync = Instant::now();

    loop {
        tokio::select! {
            command = command_rx.recv() => {
                match command {
                    Some(NodeCommand::Broadcast(event)) => {
                        forward_event(&mut swarm, &mut state, guild_id, &event, None);
                    }
                    Some(NodeCommand::Control(frame)) => {
                        forward_control(&mut swarm, &state, guild_id, &frame, None);
                    }
                    Some(NodeCommand::AddExternalAddr(address)) => {
                        swarm.add_external_address(address.clone());
                        let _ = event_tx.send(NodeEvent::ExternalAddr(address));
                        publish_announcement(&mut swarm, &author, &listen_addrs);
                    }
                    Some(NodeCommand::Lookup(author_id)) => {
                        let id = swarm
                            .behaviour_mut()
                            .kad
                            .get_record(record_key_for_author(author_id));
                        state.lookups.insert(id, author_id);
                        let _ = event_tx.send(NodeEvent::LookingUp(author_id));
                    }
                    Some(NodeCommand::Shutdown) | None => break,
                }
            }
            _ = publish_interval.tick() => {
                publish_announcement(&mut swarm, &author, &listen_addrs);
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
            }
            event = swarm.select_next_some() => {
                match event {
                    SwarmEvent::NewListenAddr { address, .. } => {
                        listen_addrs.insert(address.clone());
                        if enable_natpmp
                            && let Some(port) = tcp_port(&address)
                            && natpmp_ports.insert(port)
                        {
                            tokio::spawn(natpmp_worker(
                                port,
                                command_tx.clone(),
                                event_tx.clone(),
                                natpmp_shutdown_rx.clone(),
                            ));
                        }
                        let _ = event_tx.send(NodeEvent::Listening(address));
                        publish_announcement(&mut swarm, &author, &listen_addrs);
                    }
                    SwarmEvent::ConnectionEstablished {
                        peer_id,
                        endpoint,
                        num_established,
                        ..
                    } => {
                        if peer_id == local_peer {
                            continue;
                        }
                        add_routing_address(
                            &mut swarm,
                            peer_id,
                            endpoint.get_remote_address(),
                        );
                        // Per-peer work is done once, not once per redundant
                        // connection. libp2p allows several per peer.
                        if num_established.get() > 1 {
                            continue;
                        }
                        // Reaching a peer cancels a pending redial, but does
                        // not reset the backoff: a peer that completes the
                        // upgrade and immediately drops would otherwise be
                        // redialled every few seconds forever. A successful
                        // Hello (or sync) is the signal that it is healthy.
                        state.reconnect_at.remove(&peer_id);
                        let _ = swarm.behaviour_mut().kad.bootstrap();
                        // Announce once a peer exists, so nodes that started
                        // with no reachable neighbours still publish a record.
                        publish_announcement(&mut swarm, &author, &listen_addrs);
                        let _ = event_tx.send(NodeEvent::PeerConnected(peer_id));
                        // Only the dialer introduces itself. An inbound peer
                        // has not shown that it knows this guild; sending the
                        // first Hello hands it the guild id and our listen
                        // addresses, which would make guild membership a
                        // bearer token that any network neighbour can learn
                        // simply by connecting. A legitimate inbound peer
                        // dialled us from an invite and therefore already
                        // knows the guild id, so it sends Hello first.
                        if endpoint.is_dialer()
                            && !state.peer_guilds.contains_key(&peer_id)
                            && !hello_in_flight(&state, &peer_id)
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
                        num_established,
                        ..
                    } => {
                        // Only forget the peer when its last connection is gone.
                        if peer_id == local_peer || num_established > 0 {
                            continue;
                        }
                        state.peer_guilds.remove(&peer_id);
                        state.synced.remove(&peer_id);
                        state.sync_retry.remove(&peer_id);
                        state.sync_attempts.remove(&peer_id);
                        state.hello_retry.remove(&peer_id);
                        state.sync_heads.remove(&peer_id);
                        state.pending_sync.retain(|_, pending| pending.peer != peer_id);
                        state.hello_in_flight.retain(|_, hello_peer| *hello_peer != peer_id);
                        // Known addresses are deliberately kept: they are what
                        // the automatic redial uses.
                        if state.wanted.contains(&peer_id) {
                            state
                                .reconnect_at
                                .insert(peer_id, Instant::now() + RECONNECT_MIN);
                        }
                        let _ = event_tx.send(NodeEvent::PeerDisconnected(peer_id));
                    }
                    SwarmEvent::OutgoingConnectionError { peer_id, error, .. } => {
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
                            // mDNS only proves the peer is on this link; it
                            // becomes a wanted guild peer once Hello agrees on
                            // the guild.
                            let _ = dial_peer_addrs(&mut swarm, &mut state, peer, [address], false);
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
                            );
                        }
                    }
                    SwarmEvent::Behaviour(BehaviourEvent::Upnp(upnp::Event::NewExternalAddr(
                        address,
                    ))) => {
                        swarm.add_external_address(address.clone());
                        let _ = event_tx.send(NodeEvent::ExternalAddr(address));
                        publish_announcement(&mut swarm, &author, &listen_addrs);
                    }
                    SwarmEvent::Behaviour(BehaviourEvent::Upnp(
                        upnp::Event::ExpiredExternalAddr(address),
                    )) => {
                        swarm.remove_external_address(&address);
                        let _ = event_tx.send(NodeEvent::ExternalAddrRemoved(address));
                    }
                    SwarmEvent::Behaviour(BehaviourEvent::Upnp(upnp::Event::GatewayNotFound)) => {
                        let _ = event_tx.send(NodeEvent::Error(
                            "UPnP gateway not found".to_string(),
                        ));
                    }
                    SwarmEvent::Behaviour(BehaviourEvent::Upnp(
                        upnp::Event::NonRoutableGateway,
                    )) => {
                        let _ = event_tx.send(NodeEvent::Error(
                            "UPnP gateway is not publicly routable".to_string(),
                        ));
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

/// Per-node transport state.
///
/// Everything here is scoped to the current connection set. A disconnect
/// clears the peer's entries so a reconnect starts from a clean slate; a
/// failed sync keeps its cursor so the retry resumes rather than restarts.
#[derive(Default)]
struct NodeState {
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
    reconnect_at: HashMap<PeerId, Instant>,
    reconnect_attempts: HashMap<PeerId, u32>,
    /// In-flight `Deliver` requests, kept with the event so a rejection or a
    /// lost request can be retried instead of silently dropped.
    deliveries: HashMap<OutboundRequestId, (PeerId, SignedEvent, u32)>,
    delivery_retries: Vec<PendingDelivery>,
    /// Ephemeral control frames are deduplicated here before they reach the
    /// daemon, which keeps its own per-session guard for membership rules.
    control_replay: ReplayGuard,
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

fn schedule_delivery_retry(state: &mut NodeState, peer: PeerId, event: SignedEvent, attempts: u32) {
    if attempts >= DELIVERY_MAX_ATTEMPTS {
        return;
    }
    let delay = DELIVERY_RETRY_BASE
        .saturating_mul(1u32 << attempts.min(4))
        .min(RECONNECT_MAX);
    state.delivery_retries.push(PendingDelivery {
        at: Instant::now() + delay,
        peer,
        event,
        attempts: attempts + 1,
    });
}

fn hello_in_flight(state: &NodeState, peer: &PeerId) -> bool {
    state.hello_in_flight.values().any(|value| value == peer)
}

fn sync_in_flight(state: &NodeState, peer: &PeerId) -> bool {
    state
        .pending_sync
        .values()
        .any(|pending| pending.peer == *peer)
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
    let delay = SYNC_RETRY_DELAY
        .saturating_mul(1u32 << (*attempts).min(4))
        .min(RECONNECT_MAX);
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
    for peer in targets {
        // Tracked so a rejected or lost delivery is retried instead of
        // silently losing the message until the periodic sweep.
        send_delivery(swarm, state, peer, event.clone(), 0);
    }
}

fn forward_control(
    swarm: &mut Swarm<Behaviour>,
    state: &NodeState,
    guild_id: GuildId,
    frame: &ControlFrame,
    source: Option<PeerId>,
) {
    let targets: Vec<PeerId> = state
        .peer_guilds
        .iter()
        .filter(|(peer, guild)| **guild == guild_id && Some(**peer) != source)
        .map(|(peer, _)| *peer)
        .collect();
    for peer in targets {
        let request = WireRequest::Control {
            frame: frame.clone(),
        };
        // Control frames are ephemeral: a lost one is replaced by the next
        // heartbeat, typing tick or roster snapshot, so there is no retry.
        swarm.behaviour_mut().rr.send_request(&peer, request);
    }
}

/// Import an event from `source`, tell the frontend, and forward it.
///
/// Returns whether the event was new (`Ok(false)` for a duplicate). An event
/// the store rejects is an error for the sender too: reporting it as an `Ack`
/// would tell the sender the message arrived while it was thrown away.
fn import_and_announce(
    swarm: &mut Swarm<Behaviour>,
    state: &mut NodeState,
    store: &SharedStorage,
    event_tx: &mpsc::UnboundedSender<NodeEvent>,
    guild_id: GuildId,
    event: SignedEvent,
    source: Option<PeerId>,
) -> std::result::Result<bool, String> {
    match store
        .lock()
        .expect("store mutex poisoned")
        .import_event(event.clone())
    {
        Ok(imported) => {
            if imported {
                // Every event kind reaches the frontend: messages render,
                // member events update names and presence, channel events
                // update panes.
                let _ = event_tx.send(NodeEvent::Event(event.clone()));
                forward_event(swarm, state, guild_id, &event, source);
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
        if swarm.is_connected(&peer)
            && !state.peer_guilds.contains_key(&peer)
            && !hello_in_flight(state, &peer)
        {
            send_hello(swarm, state, guild_id, listen_addrs, &peer);
        }
    }

    let (due_deliveries, later_deliveries): (Vec<_>, Vec<_>) =
        std::mem::take(&mut state.delivery_retries)
            .into_iter()
            .partition(|retry| retry.at <= now);
    state.delivery_retries = later_deliveries;
    for retry in due_deliveries {
        if state.peer_guilds.get(&retry.peer) == Some(&guild_id) && swarm.is_connected(&retry.peer)
        {
            send_delivery(swarm, state, retry.peer, retry.event, retry.attempts);
        } else if state.wanted.contains(&retry.peer) {
            // The peer is temporarily away. Hold the retry until it is back
            // rather than dropping a message it has never seen.
            state.delivery_retries.push(PendingDelivery {
                at: now + RECONNECT_MIN,
                ..retry
            });
        }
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
        let delay = RECONNECT_MIN
            .saturating_mul(1u32 << (*attempts).min(4))
            .min(RECONNECT_MAX);
        *attempts = attempts.saturating_add(1);
        state.reconnect_at.insert(peer, now + delay);
        let Some(addresses) = state.known_addrs.get(&peer).cloned() else {
            continue;
        };
        if addresses.is_empty() {
            continue;
        }
        let _ = dial_peer_addrs(swarm, state, peer, addresses, false);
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
        request_response::Event::Message { peer, message, .. } => match message {
            request_response::Message::Request {
                request, channel, ..
            } => {
                let (response, disconnect) = handle_request(
                    swarm,
                    store,
                    event_tx,
                    guild_id,
                    listen_addrs,
                    state,
                    &peer,
                    request,
                );
                let _ = swarm.behaviour_mut().rr.send_response(channel, response);
                if disconnect {
                    let _ = swarm.disconnect_peer_id(peer);
                }
            }
            request_response::Message::Response {
                request_id,
                response,
            } => {
                handle_response(
                    swarm, store, event_tx, guild_id, state, request_id, peer, response,
                );
            }
        },
        request_response::Event::OutboundFailure {
            request_id,
            peer,
            error,
            ..
        } => {
            let was_hello = state.hello_in_flight.remove(&request_id).is_some();
            if let Some(pending) = state.pending_sync.remove(&request_id) {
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
                    // mDNS) will never answer this protocol. Stop asking and
                    // drop the connection.
                    state.hello_retry.remove(&peer);
                    state.hello_attempts.remove(&peer);
                    let _ = swarm.disconnect_peer_id(peer);
                } else if swarm.is_connected(&peer) {
                    let attempts = state.hello_attempts.entry(peer).or_insert(0);
                    *attempts = attempts.saturating_add(1);
                    if *attempts >= HELLO_MAX_ATTEMPTS {
                        let _ = event_tx.send(NodeEvent::Error(format!(
                            "giving up on the handshake with {peer} after {attempts} attempts"
                        )));
                        state.hello_retry.remove(&peer);
                        let _ = swarm.disconnect_peer_id(peer);
                    } else {
                        state
                            .hello_retry
                            .insert(peer, Instant::now() + SYNC_RETRY_DELAY);
                    }
                } else {
                    // The peer is gone; ConnectionClosed schedules the redial.
                    state.hello_retry.remove(&peer);
                }
            } else if let Some((peer, event, attempts)) = state.deliveries.remove(&request_id) {
                // A delivery that never got an answer is retried; the periodic
                // resync is the backstop if every attempt fails.
                schedule_delivery_retry(state, peer, event, attempts);
            }
        }
        request_response::Event::InboundFailure { peer, error, .. } => {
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
        request_response::Event::ResponseSent { .. } => {}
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
    request: WireRequest,
) -> (WireResponse, bool) {
    match request {
        WireRequest::Hello {
            guild_id: peer_guild,
            listen_addrs: peer_addrs,
        } => {
            if peer_guild != guild_id {
                // Do not answer a guild probe with our own guild id. Two
                // nodes in different guilds must not keep a connection alive:
                // every sync or delivery between them would fail. Nor may
                // they be redialled: forget the peer entirely.
                state.wanted.remove(peer);
                state.known_addrs.remove(peer);
                state.reconnect_at.remove(peer);
                state.peer_guilds.remove(peer);
                return (
                    WireResponse::Error {
                        message: "guild mismatch".to_string(),
                    },
                    true,
                );
            }
            state.peer_guilds.insert(*peer, peer_guild);
            state.wanted.insert(*peer);
            // Record the peer's addresses for future dials. The peer is
            // already connected, so this does not open another connection.
            let _ = dial_peer_addrs(swarm, state, *peer, parse_addrs(&peer_addrs), false);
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
                return (
                    WireResponse::Error {
                        message: "guild mismatch".to_string(),
                    },
                    false,
                );
            }
            let limit = (limit.max(1) as usize).min(SYNC_BATCH as usize);
            match store.lock().expect("store mutex poisoned").events_after(
                guild_id,
                cursor,
                limit,
                SYNC_MAX_BYTES,
            ) {
                Ok(page) => (
                    WireResponse::Events {
                        events: page.events,
                        more: page.more,
                    },
                    false,
                ),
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
                return (
                    WireResponse::Error {
                        message: "guild mismatch".to_string(),
                    },
                    false,
                );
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
            forward_control(swarm, state, guild_id, &frame, Some(*peer));
            let _ = event_tx.send(NodeEvent::Control(frame));
            (WireResponse::Ack, false)
        }
        WireRequest::Deliver { event } => {
            if event.body.guild_id != guild_id {
                return (
                    WireResponse::Error {
                        message: "guild mismatch".to_string(),
                    },
                    false,
                );
            }
            match import_and_announce(swarm, state, store, event_tx, guild_id, event, Some(*peer)) {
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
fn handle_response(
    swarm: &mut Swarm<Behaviour>,
    store: &SharedStorage,
    event_tx: &mpsc::UnboundedSender<NodeEvent>,
    guild_id: GuildId,
    state: &mut NodeState,
    request_id: OutboundRequestId,
    peer: PeerId,
    response: WireResponse,
) {
    state.hello_in_flight.remove(&request_id);
    let pending = state.pending_sync.remove(&request_id);
    let delivered = state.deliveries.remove(&request_id);

    match response {
        WireResponse::Hello {
            guild_id: peer_guild,
            listen_addrs,
        } => {
            if peer_guild != guild_id {
                let _ = event_tx.send(NodeEvent::Error(format!(
                    "{peer} is in a different guild; disconnected"
                )));
                state.wanted.remove(&peer);
                state.known_addrs.remove(&peer);
                state.reconnect_at.remove(&peer);
                state.peer_guilds.remove(&peer);
                let _ = swarm.disconnect_peer_id(peer);
                return;
            }
            state.peer_guilds.insert(peer, peer_guild);
            state.wanted.insert(peer);
            state.reconnect_at.remove(&peer);
            state.reconnect_attempts.remove(&peer);
            // A completed Hello is the signal that a peer is healthy, so its
            // reconnect backoff starts fresh.
            state.hello_attempts.remove(&peer);
            let _ = dial_peer_addrs(swarm, state, peer, parse_addrs(&listen_addrs), false);
            if !sync_in_flight(state, &peer) {
                start_sync(swarm, state, guild_id, &peer, SyncCursor::start(), 0);
            }
        }
        WireResponse::Events { events, more } => {
            let Some(pending) = pending else {
                // A late page from a walk we already gave up on.
                return;
            };
            let mut cursor = pending.cursor;
            let mut usable = 0u32;
            let mut blocked = false;
            for event in events {
                if event.body.guild_id != guild_id {
                    let _ = event_tx.send(NodeEvent::Error(format!(
                        "ignored event for a different guild from {peer}"
                    )));
                    continue;
                }
                let next = match SyncCursor::after(&event) {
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
                match import_and_announce(
                    swarm,
                    state,
                    store,
                    event_tx,
                    guild_id,
                    event,
                    Some(peer),
                ) {
                    Ok(_) => {
                        state.sync_rejects.remove(&event_id);
                        cursor = next;
                        usable += 1;
                    }
                    Err(_) => {
                        let attempts = state.sync_rejects.entry(event_id).or_insert(0);
                        *attempts = attempts.saturating_add(1);
                        if *attempts >= SYNC_REJECT_MAX_ATTEMPTS {
                            // The store keeps refusing this event. Holding the
                            // cursor here would block every later event from
                            // this peer, so skip it having reported each
                            // attempt. A later resync can still re-fetch it.
                            state.sync_rejects.remove(&event_id);
                            cursor = next;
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

            if usable > 0 && !blocked {
                state.sync_attempts.remove(&peer);
            }

            if blocked {
                // Resume from the last accepted event so the refused one is
                // retried instead of being left behind the cursor.
                schedule_sync_retry(state, peer, cursor, pending.page);
            } else if more {
                if usable == 0 {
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
        WireResponse::Ack => {}
        WireResponse::Error { message } => {
            let _ = event_tx.send(NodeEvent::Error(format!("{peer}: {message}")));
            if message.contains("guild mismatch") {
                // Retrying cannot fix a peer that is in another guild; the
                // Hello exchange normally prevents this, but a stale invite or
                // a reused address must not turn into a retry loop. Forget it
                // entirely so the reconnect loop stops dialling it too.
                state.peer_guilds.remove(&peer);
                state.sync_retry.remove(&peer);
                state.wanted.remove(&peer);
                state.known_addrs.remove(&peer);
                state.reconnect_at.remove(&peer);
                let _ = swarm.disconnect_peer_id(peer);
            } else if let Some(pending) = pending {
                schedule_sync_retry(state, peer, pending.cursor, pending.page);
            } else if let Some(delivery) = delivered {
                let (delivered_peer, event, attempts) = delivery;
                schedule_delivery_retry(state, delivered_peer, event, attempts);
            }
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
            let _ = dial_peer_addrs(swarm, state, peer, addresses.iter().cloned(), false);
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
) {
    let mut seen = HashSet::new();
    let mut addresses: Vec<String> = listen_addrs
        .iter()
        .chain(swarm.external_addresses())
        .map(ToString::to_string)
        .filter(|address| is_dialable(address))
        .filter(|address| seen.insert(address.clone()))
        .collect();
    addresses = prefer_non_loopback(addresses);
    if addresses.is_empty() {
        return;
    }
    addresses.sort();
    addresses.truncate(MAX_ANNOUNCED_ADDRESSES);

    let Ok(announcement) = Announcement::sign(author, addresses, ANNOUNCE_TTL_SECS) else {
        return;
    };
    let Ok(value) = announcement.encode() else {
        return;
    };
    let mut record = kad::Record::new(record_key_for_author(author.author_id()), value);
    record.expires = Some(Instant::now() + Duration::from_secs(ANNOUNCE_TTL_SECS));
    let _ = swarm
        .behaviour_mut()
        .kad
        .put_record(record, kad::Quorum::One);
}

fn parse_dialable(values: &[String]) -> Vec<Multiaddr> {
    values
        .iter()
        .filter(|address| is_dialable(address))
        .filter_map(|address| address.parse::<Multiaddr>().ok())
        .take(MAX_ANNOUNCED_ADDRESSES)
        .collect()
}

fn parse_addrs(values: &[String]) -> Vec<Multiaddr> {
    values
        .iter()
        .filter_map(|address| address.parse::<Multiaddr>().ok())
        .take(MAX_ANNOUNCED_ADDRESSES)
        .collect()
}

/// Record a peer's addresses and, if that peer is not already connected or
/// being dialed, open exactly one connection to it.
///
/// Every dial in the node goes through here. The previous code dialed each
/// address directly, which meant a peer's Identify event (received over an
/// existing connection) opened a new connection for every advertised address;
/// each of those produced another Identify event, doubling the connection
/// count each generation until the process ran out of file descriptors.
fn dial_peer_addrs(
    swarm: &mut Swarm<Behaviour>,
    state: &mut NodeState,
    peer: PeerId,
    addresses: impl IntoIterator<Item = Multiaddr>,
    wanted: bool,
) -> Option<String> {
    let own: HashSet<Multiaddr> = swarm
        .listeners()
        .chain(swarm.external_addresses())
        .cloned()
        .collect();
    let mut seen = HashSet::new();
    let mut candidates: Vec<Multiaddr> = Vec::new();
    for address in addresses {
        let address = without_peer(&address);
        if address.is_empty()
            || !is_dialable_addr(&address)
            || own.contains(&address)
            || !seen.insert(address.clone())
        {
            continue;
        }
        candidates.push(address);
        if candidates.len() >= MAX_ANNOUNCED_ADDRESSES {
            break;
        }
    }
    for address in &candidates {
        add_routing_address(swarm, peer, address);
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
        // wildcard listen address). For a peer we are meant to stay connected
        // to, that must not be silent: schedule a retry and report it, or the
        // peer would never be revisited.
        if state.wanted.contains(&peer) && !swarm.is_connected(&peer) {
            state
                .reconnect_at
                .entry(peer)
                .or_insert(Instant::now() + RECONNECT_MIN);
            return Some(format!("no dialable address for {peer}"));
        }
        return None;
    }
    if swarm.is_connected(&peer) {
        return None;
    }
    match swarm.dial(
        DialOpts::peer_id(peer)
            .addresses(candidates)
            .condition(PeerCondition::DisconnectedAndNotDialing)
            .build(),
    ) {
        Ok(()) => None,
        Err(error) => {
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

/// Addresses worth dialing: IP (or DNS name) + TCP. Loopback is allowed here
/// so same-host use still works; `dial_peer_addrs` prefers routable addresses
/// whenever the peer offers any.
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

fn add_routing_address(swarm: &mut Swarm<Behaviour>, peer: PeerId, address: &Multiaddr) {
    let address = without_peer(address);
    if address.is_empty() {
        return;
    }
    swarm.behaviour_mut().kad.add_address(&peer, address);
}

fn add_routing_multiaddr(swarm: &mut Swarm<Behaviour>, address: &Multiaddr) {
    let Some(peer) = peer_of(address) else {
        return;
    };
    add_routing_address(swarm, peer, address);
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

async fn natpmp_worker(
    port: u16,
    command_tx: mpsc::UnboundedSender<NodeCommand>,
    event_tx: mpsc::UnboundedSender<NodeEvent>,
    mut shutdown: tokio::sync::watch::Receiver<()>,
) {
    loop {
        match natpmp::new_tokio_natpmp().await {
            Ok(mut client) => {
                let mapping = tokio::time::timeout(Duration::from_secs(10), async {
                    client
                        .send_port_mapping_request(natpmp::Protocol::TCP, port, port, 3600)
                        .await?;
                    client.read_response_or_retry().await
                })
                .await;

                match mapping {
                    Ok(Ok(natpmp::Response::TCP(mapping))) => {
                        let public = tokio::time::timeout(Duration::from_secs(10), async {
                            client.send_public_address_request().await?;
                            client.read_response_or_retry().await
                        })
                        .await;
                        match public {
                            Ok(Ok(natpmp::Response::Gateway(gateway))) => {
                                let address: Multiaddr = format!(
                                    "/ip4/{}/tcp/{}",
                                    gateway.public_address(),
                                    mapping.public_port()
                                )
                                .parse()
                                .expect("valid NAT-PMP multiaddr");
                                let _ = command_tx.send(NodeCommand::AddExternalAddr(address));
                            }
                            Ok(Ok(_)) => {
                                let _ = event_tx.send(NodeEvent::Error(
                                    "NAT-PMP returned an unexpected public-address response"
                                        .to_string(),
                                ));
                            }
                            Ok(Err(error)) => {
                                let _ = event_tx.send(NodeEvent::Error(format!(
                                    "NAT-PMP public address: {error}"
                                )));
                            }
                            Err(_) => {
                                let _ = event_tx.send(NodeEvent::Error(
                                    "NAT-PMP public-address request timed out".to_string(),
                                ));
                            }
                        }
                    }
                    Ok(Ok(_)) => {
                        let _ = event_tx.send(NodeEvent::Error(
                            "NAT-PMP returned an unexpected mapping response".to_string(),
                        ));
                    }
                    Ok(Err(error)) => {
                        let _ = event_tx
                            .send(NodeEvent::Error(format!("NAT-PMP mapping failed: {error}")));
                    }
                    Err(_) => {
                        let _ = event_tx
                            .send(NodeEvent::Error("NAT-PMP mapping timed out".to_string()));
                    }
                }
            }
            Err(error) => {
                let _ = event_tx.send(NodeEvent::Error(format!("NAT-PMP unavailable: {error}")));
            }
        }

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1800)) => {}
            // The node is shutting down; stop holding its channels open.
            _ = shutdown.changed() => break,
        }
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
    prefer_non_loopback(
        addresses
            .iter()
            .map(ToString::to_string)
            .filter(|address| is_dialable(address))
            .collect(),
    )
}

/// Loopback addresses are only reachable from this host, so advertise them
/// only when there is nothing else to advertise.
fn prefer_non_loopback(mut addresses: Vec<String>) -> Vec<String> {
    if addresses.iter().any(|address| !is_loopback_str(address)) {
        addresses.retain(|address| !is_loopback_str(address));
    }
    addresses
}

fn is_loopback_str(address: &str) -> bool {
    address.starts_with("/ip4/127.") || address.starts_with("/ip6/::1/")
}

fn is_dialable(address: &str) -> bool {
    !address.starts_with("/ip4/0.0.0.0/") && !address.starts_with("/ip6/::/")
}
