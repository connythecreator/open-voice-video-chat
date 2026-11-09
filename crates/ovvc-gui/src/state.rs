//! Pure, toolkit-independent GUI state.
//!
//! Everything here can run without a window, which is what the headless
//! rendering tests and the fuzzer exercise. The egui layer reads this state and
//! emits [`Action`]s; the async bridge turns those into daemon requests and
//! feeds [`Message`]s back in.

use std::collections::{HashMap, HashSet};

use ovvc_control::{ControlSnapshot, PresenceStatus, SessionId};
use ovvc_core::{
    AuthorId, ChannelId, ChannelMeta, EventId, EventKind, GuildId, GuildMeta, MemberInfo,
    SignedEvent, TimelineEntry, parse_mentions, timeline,
};
use ovvc_ipc::{
    ConnectionState, ConnectionStateDto, DaemonEvent, DaemonStatusDto, IpcError, PeerSnapshot,
    Reply, SearchHit,
};

/// Which request a reply belongs to. The daemon allows several requests in
/// flight, so the tag is how a reply finds the piece of state it updates.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum RequestTag {
    Identity,
    Guilds,
    Status,
    Channels(GuildId),
    Members(GuildId),
    History {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    Unread(GuildId),
    Search(GuildId),
    Control {
        guild_id: GuildId,
        session_id: SessionId,
    },
    JoinControl {
        guild_id: GuildId,
        session_id: SessionId,
    },
    CreateGuild,
    CreateChannel(GuildId),
    JoinGuild,
    CreateInvite(GuildId),
    Connection(GuildId),
    SendMessage,
    EditMessage,
    DeleteMessage,
    Reaction,
    MarkRead,
    SetDisplayName,
    Shutdown,
    Other,
}

/// A message from the async bridge into the UI thread.
#[derive(Debug)]
pub enum Message {
    Reply {
        tag: RequestTag,
        result: Result<Reply, IpcError>,
    },
    Event(DaemonEvent),
    DaemonState(ConnectionState),
    BridgeError(String),
}

