//! Shared daemon state, request dispatch, and client-event fanout.
//!
//! One process owns the `Client` (and therefore the redb store and every
//! libp2p node). Attached frontends only ever see this request/event surface,
//! so a CLI, TUI, GUI and web shell can run side by side against one identity
//! without fighting over the store lock.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ovvc_client::{Client, ClientError, ClientEvent, Invite, NetworkOptions};
use ovvc_control::{ControlFrame, SessionId, now_ms};
use ovvc_core::model::now_unix;
use ovvc_core::{AuthorId, GuildId, SearchHit as CoreSearchHit};
use ovvc_ipc::{
    ConnectionStateDto, DaemonEvent, DaemonStatusDto, IpcError, NetworkOptionsDto, Op,
    PeerSnapshot, Reply,
};
use tokio::sync::{broadcast, watch};

use crate::control_hub::{ControlHub, HubOutcome};

/// How many events a slow frontend may fall behind before it sees a lag
/// notification. Events are best-effort by design: a frontend that needs an
/// exact history reloads it from storage.
const EVENT_CAPACITY: usize = 512;

#[derive(Debug, Default)]
struct GuildConnection {
    listen: Vec<String>,
    external: Vec<String>,
    peers: Vec<String>,
}

#[derive(Debug, Default)]
struct NetworkState {
    guilds: HashMap<GuildId, GuildConnection>,
}

impl NetworkState {
    fn entry(&mut self, guild_id: GuildId) -> &mut GuildConnection {
        self.guilds.entry(guild_id).or_default()
    }

    fn remove(&mut self, guild_id: GuildId) {
        self.guilds.remove(&guild_id);
    }

    fn add_listen(&mut self, guild_id: GuildId, address: String) {
        push_unique(&mut self.entry(guild_id).listen, address);
    }

    fn add_external(&mut self, guild_id: GuildId, address: String) {
        push_unique(&mut self.entry(guild_id).external, address);
    }

    fn remove_external(&mut self, guild_id: GuildId, address: &str) {
        if let Some(connection) = self.guilds.get_mut(&guild_id) {
            connection.external.retain(|existing| existing != address);
        }
    }

    fn add_peer(&mut self, guild_id: GuildId, peer: String) {
        push_unique(&mut self.entry(guild_id).peers, peer);
    }

    fn remove_peer(&mut self, guild_id: GuildId, peer: &str) {
        if let Some(connection) = self.guilds.get_mut(&guild_id) {
            connection.peers.retain(|existing| existing != peer);
        }
    }
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.iter().any(|existing| existing == &value) {
        list.push(value);
    }
}

pub struct Daemon {
    pub client: Arc<Client>,
    pub data_dir: PathBuf,
    pub socket: PathBuf,
    pub started_at: u64,
    pub events: broadcast::Sender<DaemonEvent>,
    network: Mutex<NetworkState>,
    control: tokio::sync::Mutex<ControlHub>,
    shutdown: watch::Sender<bool>,
}

impl Daemon {
    pub fn new(
        client: Arc<Client>,
        data_dir: PathBuf,
        socket: PathBuf,
        shutdown: watch::Sender<bool>,
    ) -> Self {
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let control = ControlHub::new(client.identity().clone());
        Self {
            client,
            data_dir,
            socket,
            started_at: now_unix(),
            events,
            network: Mutex::new(NetworkState::default()),
            control: tokio::sync::Mutex::new(control),
            shutdown,
        }
    }

    pub fn emit(&self, event: DaemonEvent) {
        let _ = self.events.send(event);
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events.subscribe()
    }

    // --- request dispatch ------------------------------------------------

