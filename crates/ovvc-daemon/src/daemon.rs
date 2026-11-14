//! Shared daemon state, request dispatch, and client-event fanout.
//!
//! One process owns the `Client` (and therefore the redb store and every
//! libp2p node). Attached frontends only ever see this request/event surface,
//! so a CLI, TUI, GUI and web shell can run side by side against one identity
//! without fighting over the store lock.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ovvc_client::{Client, ClientError, ClientEvent, Invite, NetworkOptions};
use ovvc_control::{ControlFrame, SessionId, now_ms};
use ovvc_core::model::now_unix;
use ovvc_core::{AuthorId, EventKind, GuildId, SearchHit as CoreSearchHit, has_mention_syntax};
use ovvc_ipc::{
    ChannelTreeDto, ConnectionStateDto, DaemonEvent, DaemonStatusDto, IpcError, NetworkOptionsDto,
    NotificationSettings, Op, PeerSnapshot, Reply,
};
use tokio::sync::{broadcast, watch};

use crate::control_hub::{ControlHub, HubOutcome};
use crate::network_state::{self, SavedNetwork};
use crate::notifications::{NotificationFilter, notification_reason};
use crate::settings;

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
    /// Event ids already raised as notifications, bounded so a resync does not
    /// notify twice and memory stays flat.
    notifications: Mutex<NotificationFilter>,
    /// Notification preferences, shared with the desktop notifier so a mute
    /// applies to both the in-app alert and the popup.
    settings: Arc<Mutex<NotificationSettings>>,
    /// Which guilds were online when the daemon last stopped, so a restart
    /// rejoins the peer network instead of silently going offline.
    saved_network: Mutex<Vec<SavedNetwork>>,
    /// Guilds a frontend took offline in this session. Resume must not bring
    /// one of these back while it is still working through its list: the click
    /// wins over the saved intent, and the intent is kept for the next start.
    session_offline: Mutex<HashSet<GuildId>>,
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
        let settings = Arc::new(Mutex::new(settings::load(&data_dir)));
        let saved_network = Mutex::new(network_state::load(&data_dir));
        Self {
            client,
            data_dir,
            socket,
            started_at: now_unix(),
            events,
            network: Mutex::new(NetworkState::default()),
            control: tokio::sync::Mutex::new(control),
            notifications: Mutex::new(NotificationFilter::new()),
            settings,
            saved_network,
            session_offline: Mutex::new(HashSet::new()),
            shutdown,
        }
    }

    /// The shared settings handle, for the desktop notifier.
    pub fn settings_handle(&self) -> Arc<Mutex<NotificationSettings>> {
        Arc::clone(&self.settings)
    }

    pub fn notification_settings(&self) -> NotificationSettings {
        self.settings
            .lock()
            .expect("settings mutex poisoned")
            .clone()
    }

    /// Apply one preference change to the daemon's copy and persist it.
    ///
    /// The read, the change and the write happen under the same lock, so two
    /// frontends changing different fields cannot clobber one another with a
    /// stale whole-struct copy. If the write fails the in-memory copy is left
    /// untouched, so the daemon never reports a setting it has not saved.
    fn update_notification_settings(
        &self,
        change: impl FnOnce(&mut NotificationSettings),
    ) -> Result<(), IpcError> {
        let mut current = self.settings.lock().expect("settings mutex poisoned");
        let mut next = current.clone();
        change(&mut next);
        settings::save(&self.data_dir, &next)
            .map_err(|error| IpcError::internal(format!("save notification settings: {error}")))?;
        *current = next;
        Ok(())
    }

    pub fn emit(&self, event: DaemonEvent) {
        let _ = self.events.send(event);
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown.send(true);
    }

    // --- peer-network intent ----------------------------------------------

    /// Remember that this guild should be online, and with which addresses.
    ///
    /// Called only after the client accepted the request, so a refused listen
    /// address is never written into the next start. The lock is held across
    /// the write: two frontends connecting at once must not overwrite each
    /// other with a stale whole-file snapshot, the same rule the settings file
    /// follows.
    fn remember_online(&self, intent: SavedNetwork) {
        let mut saved = self
            .saved_network
            .lock()
            .expect("network intent mutex poisoned");
        saved.retain(|existing| existing.guild_id != intent.guild_id);
        saved.push(intent);
        persist_network_intent(&self.data_dir, &saved);
    }

    /// Drop a guild's record, for a guild the person left.
    ///
    /// [ go offline ] is deliberately not recorded: it stops the node for this
    /// session, but the intent that the guild belongs online stays, so the next
    /// start rejoins it. Otherwise a frontend that disconnects on exit (the CLI
    /// chat does) would quietly strand the machine.
    fn forget_guild(&self, guild_id: GuildId) {
        let hex = guild_id.to_hex();
        let mut saved = self
            .saved_network
            .lock()
            .expect("network intent mutex poisoned");
        saved.retain(|existing| existing.guild_id != hex);
        persist_network_intent(&self.data_dir, &saved);
    }

    /// Take a guild offline for the rest of this session, without forgetting
    /// that it belongs online next time.
    fn mark_session_offline(&self, guild_id: GuildId) {
        self.session_offline
            .lock()
            .expect("session offline mutex poisoned")
            .insert(guild_id);
    }

    /// A frontend asked for the guild again, so resume may connect it.
    fn mark_session_online(&self, guild_id: GuildId) {
        self.session_offline
            .lock()
            .expect("session offline mutex poisoned")
            .remove(&guild_id);
    }

    fn is_session_offline(&self, guild_id: GuildId) -> bool {
        self.session_offline
            .lock()
            .expect("session offline mutex poisoned")
            .contains(&guild_id)
    }

    /// Rejoin the guilds this daemon was online in before it last stopped.
    ///
    /// `online_by_default` is set by an interactive frontend that spawned the
    /// daemon (the GUI or TUI). It means "I opened the app, bring my guilds
    /// up", so guilds with no saved intent are connected on an ephemeral port.
    /// A daemon started by a one-shot CLI command leaves guilds it has never
    /// seen online alone, because `ovvc history` should not open a socket.
    pub async fn resume_network(&self, online_by_default: bool) {
        let guilds = match self.client.list_guilds() {
            Ok(guilds) => guilds,
            Err(error) => {
                eprintln!("ovvc-daemon: could not list guilds to resume the network: {error}");
                return;
            }
        };

        // Prune, merge and persist under one lock. Holding it across the write
        // stops a concurrent connect from being overwritten by this task's
        // older snapshot.
        let targets: Vec<SavedNetwork> = {
            let mut saved = self
                .saved_network
                .lock()
                .expect("network intent mutex poisoned");
            let before = (
                saved.len(),
                saved
                    .iter()
                    .map(|entry| entry.guild_id.clone())
                    .collect::<Vec<_>>(),
            );
            // A guild that was left, or whose store was reset, must not keep a
            // record that makes every future start try to rejoin it.
            saved.retain(|entry| {
                entry
                    .guild_id()
                    .is_some_and(|guild_id| guilds.iter().any(|guild| guild.id == guild_id))
            });
            if online_by_default {
                for guild in &guilds {
                    if !saved
                        .iter()
                        .any(|entry| entry.guild_id == guild.id.to_hex())
                    {
                        saved.push(SavedNetwork::new(
                            guild.id,
                            true,
                            &NetworkOptionsDto {
                                listen: vec!["/ip4/0.0.0.0/tcp/0".to_string()],
                                ..NetworkOptionsDto::default()
                            },
                        ));
                    }
                }
            }
            let after = (
                saved.len(),
                saved
                    .iter()
                    .map(|entry| entry.guild_id.clone())
                    .collect::<Vec<_>>(),
            );
            if before != after {
                persist_network_intent(&self.data_dir, &saved);
            }
            saved.iter().filter(|entry| entry.online).cloned().collect()
        };

        for intent in targets {
            let Some(guild_id) = intent.guild_id() else {
                continue;
            };
            // A frontend can attach and take the guild offline while this
            // task is still working through the list. The click wins.
            if self.is_session_offline(guild_id) {
                continue;
            }
            let still_online = self
                .saved_network
                .lock()
                .expect("network intent mutex poisoned")
                .iter()
                .any(|entry| entry.guild_id == intent.guild_id && entry.online);
            if !still_online {
                continue;
            }
            let options = match network_options(intent.options()) {
                Ok(options) => options,
                Err(error) => {
                    self.emit(DaemonEvent::Error {
                        guild_id: Some(guild_id),
                        message: format!("could not rejoin commune {}: {error}", guild_id.short()),
                    });
                    continue;
                }
            };
            match self.client.connect(guild_id, options).await {
                Ok(()) => {
                    // The connect itself takes time. A frontend may have sent
                    // [ go offline ] or left the guild while it was starting;
                    // in that case undo the node rather than leave it running.
                    let cancelled = self.is_session_offline(guild_id);
                    if cancelled {
                        self.client.disconnect(guild_id);
                        self.network
                            .lock()
                            .expect("network state mutex poisoned")
                            .remove(guild_id);
                        continue;
                    }
                    self.network
                        .lock()
                        .expect("network state mutex poisoned")
                        .entry(guild_id);
                }
                Err(error) => {
                    // A frontend may not be attached yet, and the event
                    // broadcast has no replay, so a failed resume would
                    // otherwise leave no trace at all. The repair pass retries
                    // it; this line is what tells an operator why.
                    eprintln!(
                        "ovvc-daemon: could not rejoin the peer network for guild {}: {error}",
                        guild_id.short()
                    );
                    self.emit(DaemonEvent::Error {
                        guild_id: Some(guild_id),
                        message: format!(
                            "could not rejoin the peer network for commune {}: {error}",
                            guild_id.short()
                        ),
                    });
                }
            }
        }
    }

    /// Bring back any guild that is meant to be online but whose node is gone.
    ///
    /// A start can fail because a saved port was busy, and a node loop can
    /// exit on its own. Without this the guild stays offline until the daemon
    /// is restarted or a person clicks, so the ticker retries every
    /// `NETWORK_REPAIR_INTERVAL`. A guild a frontend took offline in this
    /// session is left alone, and a connect that finishes after such a click
    /// is undone, so the retry can never resurrect it.
    pub async fn repair_network(&self) {
        let targets: Vec<SavedNetwork> = self
            .saved_network
            .lock()
            .expect("network intent mutex poisoned")
            .iter()
            .filter(|entry| entry.online)
            .cloned()
            .collect();
        for intent in targets {
            let Some(guild_id) = intent.guild_id() else {
                continue;
            };
            if self.is_session_offline(guild_id) || self.client.is_connected(guild_id) {
                continue;
            }
            let options = match network_options(intent.options()) {
                Ok(options) => options,
                Err(error) => {
                    eprintln!(
                        "ovvc-daemon: could not retry guild {}: {error}",
                        guild_id.short()
                    );
                    continue;
                }
            };
            match self.client.connect(guild_id, options).await {
                Ok(()) => {
                    if self.is_session_offline(guild_id) {
                        self.client.disconnect(guild_id);
                        self.network
                            .lock()
                            .expect("network state mutex poisoned")
                            .remove(guild_id);
                    } else {
                        self.network
                            .lock()
                            .expect("network state mutex poisoned")
                            .entry(guild_id);
                    }
                }
                Err(error) => eprintln!(
                    "ovvc-daemon: could not bring guild {} back online: {error}",
                    guild_id.short()
                ),
            }
        }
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
            Op::CreateChannelIn {
                guild_id,
                name,
                kind,
                parent,
            } => Ok(Reply::Channel(
                self.client
                    .create_channel_in(guild_id, &name, kind, parent)
                    .map_err(to_ipc)?,
            )),
            Op::CreateCategory { guild_id, name } => Ok(Reply::Category(
                self.client
                    .create_category(guild_id, &name)
                    .map_err(to_ipc)?,
            )),
            Op::RenameChannel {
                guild_id,
                channel_id,
                name,
            } => {
                self.client
                    .rename_channel(guild_id, channel_id, &name)
                    .map_err(to_ipc)?;
                Ok(Reply::Unit)
            }
            Op::MoveChannel {
                guild_id,
                channel_id,
                parent,
            } => {
                self.client
                    .move_channel(guild_id, channel_id, parent)
                    .map_err(to_ipc)?;
                Ok(Reply::Unit)
            }
            Op::ChannelTree { guild_id } => Ok(Reply::ChannelTree(ChannelTreeDto {
                categories: self.client.list_categories(guild_id).map_err(to_ipc)?,
                channels: self.client.list_channel_views(guild_id).map_err(to_ipc)?,
            })),
            Op::NotificationSettings => {
                Ok(Reply::NotificationSettings(self.notification_settings()))
            }
            Op::SetDesktopNotifications { enabled } => {
                self.update_notification_settings(|settings| settings.desktop = enabled)?;
                Ok(Reply::Unit)
            }
            Op::SetDoNotDisturb { enabled } => {
                self.update_notification_settings(|settings| settings.dnd = enabled)?;
                Ok(Reply::Unit)
            }
            Op::SetQuietHours { quiet_hours } => {
                self.update_notification_settings(|settings| settings.quiet_hours = quiet_hours)?;
                Ok(Reply::Unit)
            }
            Op::SetChannelMuted { channel_id, muted } => {
                self.update_notification_settings(|settings| {
                    toggle_id(&mut settings.muted_channels, channel_id, muted);
                })?;
                Ok(Reply::Unit)
            }
            Op::SetGuildMuted { guild_id, muted } => {
                self.update_notification_settings(|settings| {
                    toggle_id(&mut settings.muted_guilds, guild_id, muted);
                })?;
                Ok(Reply::Unit)
            }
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
            Op::SetProfile {
                guild_id,
                about,
                pronouns,
                links,
            } => Ok(Reply::Event(
                self.client
                    .set_profile(guild_id, &about, &pronouns, &links)
                    .map_err(to_ipc)?,
            )),
            Op::GetMember { guild_id, author } => Ok(Reply::Member(
                self.client.member_profile(guild_id, author).map_err(to_ipc)?,
            )),
            Op::OpenDirectMessage { context, peer } => {
                let guild = self
                    .client
                    .open_direct_message(context, peer)
                    .await
                    .map_err(to_ipc)?;
                // The client started the DM node with the addresses it knew
                // in the context guild. Remember the guild as online so a
                // daemon restart resumes it on the default bind; mDNS and the
                // guild's DHT record are how it finds the peer again.
                let guild_id = guild.id;
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .entry(guild_id);
                self.mark_session_online(guild_id);
                self.remember_online(SavedNetwork::new(
                    guild_id,
                    true,
                    &NetworkOptionsDto::default(),
                ));
                Ok(Reply::GuildCreated(guild))
            }
            Op::ListDirectMessages => Ok(Reply::DirectMessages(
                self.client.list_direct_messages().map_err(to_ipc)?,
            )),
            Op::LeaveGuild { guild_id } => {
                self.client.leave_guild(guild_id).map_err(to_ipc)?;
                self.client.disconnect(guild_id);
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .remove(guild_id);
                // A guild that was left must not be dialled again on the next
                // start just because it was online when the person left it,
                // nor by a resume that is still running right now.
                self.forget_guild(guild_id);
                self.mark_session_offline(guild_id);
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
            Op::HistoryBefore {
                guild_id,
                channel_id,
                cursor,
                limit,
            } => Ok(Reply::HistoryPage(
                self.client
                    .history_before(guild_id, channel_id, cursor, limit)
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
            Op::PostMessageRich {
                guild_id,
                channel_id,
                body,
                reply_to,
                mentions,
                attachments,
            } => Ok(Reply::Event(
                self.client
                    .post_message_rich(
                        guild_id,
                        channel_id,
                        &body,
                        reply_to,
                        &mentions,
                        &attachments,
                    )
                    .map_err(to_ipc)?,
            )),
            Op::PutBlob { bytes } => {
                Ok(Reply::BlobId(self.client.put_blob(&bytes).map_err(to_ipc)?))
            }
            Op::GetBlob { hash } => Ok(Reply::Blob(self.client.get_blob(hash).map_err(to_ipc)?)),
            Op::HasBlob { hash } => Ok(Reply::Bool(self.client.has_blob(hash).map_err(to_ipc)?)),
            Op::FetchBlob { guild_id, hash } => Ok(Reply::Blob(Some(
                self.client
                    .fetch_blob(guild_id, hash)
                    .await
                    .map_err(to_ipc)?,
            ))),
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
            } => {
                // An invite with no address cannot be dialled by anyone, so
                // minting one only hands the user a dead code. Refuse here as
                // well as in the GUI, because the CLI talks to this op too.
                let dialable: Vec<String> = peers
                    .into_iter()
                    .filter(|address| {
                        !address.contains("/ip4/0.0.0.0/") && !address.contains("/ip6/::/")
                    })
                    .collect();
                if dialable.is_empty() {
                    return Err(IpcError::invalid(
                        "an invite needs at least one dialable address; go online first",
                    ));
                }
                Ok(Reply::Invite(
                    self.client
                        .create_invite(guild_id, dialable, expires_in_secs)
                        .map_err(to_ipc)?,
                ))
            }
            Op::JoinGuild { invite, options } => {
                let invite = Invite::decode(&invite).map_err(IpcError::from)?;
                // The invite's addresses are appended to `options` by the
                // client for this call only; save the union so a restart can
                // dial the inviter again without a fresh code.
                let mut intent = SavedNetwork::new(invite.body.guild_id, true, &options);
                for address in &invite.body.addresses {
                    if !intent.dial.contains(address) {
                        intent.dial.push(address.clone());
                    }
                }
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
                self.mark_session_online(guild_id);
                self.remember_online(intent);
                Ok(Reply::Guild(Some(guild)))
            }
            Op::Connect { guild_id, options } => {
                let intent = SavedNetwork::new(guild_id, true, &options);
                let options = network_options(options)?;
                self.client
                    .connect(guild_id, options)
                    .await
                    .map_err(to_ipc)?;
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .entry(guild_id);
                self.mark_session_online(guild_id);
                self.remember_online(intent);
                Ok(Reply::Unit)
            }
            Op::Disconnect { guild_id } => {
                self.client.disconnect(guild_id);
                self.network
                    .lock()
                    .expect("network state mutex poisoned")
                    .remove(guild_id);
                // The saved intent stays (the next start rejoins), but resume
                // must not put this guild back up during this session.
                self.mark_session_offline(guild_id);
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

    /// Connected peers across every guild, for the tray status line.
    #[cfg(feature = "tray")]
    pub fn peer_count(&self) -> usize {
        self.client
            .list_guilds()
            .unwrap_or_default()
            .into_iter()
            .map(|guild| self.client.connection_state(guild.id).peers.len())
            .sum()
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
        // Read the node's own snapshot rather than the daemon's event-fed
        // copy. The event stream is best effort: a PeerConnected that lands
        // before the pump subscribes, or a burst that overflows the broadcast
        // channel, used to leave this reply saying 0 peers beside a perfectly
        // healthy connection for the rest of the daemon's life.
        let live = self.client.connection_state(guild_id);
        let peers = live
            .peers
            .into_iter()
            .map(|peer| {
                let peer = peer.to_string();
                PeerSnapshot {
                    author: author_for_peer(&peer, &members),
                    peer,
                    connected: true,
                    addresses: Vec::new(),
                }
            })
            .collect();
        ConnectionStateDto {
            guild_id,
            connected: live.connected,
            peer_id: live.peer_id.map(|peer| peer.to_string()),
            listen_addresses: live
                .listen_addresses
                .into_iter()
                .map(|address| address.to_string())
                .collect(),
            external_addresses: live
                .external_addresses
                .into_iter()
                .map(|address| address.to_string())
                .collect(),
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
                // The client has already created the DM guild and started its
                // node. Record the guild as online here so a daemon restart
                // resumes it even though the person never opened it from this
                // frontend, and the status bar can show it.
                if let EventKind::DirectMessageOpened { dm, .. } = &event.body.kind {
                    self.network
                        .lock()
                        .expect("network state mutex poisoned")
                        .entry(*dm);
                    self.mark_session_online(*dm);
                    self.remember_online(SavedNetwork::new(
                        *dm,
                        true,
                        &NetworkOptionsDto::default(),
                    ));
                }
                let local = event.body.author == self.client.author_id();
                self.emit(DaemonEvent::Event {
                    guild_id,
                    event: event.clone(),
                    local,
                });
                self.maybe_notify(guild_id, &event);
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
            // `ClientEvent` is non-exhaustive; a newer client event that this
            // daemon does not understand is ignored rather than fatal.
            _ => {}
        }
    }

    /// Broadcast a notification when a newly imported message mentions the
    /// local author or replies to one of their messages.
    fn maybe_notify(&self, guild_id: GuildId, event: &ovvc_core::SignedEvent) {
        let local_author = self.client.author_id();
        if event.body.author == local_author {
            return;
        }
        let Some(body) = event.body.kind.message_body() else {
            return;
        };
        let Some(channel_id) = event.body.channel_id else {
            return;
        };
        let Ok(event_id) = event.id() else {
            return;
        };

        // A muted channel, a muted guild, do-not-disturb or quiet hours all
        // stop here: no frontend learns about it, so the in-app badge and the
        // desktop popup stay silent together.
        if settings::suppresses(
            &self.notification_settings(),
            guild_id,
            channel_id,
            now_unix(),
        ) {
            return;
        }

        // Only touch the roster when the text could actually name someone.
        let roster = if has_mention_syntax(body) {
            self.client.list_members(guild_id).unwrap_or_default()
        } else {
            Vec::new()
        };
        let local_display_name = roster
            .iter()
            .find(|member| member.author == local_author)
            .map(|member| member.display_name.clone())
            .unwrap_or_default();
        let reply_author = event.body.kind.reply_to().and_then(|target| {
            self.client
                .get_event(guild_id, target)
                .ok()
                .flatten()
                .map(|target| target.body.author)
        });

        let Some(reason) = notification_reason(
            event,
            local_author,
            &local_display_name,
            &roster,
            reply_author,
        ) else {
            return;
        };

        let first_time = self
            .notifications
            .lock()
            .expect("notification filter mutex poisoned")
            .first_time(event_id);
        if !first_time {
            return;
        }

        self.emit(DaemonEvent::Notification {
            guild_id,
            channel_id,
            event_id,
            author: event.body.author,
            body: body.to_string(),
            reason,
        });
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

/// Write the intent file, logging rather than failing the request: a full disk
/// must not turn a working [ go online ] into an error the person cannot fix.
fn persist_network_intent(data_dir: &std::path::Path, saved: &[SavedNetwork]) {
    if let Err(error) = network_state::save_all(data_dir, saved) {
        eprintln!("ovvc-daemon: could not record the peer-network intent: {error}");
    }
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

/// Add an id to a preference list, or remove it, without duplicating it.
///
/// A frontend that sends the op twice (a double click, or a retry after a
/// dropped connection) must not leave two copies in the file.
fn toggle_id<T: PartialEq>(list: &mut Vec<T>, id: T, present: bool) {
    if present {
        if !list.contains(&id) {
            list.push(id);
        }
    } else if let Some(index) = list.iter().position(|item| *item == id) {
        list.remove(index);
    }
}

fn to_ipc(error: ClientError) -> IpcError {
    match error {
        ClientError::Core(core) => IpcError::from(core),
        ClientError::Network(error) => IpcError::network(error.to_string()),
        ClientError::NotConnected(guild_id) => {
            IpcError::not_connected(format!("commune {guild_id} is not connected"))
        }
        ClientError::Timeout(duration) => {
            IpcError::timeout(format!("timed out after {duration:?}"))
        }
    }
}

fn control_error(error: ovvc_control::ControlError) -> IpcError {
    IpcError::invalid(error.to_string())
}