/// An intent produced by the UI layer and handled by the application.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Refresh,
    SelectGuild(GuildId),
    SelectChannel {
        guild_id: GuildId,
        channel_id: ChannelId,
    },
    CreateGuild {
        name: String,
    },
    CreateChannel {
        guild_id: GuildId,
        name: String,
    },
    SendMessage {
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
    BeginEdit {
        event_id: EventId,
        body: String,
    },
    Reply {
        event_id: EventId,
    },
    DeleteMessage {
        guild_id: GuildId,
        target: EventId,
    },
    ToggleReaction {
        guild_id: GuildId,
        target: EventId,
        emoji: String,
        mine: bool,
    },
    MarkRead {
        guild_id: GuildId,
        channel_id: ChannelId,
        event_id: EventId,
    },
    Search {
        guild_id: GuildId,
        query: String,
    },
    JoinControl {
        guild_id: GuildId,
        session_id: SessionId,
        display_name: String,
    },
    SetDisplayName {
        guild_id: GuildId,
        display_name: String,
    },
    CreateInvite {
        guild_id: GuildId,
    },
    JoinGuild {
        code: String,
    },
    RefreshMembers(GuildId),
    RequestConnection(GuildId),
    ShutdownDaemon,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReactionView {
    pub emoji: String,
    pub authors: Vec<AuthorId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplyPreview {
    pub author: AuthorId,
    pub body: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageView {
    pub event_id: EventId,
    pub author: AuthorId,
    pub timestamp: u64,
    pub body: String,
    pub edited: bool,
    pub deleted: bool,
    pub reply_to: Option<ReplyPreview>,
    pub mentions: Vec<AuthorId>,
    pub reactions: Vec<ReactionView>,
}

impl MessageView {
    pub fn reacted_by(&self, emoji: &str, author: AuthorId) -> bool {
        self.reactions
            .iter()
            .any(|reaction| reaction.emoji == emoji && reaction.authors.contains(&author))
    }
}

/// Which overlay window is open. Only one at a time keeps the UI predictable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Dialog {
    #[default]
    None,
    CreateGuild,
    CreateChannel,
    Join,
    Invite,
    Settings,
}

#[derive(Default)]
pub struct AppState {
    pub connected: bool,
    pub daemon_version: Option<String>,
    pub daemon_error: Option<String>,
    pub reconnect_attempts: u32,
    pub status: Option<DaemonStatusDto>,
    pub identity: Option<AuthorId>,
    pub public_key_hex: Option<String>,

    pub guilds: Vec<GuildMeta>,
    pub selected_guild: Option<GuildId>,
    pub channels: Vec<ChannelMeta>,
    pub selected_channel: Option<ChannelId>,
    pub members: Vec<MemberInfo>,
    pub members_stale: bool,

    /// Raw events for the selected channel, newest last.
    events: Vec<SignedEvent>,
    pub messages: Vec<MessageView>,
    /// The channel the loaded events belong to.
    pub loaded_channel: Option<ChannelId>,
    pub unread: HashMap<ChannelId, usize>,

    pub search_query: String,
    pub searching: bool,
    pub search_hits: Vec<SearchHit>,

    pub typing: HashMap<(ChannelId, AuthorId), u64>,
    pub presence: HashMap<AuthorId, PresenceStatus>,
    pub control: Option<ControlSnapshot>,
    pub session_id: Option<SessionId>,
    pub connection: Option<ConnectionStateDto>,

    pub composer: String,
    pub reply_to: Option<(EventId, AuthorId, String)>,
    pub editing: Option<(EventId, String)>,
    pub error: Option<String>,
    pub notice: Option<String>,

    pub show_members: bool,
    pub dialog: Dialog,
    pub dialog_input: String,
    pub invite_code: String,
    pub display_name: String,
    pub join_code: String,
}

impl AppState {
    pub fn new() -> Self {
        Self {
            show_members: true,
            ..Self::default()
        }
    }

    // --- selection helpers ------------------------------------------------

    pub fn selected_guild_meta(&self) -> Option<&GuildMeta> {
        let id = self.selected_guild?;
        self.guilds.iter().find(|guild| guild.id == id)
    }

    pub fn selected_channel_meta(&self) -> Option<&ChannelMeta> {
        let id = self.selected_channel?;
        self.channels.iter().find(|channel| channel.id == id)
    }

    pub fn member(&self, author: AuthorId) -> Option<&MemberInfo> {
        self.members.iter().find(|member| member.author == author)
    }

    /// A display name for an author, falling back to a short id.
    pub fn display_name(&self, author: AuthorId) -> String {
        self.member(author)
            .map(|member| member.display_name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| short_id(&author.to_string()))
    }

    pub fn unread_for(&self, channel: ChannelId) -> usize {
        self.unread.get(&channel).copied().unwrap_or(0)
    }

    pub fn is_self(&self, author: AuthorId) -> bool {
        self.identity == Some(author)
    }

    pub fn presence_for(&self, author: AuthorId) -> PresenceStatus {
        self.presence
            .get(&author)
            .copied()
            .unwrap_or(PresenceStatus::Offline)
    }

    pub fn typing_in(&self, channel: ChannelId, now_ms: u64) -> Vec<AuthorId> {
        let mut authors: Vec<AuthorId> = self
            .typing
            .iter()
            .filter(|((id, author), until)| {
                *id == channel && **until > now_ms && !self.is_self(*author)
            })
            .map(|((_, author), _)| *author)
            .collect();
        authors.sort();
        authors
    }

    /// The newest message in the selected channel, if any.
    pub fn latest_event_id(&self) -> Option<EventId> {
        self.messages.last().map(|message| message.event_id)
    }

    // --- daemon replies ---------------------------------------------------

    pub fn apply_message(&mut self, message: Message) {
        match message {
            Message::Reply { tag, result } => self.apply_reply(tag, result),
            Message::Event(event) => self.apply_event(event),
            Message::DaemonState(state) => {
                self.connected = state.connected;
                self.reconnect_attempts = state.reconnect_attempts;
                if let Some(welcome) = state.daemon {
                    self.daemon_version = Some(welcome.daemon_version);
                    self.identity = Some(welcome.author_id);
                    self.public_key_hex = Some(welcome.public_key_hex);
                }
                if let Some(error) = state.last_error {
                    self.daemon_error = Some(error);
                } else if state.connected {
                    self.daemon_error = None;
                }
            }
            Message::BridgeError(error) => self.error = Some(error),
        }
    }

    pub fn apply_reply(&mut self, tag: RequestTag, result: Result<Reply, IpcError>) {
        let reply = match result {
            Ok(reply) => reply,
            Err(error) => {
                self.searching = false;
                self.error = Some(error.message);
                return;
            }
        };
        match (tag, reply) {
            (
                RequestTag::Identity,
                Reply::Identity {
                    author_id,
                    public_key_hex,
                    ..
                },
            ) => {
                self.identity = Some(author_id);
                self.public_key_hex = Some(public_key_hex);
            }
            (RequestTag::Status, Reply::Status(status)) => {
                self.status = Some(status);
            }
            (RequestTag::Guilds, Reply::Guilds(guilds)) => {
                if self.selected_guild.is_none()
                    || !guilds
                        .iter()
                        .any(|guild| Some(guild.id) == self.selected_guild)
                {
                    self.selected_guild = guilds.first().map(|guild| guild.id);
                    self.channels.clear();
                    self.members.clear();
                    self.selected_channel = None;
                    self.events.clear();
                    self.messages.clear();
                    self.loaded_channel = None;
                }
                self.guilds = guilds;
            }
            (RequestTag::Channels(guild_id), Reply::Channels(channels)) => {
                if self.selected_guild == Some(guild_id) {
                    let keep = self
                        .selected_channel
                        .filter(|id| channels.iter().any(|channel| channel.id == *id));
                    let chosen = keep
                        .or_else(|| {
                            channels
                                .iter()
                                .find(|channel| channel.name == "general")
                                .map(|channel| channel.id)
                        })
                        .or_else(|| channels.first().map(|channel| channel.id));
                    self.channels = channels;
                    if chosen != self.selected_channel {
                        self.select_channel(chosen);
                    }
                    // A guild with no channels is legal only while the creation
                    // events are still arriving; keep the composer hidden.
                    self.members_stale = true;
                }
            }
            (RequestTag::Members(guild_id), Reply::Members(members)) => {
                if self.selected_guild == Some(guild_id) {
                    self.members = members;
                    self.members_stale = false;
                }
            }
            (
                RequestTag::History {
                    guild_id,
                    channel_id,
                },
                Reply::Events(events),
            ) => {
                if self.selected_guild == Some(guild_id)
                    && self.selected_channel == Some(channel_id)
                {
                    self.set_events(events);
                    self.loaded_channel = Some(channel_id);
                }
            }
            (RequestTag::Unread(guild_id), Reply::Unread(counts)) => {
                if self.selected_guild == Some(guild_id) {
                    self.unread = counts;
                }
            }
            (RequestTag::Search(_), Reply::Search(hits)) => {
                self.searching = false;
                self.search_hits = hits;
            }
            (
                RequestTag::Control {
                    guild_id,
                    session_id,
                }
                | RequestTag::JoinControl {
                    guild_id,
                    session_id,
                },
                Reply::Control(snapshot),
            ) => {
                if self.selected_guild == Some(guild_id) && snapshot.session_id == session_id {
                    self.control = Some(snapshot);
                    self.session_id = Some(session_id);
                }
            }
            (RequestTag::CreateGuild, Reply::GuildCreated(guild)) => {
                if !self.guilds.iter().any(|existing| existing.id == guild.id) {
                    self.guilds.push(guild.clone());
                }
                self.selected_guild = Some(guild.id);
                self.channels.clear();
                self.selected_channel = None;
                self.events.clear();
                self.messages.clear();
                self.loaded_channel = None;
                self.dialog = Dialog::None;
            }
            (RequestTag::CreateChannel(guild_id), Reply::Channel(channel)) => {
                if self.selected_guild == Some(guild_id)
                    && !self
                        .channels
                        .iter()
                        .any(|existing| existing.id == channel.id)
                {
                    self.channels.push(channel);
                }
                self.dialog = Dialog::None;
            }
            (RequestTag::JoinGuild, Reply::Guild(Some(guild))) => {
                if !self.guilds.iter().any(|existing| existing.id == guild.id) {
                    self.guilds.push(guild.clone());
                }
                self.selected_guild = Some(guild.id);
                self.channels.clear();
                self.selected_channel = None;
                self.dialog = Dialog::None;
                self.join_code.clear();
            }
            (RequestTag::JoinGuild, Reply::Guild(None)) => {
                self.error = Some("the invite named a guild the daemon could not load".to_string());
            }
            (RequestTag::Connection(guild_id), Reply::Connection(connection)) => {
                if self.selected_guild == Some(guild_id) {
                    self.connection = Some(connection);
                }
            }
            (RequestTag::CreateInvite(_), Reply::Invite(invite)) => match invite.encode() {
                Ok(code) => self.invite_code = code,
                Err(error) => self.error = Some(error.to_string()),
            },
            _ => {}
        }
    }

    // --- live events ------------------------------------------------------

    pub fn apply_event(&mut self, event: DaemonEvent) {
        match event {
            DaemonEvent::Connected {
                daemon_version,
                author_id,
            } => {
                self.connected = true;
                self.daemon_error = None;
                self.daemon_version = Some(daemon_version);
                self.identity = Some(author_id);
            }
            DaemonEvent::Disconnected { reason } => {
                self.connected = false;
                self.daemon_error = Some(reason);
            }
            DaemonEvent::Event {
                guild_id,
                event,
                local,
            } => self.apply_signed_event(guild_id, event, local),
            DaemonEvent::Presence {
                guild_id,
                author,
                status,
            } => {
                if self.selected_guild == Some(guild_id) {
                    self.presence.insert(author, status);
                }
            }
            DaemonEvent::Typing {
                guild_id,
                channel_id,
                author,
                until_ms,
            } => {
                if self.selected_guild == Some(guild_id) {
                    self.typing.insert((channel_id, author), until_ms);
                }
            }
            DaemonEvent::TypingEnded {
                guild_id,
                channel_id,
                author,
            } => {
                if self.selected_guild == Some(guild_id) {
                    self.typing.remove(&(channel_id, author));
                }
            }
            DaemonEvent::ControlState { guild_id, snapshot } => {
                if self.selected_guild == Some(guild_id) {
                    self.session_id = Some(snapshot.session_id);
                    self.control = Some(snapshot);
                }
            }
            DaemonEvent::Listening { guild_id, address } => {
                self.update_connection(guild_id, |connection| {
                    push_unique(&mut connection.listen_addresses, address);
                });
            }
            DaemonEvent::ExternalAddr { guild_id, address } => {
                self.update_connection(guild_id, |connection| {
                    push_unique(&mut connection.external_addresses, address);
                });
            }
            DaemonEvent::ExternalAddrRemoved { guild_id, address } => {
                self.update_connection(guild_id, |connection| {
                    connection
                        .external_addresses
                        .retain(|item| item != &address);
                });
            }
            DaemonEvent::PeerConnected {
                guild_id,
                peer,
                author,
            } => {
                self.update_connection(guild_id, |connection| {
                    if let Some(existing) =
                        connection.peers.iter_mut().find(|item| item.peer == peer)
                    {
                        existing.connected = true;
                        existing.author = author;
                    } else {
                        connection.peers.push(PeerSnapshot {
                            peer,
                            author,
                            connected: true,
                            addresses: Vec::new(),
                        });
                    }
                });
            }
            DaemonEvent::PeerDisconnected { guild_id, peer, .. } => {
                self.update_connection(guild_id, |connection| {
                    connection.peers.retain(|item| item.peer != peer);
                });
            }
            DaemonEvent::Synced { .. }
            | DaemonEvent::HolePunch { .. }
            | DaemonEvent::Control { .. } => {}
            DaemonEvent::Error { guild_id, message } => {
                if guild_id.is_none() || guild_id == self.selected_guild {
                    self.error = Some(message);
                }
            }
        }
    }

    fn apply_signed_event(&mut self, guild_id: GuildId, event: SignedEvent, local: bool) {
        if event.body.guild_id != guild_id {
            return;
        }
        let in_guild = self.selected_guild == Some(guild_id);
        match &event.body.kind {
            EventKind::GuildCreated { name } => {
                if !self.guilds.iter().any(|guild| guild.id == guild_id) {
                    self.guilds.push(GuildMeta {
                        id: guild_id,
                        name: name.clone(),
                        founder: event.body.author,
                        created_at: event.body.timestamp,
                    });
                }
            }
            EventKind::ChannelCreated { name } => {
                if in_guild
                    && let Some(channel_id) = event.body.channel_id
                    && !self.channels.iter().any(|channel| channel.id == channel_id)
                {
                    self.channels.push(ChannelMeta {
                        id: channel_id,
                        guild_id,
                        name: name.clone(),
                        created_by: event.body.author,
                        created_at: event.body.timestamp,
                    });
                }
            }
            EventKind::MemberJoined { display_name } if in_guild => {
                if !self
                    .members
                    .iter()
                    .any(|member| member.author == event.body.author)
                {
                    self.members.push(MemberInfo {
                        guild_id,
                        author: event.body.author,
                        display_name: display_name.clone(),
                        joined_at: event.body.timestamp,
                    });
                }
                self.members_stale = true;
            }
            EventKind::MemberRenamed { display_name } if in_guild => {
                if let Some(member) = self
                    .members
                    .iter_mut()
                    .find(|member| member.author == event.body.author)
                {
                    member.display_name = display_name.clone();
                }
            }
            _ => {}
        }

        let kind = &event.body.kind;
        let in_timeline = kind.is_message()
            || matches!(
                kind,
                EventKind::MessageEdited { .. } | EventKind::MessageDeleted { .. }
            )
            || kind.reaction().is_some();
        if !in_timeline {
            return;
        }
        let Some(channel_id) = event.body.channel_id else {
            return;
        };
        let same_channel = in_guild && self.selected_channel == Some(channel_id);
        if same_channel {
            self.push_event(event);
        } else if !local && kind.is_message() {
            *self.unread.entry(channel_id).or_insert(0) += 1;
        }
    }

    fn update_connection(
        &mut self,
        guild_id: GuildId,
        update: impl FnOnce(&mut ConnectionStateDto),
    ) {
        if self.selected_guild != Some(guild_id) {
            return;
        }
        if self.connection.is_none() {
            self.connection = Some(ConnectionStateDto {
                guild_id,
                connected: false,
                peer_id: None,
                listen_addresses: Vec::new(),
                external_addresses: Vec::new(),
                peers: Vec::new(),
            });
        }
        if let Some(connection) = self.connection.as_mut()
            && connection.guild_id == guild_id
        {
            update(connection);
        }
    }

    // --- channel state ----------------------------------------------------

    pub fn select_channel(&mut self, channel: Option<ChannelId>) {
        if channel == self.selected_channel {
            return;
        }
        self.selected_channel = channel;
        self.events.clear();
        self.messages.clear();
        self.loaded_channel = None;
        self.reply_to = None;
        self.editing = None;
        self.search_query.clear();
        self.search_hits.clear();
        if let Some(channel) = channel {
            self.unread.insert(channel, 0);
        }
    }

    pub fn select_guild(&mut self, guild_id: GuildId) {
        if self.selected_guild == Some(guild_id) {
            return;
        }
        self.selected_guild = Some(guild_id);
        self.channels.clear();
        self.members.clear();
        self.members_stale = false;
        self.control = None;
        self.session_id = None;
        self.connection = None;
        self.presence.clear();
        self.typing.clear();
        self.select_channel(None);
    }

    fn set_events(&mut self, events: Vec<SignedEvent>) {
        self.events = events;
        self.refold();
    }

    fn push_event(&mut self, event: SignedEvent) {
        let Ok(id) = event.id() else {
            return;
        };
        if self
            .events
            .iter()
            .any(|existing| existing.id().ok() == Some(id))
        {
            return;
        }
        // Bound the in-memory window; the full history stays on disk and is
        // reloaded with `History` when the user opens the channel again.
        if self.events.len() >= 2_000 {
            self.events.remove(0);
        }
        self.events.push(event);
        self.refold();
    }

    fn refold(&mut self) {
        self.messages = fold_messages(&self.events);
    }

    /// The members mentioned by a composer body, resolved against the roster.
    pub fn mentions_in(&self, body: &str) -> Vec<AuthorId> {
        parse_mentions(body, &self.members)
    }
}

/// Turn raw channel events into renderable messages.
pub fn fold_messages(events: &[SignedEvent]) -> Vec<MessageView> {
    let Ok(entries) = timeline(events) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    for entry in entries {
        match entry {
            TimelineEntry::Message {
                event,
                body,
                edited,
                reply_to,
                mentions,
                reactions,
            } => {
                let Ok(event_id) = event.id() else {
                    continue;
                };
                messages.push(MessageView {
                    event_id,
                    author: event.body.author,
                    timestamp: event.body.timestamp,
                    body,
                    edited,
                    deleted: false,
                    reply_to: reply_to.map(|reference| ReplyPreview {
                        author: reference.event.body.author,
                        body: reference.body.clone(),
                    }),
                    mentions: mentions.to_vec(),
                    reactions: reactions
                        .into_iter()
                        .map(|reaction| ReactionView {
                            emoji: reaction.emoji,
                            authors: reaction.authors,
                        })
                        .collect(),
                });
            }
            TimelineEntry::Deleted { event } => {
                let Ok(event_id) = event.id() else {
                    continue;
                };
                messages.push(MessageView {
                    event_id,
                    author: event.body.author,
                    timestamp: event.body.timestamp,
                    body: String::new(),
                    edited: false,
                    deleted: true,
                    reply_to: None,
                    mentions: Vec::new(),
                    reactions: Vec::new(),
                });
            }
            TimelineEntry::Other(_) => {}
        }
    }
    messages
}

pub fn short_id(id: &str) -> String {
    let visible: String = id.chars().take(8).collect();
    visible
}

fn push_unique(list: &mut Vec<String>, value: String) {
    if !list.contains(&value) {
        list.push(value);
    }
}

/// Authors the state has seen anywhere, for tests and small summaries.
pub fn known_authors(messages: &[MessageView]) -> HashSet<AuthorId> {
    messages.iter().map(|message| message.author).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ovvc_control::PresenceStatus;
    use ovvc_core::EventBody;
    use ovvc_core::EventKind;
    use ovvc_core::Identity;

    fn identity() -> Identity {
        Identity::from_seed([7u8; 32])
    }

    fn message_event(guild: GuildId, channel: ChannelId, body: &str, seq: u64) -> SignedEvent {
        let id = identity();
        identity()
            .sign_body(EventBody {
                version: 2,
                guild_id: guild,
                channel_id: Some(channel),
                author: id.author_id(),
                seq,
                lamport: seq,
                timestamp: 1_700_000_000 + seq,
                prev: None,
                kind: EventKind::Message {
                    body: body.to_string(),
                },
            })
            .unwrap()
    }

    fn guild() -> GuildMeta {
        GuildMeta {
            id: GuildId([1; 32]),
            name: "guild".to_string(),
            founder: Identity::from_seed([7u8; 32]).author_id(),
            created_at: 1,
        }
    }

    fn channel() -> ChannelMeta {
        ChannelMeta {
            id: ChannelId([2; 16]),
            guild_id: GuildId([1; 32]),
            name: "general".to_string(),
            created_by: Identity::from_seed([7u8; 32]).author_id(),
            created_at: 1,
        }
    }

    #[test]
    fn guilds_reply_selects_the_first_guild_and_default_channel() {
        let mut state = AppState::new();
        state.apply_reply(RequestTag::Guilds, Ok(Reply::Guilds(vec![guild()])));
        assert_eq!(state.selected_guild, Some(GuildId([1; 32])));
        state.apply_reply(
            RequestTag::Channels(GuildId([1; 32])),
            Ok(Reply::Channels(vec![channel()])),
        );
        assert_eq!(state.selected_channel, Some(ChannelId([2; 16])));
    }

    #[test]
    fn history_folds_into_messages_and_keeps_order() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([2; 16]));
        let events = vec![
            message_event(GuildId([1; 32]), ChannelId([2; 16]), "one", 1),
            message_event(GuildId([1; 32]), ChannelId([2; 16]), "two", 2),
        ];
        state.apply_reply(
            RequestTag::History {
                guild_id: GuildId([1; 32]),
                channel_id: ChannelId([2; 16]),
            },
            Ok(Reply::Events(events)),
        );
        assert_eq!(state.messages.len(), 2);
        assert_eq!(state.messages[0].body, "one");
        assert_eq!(state.messages[1].body, "two");
    }

    #[test]
    fn stale_channel_replies_are_ignored() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([3; 16]));
        state.apply_reply(
            RequestTag::History {
                guild_id: GuildId([1; 32]),
                channel_id: ChannelId([2; 16]),
            },
            Ok(Reply::Events(vec![message_event(
                GuildId([1; 32]),
                ChannelId([2; 16]),
                "old",
                1,
            )])),
        );
        assert!(state.messages.is_empty());
    }

    #[test]
    fn remote_messages_in_other_channels_bump_unread_only() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([2; 16]));
        let event = message_event(GuildId([1; 32]), ChannelId([3; 16]), "elsewhere", 1);
        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event: event.clone(),
            local: false,
        });
        assert_eq!(state.unread_for(ChannelId([3; 16])), 1);
        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event,
            local: true,
        });
        assert_eq!(state.unread_for(ChannelId([3; 16])), 1);
    }

    #[test]
    fn local_messages_in_the_open_channel_are_appended_once() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([2; 16]));
        let event = message_event(GuildId([1; 32]), ChannelId([2; 16]), "hi", 1);
        for _ in 0..3 {
            state.apply_event(DaemonEvent::Event {
                guild_id: GuildId([1; 32]),
                event: event.clone(),
                local: true,
            });
        }
        assert_eq!(state.messages.len(), 1);
    }

    fn kind_event(kind: EventKind, seq: u64) -> SignedEvent {
        let id = identity();
        identity()
            .sign_body(EventBody {
                version: 2,
                guild_id: GuildId([1; 32]),
                channel_id: Some(ChannelId([2; 16])),
                author: id.author_id(),
                seq,
                lamport: seq,
                timestamp: 1_700_000_000 + seq,
                prev: None,
                kind,
            })
            .unwrap()
    }

    #[test]
    fn live_reactions_edits_and_deletions_fold_into_the_open_channel() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([2; 16]));
        let message = kind_event(
            EventKind::Message {
                body: "original".to_string(),
            },
            1,
        );
        let target = message.id().unwrap();
        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event: message,
            local: true,
        });

        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event: kind_event(
                EventKind::ReactionAdded {
                    target,
                    emoji: "x".to_string(),
                },
                2,
            ),
            local: true,
        });
        assert_eq!(state.messages[0].reactions.len(), 1);

        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event: kind_event(
                EventKind::MessageEdited {
                    target,
                    body: "edited".to_string(),
                },
                3,
            ),
            local: true,
        });
        assert!(state.messages[0].edited);
        assert_eq!(state.messages[0].body, "edited");

        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event: kind_event(EventKind::MessageDeleted { target }, 4),
            local: true,
        });
        assert!(state.messages[0].deleted);
    }

    #[test]
    fn reactions_to_unknown_targets_are_ignored() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([2; 16]));
        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event: kind_event(
                EventKind::ReactionAdded {
                    target: EventId([0; 32]),
                    emoji: "x".to_string(),
                },
                1,
            ),
            local: false,
        });
        assert!(state.messages.is_empty());
        assert_eq!(state.unread_for(ChannelId([2; 16])), 0);
    }

    #[test]
    fn presence_typing_and_control_update_the_selected_guild_only() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([2; 16]));
        let author = Identity::from_seed([9u8; 32]).author_id();
        state.apply_event(DaemonEvent::Presence {
            guild_id: GuildId([1; 32]),
            author,
            status: PresenceStatus::Away,
        });
        state.apply_event(DaemonEvent::Typing {
            guild_id: GuildId([1; 32]),
            channel_id: ChannelId([2; 16]),
            author,
            until_ms: 10_000,
        });
        assert_eq!(state.presence_for(author), PresenceStatus::Away);
        assert_eq!(state.typing_in(ChannelId([2; 16]), 5_000), vec![author]);
        assert!(state.typing_in(ChannelId([2; 16]), 11_000).is_empty());

        state.apply_event(DaemonEvent::Presence {
            guild_id: GuildId([9; 32]),
            author,
            status: PresenceStatus::Online,
        });
        assert_eq!(state.presence_for(author), PresenceStatus::Away);
    }

    #[test]
    fn a_channel_created_event_appears_in_the_sidebar() {
        let mut state = AppState::new();
        let guild_id = GuildId([1; 32]);
        state.selected_guild = Some(guild_id);
        let event = identity()
            .sign_body(EventBody {
                version: 2,
                guild_id,
                channel_id: Some(ChannelId([4; 16])),
                author: identity().author_id(),
                seq: 1,
                lamport: 1,
                timestamp: 10,
                prev: None,
                kind: EventKind::ChannelCreated {
                    name: "random".to_string(),
                },
            })
            .unwrap();
        state.apply_event(DaemonEvent::Event {
            guild_id,
            event,
            local: false,
        });
        assert_eq!(state.channels.len(), 1);
        assert_eq!(state.channels[0].name, "random");
    }

    #[test]
    fn switching_channels_clears_the_loaded_window() {
        let mut state = AppState::new();
        state.selected_guild = Some(GuildId([1; 32]));
        state.selected_channel = Some(ChannelId([2; 16]));
        state.apply_event(DaemonEvent::Event {
            guild_id: GuildId([1; 32]),
            event: message_event(GuildId([1; 32]), ChannelId([2; 16]), "hi", 1),
            local: true,
        });
        assert_eq!(state.messages.len(), 1);
        state.select_channel(Some(ChannelId([3; 16])));
        assert!(state.messages.is_empty());
        assert_eq!(state.selected_channel, Some(ChannelId([3; 16])));
    }

    #[test]
    fn short_ids_are_bounded() {
        assert_eq!(short_id("0123456789abcdef"), "01234567");
        assert_eq!(short_id("abc"), "abc");
    }
}