    pub async fn dispatch(&self, op: Op) -> Result<Reply, IpcError> {
        match op {
            Op::Identity => Ok(self.identity_reply()),
            Op::Status => Ok(Reply::Status(self.status())),
            Op::ListGuilds => Ok(Reply::Guilds(self.client.list_guilds().map_err(to_ipc)?)),
            Op::GetGuild { guild_id } => Ok(Reply::Guild(
                self.client.get_guild(guild_id).map_err(to_ipc)?,
            )),
            Op::CreateGuild { name } => Ok(Reply::GuildCreated(
                self.client.create_guild(&name).map_err(to_ipc)?,
            )),
            Op::ListChannels { guild_id } => Ok(Reply::Channels(
                self.client.list_channels(guild_id).map_err(to_ipc)?,
            )),
            Op::CreateChannel { guild_id, name } => Ok(Reply::Channel(
                self.client
                    .create_channel(guild_id, &name)
                    .map_err(to_ipc)?,
            )),
            Op::ListMembers { guild_id } => Ok(Reply::Members(
                self.client.list_members(guild_id).map_err(to_ipc)?,
            )),
            Op::SetDisplayName {
                guild_id,
                display_name,
            } => {
                self.client
                    .set_display_name(guild_id, &display_name)
                    .map_err(to_ipc)?;
                Ok(Reply::Unit)
            }
            Op::LeaveGuild { guild_id } => {
                self.client.leave_guild(guild_id).map_err(to_ipc)?;
                self.client.disconnect(guild_id);
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .remove(guild_id);
                Ok(Reply::Unit)
            }
            Op::History {
                guild_id,
                channel_id,
                limit,
            } => Ok(Reply::Events(
                self.client
                    .history(guild_id, channel_id, limit)
                    .map_err(to_ipc)?,
            )),
            Op::GetEvent { guild_id, event_id } => Ok(Reply::OptionalEvent(
                self.client.get_event(guild_id, event_id).map_err(to_ipc)?,
            )),
            Op::PostMessage {
                guild_id,
                channel_id,
                body,
            } => Ok(Reply::Event(
                self.client
                    .post_message(guild_id, channel_id, &body)
                    .map_err(to_ipc)?,
            )),
            Op::PostMessageFull {
                guild_id,
                channel_id,
                body,
                reply_to,
                mentions,
            } => Ok(Reply::Event(
                self.client
                    .post_message_full(guild_id, channel_id, &body, reply_to, &mentions)
                    .map_err(to_ipc)?,
            )),
            Op::EditMessage {
                guild_id,
                target,
                body,
            } => Ok(Reply::Event(
                self.client
                    .edit_message(guild_id, target, &body)
                    .map_err(to_ipc)?,
            )),
            Op::DeleteMessage { guild_id, target } => Ok(Reply::Event(
                self.client
                    .delete_message(guild_id, target)
                    .map_err(to_ipc)?,
            )),
            Op::AddReaction {
                guild_id,
                target,
                emoji,
            } => Ok(Reply::Event(
                self.client
                    .add_reaction(guild_id, target, &emoji)
                    .map_err(to_ipc)?,
            )),
            Op::RemoveReaction {
                guild_id,
                target,
                emoji,
            } => Ok(Reply::Event(
                self.client
                    .remove_reaction(guild_id, target, &emoji)
                    .map_err(to_ipc)?,
            )),
            Op::MarkRead {
                guild_id,
                channel_id,
                event_id,
            } => Ok(Reply::Event(
                self.client
                    .mark_read(guild_id, channel_id, event_id)
                    .map_err(to_ipc)?,
            )),
            Op::UnreadCounts { guild_id } => Ok(Reply::Unread(
                self.client.unread_counts(guild_id).map_err(to_ipc)?,
            )),
            Op::Search {
                guild_id,
                query,
                limit,
            } => Ok(Reply::Search(
                self.client
                    .search(guild_id, &query, limit)
                    .map_err(to_ipc)?
                    .into_iter()
                    .filter_map(|hit| search_hit(guild_id, hit))
                    .collect(),
            )),
            Op::CreateInvite {
                guild_id,
                peers,
                expires_in_secs,
            } => Ok(Reply::Invite(
                self.client
                    .create_invite(guild_id, peers, expires_in_secs)
                    .map_err(to_ipc)?,
            )),
            Op::JoinGuild { invite, options } => {
                let invite = Invite::decode(&invite).map_err(IpcError::from)?;
                let options = network_options(options)?;
                let guild = self
                    .client
                    .join_guild(&invite, options)
                    .await
                    .map_err(to_ipc)?;
                let guild_id = guild.id;
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .entry(guild_id);
                Ok(Reply::Guild(Some(guild)))
            }
            Op::Connect { guild_id, options } => {
                let options = network_options(options)?;
                self.client
                    .connect(guild_id, options)
                    .await
                    .map_err(to_ipc)?;
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .entry(guild_id);
                Ok(Reply::Unit)
            }
            Op::Disconnect { guild_id } => {
                self.client.disconnect(guild_id);
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .remove(guild_id);
                Ok(Reply::Unit)
            }
            Op::ConnectionState { guild_id } => {
                Ok(Reply::Connection(self.connection_state(guild_id)))
            }
            Op::Lookup { guild_id, author } => {
                self.client.lookup(guild_id, author).map_err(to_ipc)?;
                Ok(Reply::Unit)
            }
            Op::SetTyping {
                guild_id,
                channel_id,
                typing,
            } => {
                let members = self.members(guild_id);
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.set_typing(
                        guild_id,
                        SessionId::for_guild(guild_id),
                        &members,
                        channel_id,
                        typing,
                        now_ms(),
                    )
                    .map_err(control_error)?
                };
                self.broadcast_outcome(outcome);
                Ok(Reply::Unit)
            }
            Op::SetPresence { guild_id, status } => {
                let members = self.members(guild_id);
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.set_presence(
                        guild_id,
                        SessionId::for_guild(guild_id),
                        &members,
                        status,
                        now_ms(),
                    )
                    .map_err(control_error)?
                };
                self.broadcast_outcome(outcome);
                Ok(Reply::Unit)
            }
            Op::ControlSnapshot {
                guild_id,
                session_id,
            } => {
                let members = self.members(guild_id);
                let mut hub = self.control.lock().await;
                Ok(Reply::Control(hub.snapshot(
                    guild_id,
                    session_id,
                    &members,
                    now_ms(),
                )))
            }
            Op::ControlJoin {
                guild_id,
                session_id,
                display_name,
            } => {
                let members = self.members(guild_id);
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.join(guild_id, session_id, &members, &display_name, now_ms())
                        .map_err(control_error)?
                };
                let snapshot = outcome.snapshot.clone();
                self.broadcast_outcome(outcome);
                Ok(Reply::Control(snapshot))
            }
            Op::ControlLeave {
                guild_id,
                session_id,
            } => {
                let members = self.members(guild_id);
                let outcome = {
                    let mut hub = self.control.lock().await;
                    hub.leave(guild_id, session_id, &members, now_ms())
                        .map_err(control_error)?
                };
                let snapshot = outcome.snapshot.clone();
                self.broadcast_outcome(outcome);
                Ok(Reply::Control(snapshot))
            }
            Op::ShutdownDaemon => Ok(Reply::Unit),
        }
    }

    fn identity_reply(&self) -> Reply {
        let peer_id = self
            .client
            .list_guilds()
            .unwrap_or_default()
            .into_iter()
            .find_map(|guild| self.client.peer_id(guild.id))
            .map(|peer| peer.to_string());
        Reply::Identity {
            author_id: self.client.author_id(),
            public_key_hex: self.client.identity().public_key_hex(),
            peer_id,
        }
    }

    fn status(&self) -> DaemonStatusDto {
        let connected_guilds = self
            .client
            .list_guilds()
            .unwrap_or_default()
            .into_iter()
            .filter(|guild| self.client.is_connected(guild.id))
            .map(|guild| guild.id)
            .collect();
        DaemonStatusDto {
            version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            data_dir: self.data_dir.display().to_string(),
            socket: self.socket.display().to_string(),
            started_at: self.started_at,
            uptime_secs: now_unix().saturating_sub(self.started_at),
            author_id: self.client.author_id(),
            connected_guilds,
        }
    }

    fn members(&self, guild_id: GuildId) -> Vec<AuthorId> {
        self.client
            .list_members(guild_id)
            .unwrap_or_default()
            .into_iter()
            .map(|member| member.author)
            .collect()
    }

    pub fn connection_state(&self, guild_id: GuildId) -> ConnectionStateDto {
        let members = self.client.list_members(guild_id).unwrap_or_default();
        let (listen, external, peers) = {
            let network = self.network.lock().expect("network state mutex poisoned");
            match network.guilds.get(&guild_id) {
                Some(connection) => (
                    connection.listen.clone(),
                    connection.external.clone(),
                    connection.peers.clone(),
                ),
                None => (Vec::new(), Vec::new(), Vec::new()),
            }
        };
        let peers = peers
            .into_iter()
            .map(|peer| PeerSnapshot {
                author: author_for_peer(&peer, &members),
                peer,
                connected: true,
                addresses: Vec::new(),
            })
            .collect();
        ConnectionStateDto {
            guild_id,
            connected: self.client.is_connected(guild_id),
            peer_id: self.client.peer_id(guild_id).map(|peer| peer.to_string()),
            listen_addresses: listen,
            external_addresses: external,
            peers,
        }
    }

    // --- network event fanout -------------------------------------------

    pub async fn handle_client_event(&self, event: ClientEvent) {
        match event {
            ClientEvent::Listening { guild_id, address } => {
                let address = address.to_string();
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .add_listen(guild_id, address.clone());
                self.emit(DaemonEvent::Listening { guild_id, address });
            }
            ClientEvent::ExternalAddr { guild_id, address } => {
                let address = address.to_string();
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .add_external(guild_id, address.clone());
                self.emit(DaemonEvent::ExternalAddr { guild_id, address });
            }
            ClientEvent::ExternalAddrRemoved { guild_id, address } => {
                let address = address.to_string();
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .remove_external(guild_id, &address);
                self.emit(DaemonEvent::ExternalAddrRemoved { guild_id, address });
            }
            ClientEvent::PeerConnected { guild_id, peer } => {
                let peer = peer.to_string();
                let author = author_for_peer(
                    &peer,
                    &self.client.list_members(guild_id).unwrap_or_default(),
                );
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .add_peer(guild_id, peer.clone());
                self.emit(DaemonEvent::PeerConnected {
                    guild_id,
                    peer,
                    author,
                });
            }
            ClientEvent::PeerDisconnected { guild_id, peer } => {
                let peer = peer.to_string();
                let author = author_for_peer(
                    &peer,
                    &self.client.list_members(guild_id).unwrap_or_default(),
                );
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .remove_peer(guild_id, &peer);
                self.emit(DaemonEvent::PeerDisconnected {
                    guild_id,
                    peer,
                    author,
                });
            }
            ClientEvent::HolePunch {
                guild_id,
                peer,
                success,
            } => self.emit(DaemonEvent::HolePunch {
                guild_id,
                peer: peer.to_string(),
                success,
            }),
            ClientEvent::Synced { guild_id, peer } => self.emit(DaemonEvent::Synced {
                guild_id,
                peer: peer.to_string(),
            }),
            ClientEvent::Event { guild_id, event } => {
                let local = event.body.author == self.client.author_id();
                self.emit(DaemonEvent::Event {
                    guild_id,
                    event,
                    local,
                });
            }
            ClientEvent::Control { guild_id, frame } => {
                self.apply_remote_control(guild_id, frame).await;
            }
            ClientEvent::LookingUp { .. } | ClientEvent::PeerFound { .. } => {}
            ClientEvent::LookupFailed {
                guild_id,
                author,
                reason,
            } => self.emit(DaemonEvent::Error {
                guild_id: Some(guild_id),
                message: format!("could not find {author}: {reason}"),
            }),
            ClientEvent::Error { guild_id, message } => {
                self.emit(DaemonEvent::Error { guild_id, message })
            }
        }
    }

    async fn apply_remote_control(&self, guild_id: GuildId, frame: ControlFrame) {
        let members = self.members(guild_id);
        let outcome = {
            let mut hub = self.control.lock().await;
            hub.on_remote(&frame, &members, now_ms())
        };
        match outcome {
            Ok(outcome) => self.broadcast_outcome(outcome),
            Err(error) => self.emit(DaemonEvent::Error {
                guild_id: Some(guild_id),
                message: format!("rejected control frame: {error}"),
            }),
        }
    }

    pub async fn expire_control(&self) {
        let now = now_ms();
        let mut hub = self.control.lock().await;
        for event in hub.expire(now) {
            self.emit(event);
        }
    }

    fn broadcast_outcome(&self, outcome: HubOutcome) {
        for event in outcome.events {
            self.emit(event);
        }
        for frame in outcome.outgoing {
            self.client.broadcast_control(&frame);
        }
    }
}

fn search_hit(guild_id: GuildId, hit: CoreSearchHit) -> Option<ovvc_ipc::SearchHit> {
    let channel_id = hit.event.body.channel_id?;
    Some(ovvc_ipc::SearchHit {
        guild_id,
        channel_id,
        event: hit.event,
        body: hit.body,
    })
}

fn network_options(options: NetworkOptionsDto) -> Result<NetworkOptions, IpcError> {
    let mut parsed = NetworkOptions {
        relay: None,
        upnp: options.upnp,
        natpmp: options.natpmp,
        ..NetworkOptions::default()
    };
    for address in options.listen {
        parsed.listen.push(address.parse().map_err(|error| {
            IpcError::invalid(format!("invalid listen address {address}: {error}"))
        })?);
    }
    for address in options.dial {
        parsed.dial.push(address.parse().map_err(|error| {
            IpcError::invalid(format!("invalid dial address {address}: {error}"))
        })?);
    }
    if let Some(relay) = options.relay {
        parsed.relay = Some(relay.parse().map_err(|error| {
            IpcError::invalid(format!("invalid relay address {relay}: {error}"))
        })?);
    }
    Ok(parsed)
}

fn author_for_peer(peer: &str, members: &[ovvc_core::MemberInfo]) -> Option<AuthorId> {
    members
        .iter()
        .find(|member| {
            ovvc_client::peer_id_for_author(member.author)
                .map(|candidate| candidate.to_string() == peer)
                .unwrap_or(false)
        })
        .map(|member| member.author)
}

fn to_ipc(error: ClientError) -> IpcError {
    match error {
        ClientError::Core(core) => IpcError::from(core),
        ClientError::Network(error) => IpcError::network(error.to_string()),
        ClientError::NotConnected(guild_id) => {
            IpcError::not_connected(format!("guild {guild_id} is not connected"))
        }
        ClientError::Timeout(duration) => {
            IpcError::timeout(format!("timed out after {duration:?}"))
        }
    }
}

fn control_error(error: ovvc_control::ControlError) -> IpcError {
    IpcError::invalid(error.to_string())
}
