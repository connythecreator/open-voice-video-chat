//! Application state and input handling for the Discord-style TUI.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use ovvc_client::{
    AuthorId, ChannelId, ChannelMeta, ClientEvent, EventId, EventKind, GuildId, GuildMeta, Invite,
    MemberInfo, Multiaddr, NetworkOptions, PeerId, SignedEvent, parse_mentions, peer_id_for_author,
};
use ovvc_remote::Frontend;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::sync::broadcast;

use crate::input::Input;
use crate::profile;

const MESSAGE_PAGE: usize = 200;
const SCROLL_STEP: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Onboarding,
    Chat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Composer,
    Sidebar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Name,
    Choice,
    CreateGuild,
    JoinGuild,
    Joining,
}

pub struct Onboarding {
    pub step: Step,
    pub name: Input,
    pub choice: usize,
    pub text: Input,
    pub error: Option<String>,
}

impl Default for Onboarding {
    fn default() -> Self {
        Self {
            step: Step::Name,
            name: Input::default(),
            choice: 0,
            text: Input::default(),
            error: None,
        }
    }
}

pub struct Overlay {
    pub title: String,
    pub body: Vec<String>,
}

pub enum Action {
    Connect(GuildId, NetworkOptions),
    Join(String, NetworkOptions),
}

pub enum Notice {
    Joined(GuildMeta),
    Error(String),
}

/// Network settings captured from command-line flags.
#[derive(Debug, Clone, Default)]
pub struct AppOptions {
    pub guild: Option<String>,
    pub listen: Vec<Multiaddr>,
    pub dial: Vec<Multiaddr>,
    pub relay: Option<Multiaddr>,
    pub upnp: bool,
    pub natpmp: bool,
}

impl AppOptions {
    fn network_requested(&self) -> bool {
        !self.listen.is_empty()
            || !self.dial.is_empty()
            || self.relay.is_some()
            || self.upnp
            || self.natpmp
    }

    fn network_options(&self) -> NetworkOptions {
        NetworkOptions {
            listen: self.listen.clone(),
            dial: self.dial.clone(),
            relay: self.relay.clone(),
            upnp: self.upnp,
            natpmp: self.natpmp,
        }
    }
}

pub struct App {
    pub client: Arc<dyn Frontend>,
    pub data_dir: PathBuf,
    pub profile: String,
    pub screen: Screen,
    pub onboarding: Onboarding,
    pub focus: Focus,

    pub guilds: Vec<GuildMeta>,
    pub guild_index: usize,
    pub channels: Vec<ChannelMeta>,
    pub channel_index: usize,
    pub messages: Vec<SignedEvent>,
    pub members: Vec<MemberInfo>,
    pub show_members: bool,

    pub input: Input,
    pub scroll_back: usize,
    /// A message the user asked to jump to. The draw pass consumes it: only
    /// the draw pass knows how the transcript wrapped at the current width, so
    /// it is the only place that can turn a message into a scroll offset.
    pub jump_to: Option<EventId>,
    /// The latest message that mentioned this user, for Ctrl+M.
    pub mention: Option<EventId>,
    /// Ring the terminal bell once after the next draw.
    pub bell: bool,
    pub online_peers: HashSet<PeerId>,
    pub listen_addrs: Vec<Multiaddr>,
    /// Set by network events and flushed once per screen redraw, so a sync of
    /// hundreds of events costs one reload rather than hundreds.
    guilds_dirty: bool,
    channels_dirty: bool,
    messages_dirty: bool,
    members_dirty: bool,
    pub online_guild: Option<GuildId>,
    pub status: String,
    pub overlay: Option<Overlay>,
    pub should_quit: bool,

    options: AppOptions,
    action: Option<Action>,
}

impl App {
    pub fn new(client: Arc<dyn Frontend>, data_dir: PathBuf, options: AppOptions) -> Result<Self> {
        let existing_name = profile::load(&data_dir);
        let screen = if existing_name.is_some() {
            Screen::Chat
        } else {
            Screen::Onboarding
        };

        let mut app = Self {
            client,
            data_dir,
            profile: existing_name.unwrap_or_default(),
            screen,
            onboarding: Onboarding::default(),
            focus: Focus::Composer,
            guilds: Vec::new(),
            guild_index: 0,
            channels: Vec::new(),
            channel_index: 0,
            messages: Vec::new(),
            members: Vec::new(),
            show_members: true,
            input: Input::default(),
            scroll_back: 0,
            jump_to: None,
            mention: None,
            bell: false,
            online_peers: HashSet::new(),
            listen_addrs: Vec::new(),
            guilds_dirty: false,
            channels_dirty: false,
            messages_dirty: false,
            members_dirty: false,
            online_guild: None,
            status: String::new(),
            overlay: None,
            should_quit: false,
            options,
            action: None,
        };

        let preferred = app
            .options
            .guild
            .as_ref()
            .and_then(|needle| app.client.find_guild(needle).ok())
            .map(|guild| guild.id);
        app.reload_guilds(preferred);
        app.reload_channels();
        app.reload_messages();
        app.reload_members();

        // An existing profile with no guilds goes straight to the create/join
        // choice instead of a dead chat screen.
        if app.screen == Screen::Chat && app.guilds.is_empty() {
            app.screen = Screen::Onboarding;
            app.onboarding.step = Step::Choice;
            app.onboarding.name = Input::with_text(&app.profile);
        }

        if app.screen == Screen::Chat
            && app.options.network_requested()
            && app.current_guild().is_some()
        {
            app.queue_connect();
        }

        Ok(app)
    }

    // --- lookups ---------------------------------------------------------

    pub fn current_guild(&self) -> Option<&GuildMeta> {
        self.guilds.get(self.guild_index)
    }

    pub fn current_channel(&self) -> Option<&ChannelMeta> {
        self.channels.get(self.channel_index)
    }

    pub fn take_action(&mut self) -> Option<Action> {
        self.action.take()
    }

    fn current_ids(&self) -> Option<(GuildId, ChannelId)> {
        Some((self.current_guild()?.id, self.current_channel()?.id))
    }

    // --- reloading -------------------------------------------------------

    fn reload_guilds(&mut self, preferred: Option<GuildId>) {
        let previous = preferred.or_else(|| self.current_guild().map(|guild| guild.id));
        self.guilds = self.client.list_guilds().unwrap_or_default();

        self.guild_index = previous
            .and_then(|id| self.guilds.iter().position(|guild| guild.id == id))
            .unwrap_or(0);
        if self.guild_index >= self.guilds.len() {
            self.guild_index = self.guilds.len().saturating_sub(1);
        }
    }

    fn reload_channels(&mut self) {
        let previous = self.current_channel().map(|channel| channel.id);
        self.channels = match self.current_guild() {
            Some(guild) => self.client.list_channels(guild.id).unwrap_or_default(),
            None => Vec::new(),
        };
        self.channel_index = previous
            .and_then(|id| self.channels.iter().position(|channel| channel.id == id))
            .unwrap_or(0);
        if self.channel_index >= self.channels.len() {
            self.channel_index = 0;
        }
    }

    fn reload_messages(&mut self) {
        self.messages = match self.current_ids() {
            Some((guild, channel)) => self
                .client
                .history(guild, channel, MESSAGE_PAGE)
                .unwrap_or_default(),
            None => Vec::new(),
        };
    }

    fn reload_members(&mut self) {
        self.members = match self.current_guild() {
            Some(guild) => self.client.list_members(guild.id).unwrap_or_default(),
            None => Vec::new(),
        };
    }

    fn select_guild(&mut self, index: usize) {
        if index >= self.guilds.len() {
            return;
        }
        if let Some(online) = self.online_guild.take() {
            self.client.disconnect(online);
            self.listen_addrs.clear();
            self.online_peers.clear();
        }
        self.guild_index = index;
        self.scroll_back = 0;
        self.jump_to = None;
        self.mention = None;
        self.reload_channels();
        self.reload_messages();
        self.reload_members();
        if self.options.network_requested() {
            self.queue_connect();
        }
    }

    fn select_channel(&mut self, index: usize) {
        if index >= self.channels.len() {
            return;
        }
        self.channel_index = index;
        self.scroll_back = 0;
        self.jump_to = None;
        self.mention = None;
        self.reload_messages();
    }

    fn cycle_channel(&mut self, delta: isize) {
        if self.channels.is_empty() {
            return;
        }
        let len = self.channels.len() as isize;
        let next = (self.channel_index as isize + delta).rem_euclid(len);
        self.select_channel(next as usize);
    }

    fn cycle_guild(&mut self, delta: isize) {
        if self.guilds.is_empty() {
            return;
        }
        let len = self.guilds.len() as isize;
        let next = (self.guild_index as isize + delta).rem_euclid(len);
        self.select_guild(next as usize);
    }

    // --- networking ------------------------------------------------------

    fn queue_connect(&mut self) {
        let Some(guild) = self.current_guild().map(|guild| guild.id) else {
            self.status = "create or join a guild before connecting".to_string();
            return;
        };
        if self.online_guild == Some(guild) {
            self.status = "already online in this guild".to_string();
            return;
        }
        if let Some(other) = self.online_guild.take() {
            self.client.disconnect(other);
        }
        let options = self.options.network_options();
        self.status = "connecting…".to_string();
        self.action = Some(Action::Connect(guild, options));
    }

    fn disconnect(&mut self) {
        if let Some(guild) = self.online_guild.take() {
            self.client.disconnect(guild);
            self.listen_addrs.clear();
            self.online_peers.clear();
            self.status = "offline".to_string();
        } else {
            self.status = "not connected".to_string();
        }
    }

    fn toggle_network(&mut self) {
        if self.online_guild.is_some() {
            self.disconnect();
        } else {
            self.queue_connect();
        }
    }

    /// True when an author's transport identity is currently connected.
    ///
    /// Presence is tracked by peer id rather than by member record: a peer
    /// connects before (or while) its membership event syncs, so looking the
    /// author up in the roster would miss it.
    pub fn is_author_online(&self, author: AuthorId) -> bool {
        peer_id_for_author(author).is_some_and(|peer| self.online_peers.contains(&peer))
    }

    // --- input events ----------------------------------------------------

    pub fn on_event(&mut self, event: ratatui::crossterm::event::Event) {
        if let ratatui::crossterm::event::Event::Key(key) = event
            && key.kind == ratatui::crossterm::event::KeyEventKind::Press
        {
            self.on_key(key);
        }
    }

    fn on_key(&mut self, key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }

        match self.screen {
            Screen::Onboarding => self.on_onboarding_key(key),
            Screen::Chat => self.on_chat_key(key),
        }
    }

    fn on_onboarding_key(&mut self, key: KeyEvent) {
        let step = self.onboarding.step;

        if step == Step::Joining {
            return;
        }

        if step == Step::Choice {
            match key.code {
                KeyCode::Char('1') => {
                    self.onboarding.choice = 0;
                    self.onboarding.step = Step::CreateGuild;
                }
                KeyCode::Char('2') => {
                    self.onboarding.choice = 1;
                    self.onboarding.step = Step::JoinGuild;
                }
                KeyCode::Char('3') => {
                    self.finish_onboarding();
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    self.onboarding.choice = self.onboarding.choice.saturating_sub(1);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    self.onboarding.choice = (self.onboarding.choice + 1).min(2);
                }
                KeyCode::Enter => match self.onboarding.choice {
                    0 => self.onboarding.step = Step::CreateGuild,
                    1 => self.onboarding.step = Step::JoinGuild,
                    _ => self.finish_onboarding(),
                },
                KeyCode::Esc => self.onboarding.step = Step::Name,
                _ => {}
            }
            return;
        }

        let input = match step {
            Step::Name => &mut self.onboarding.name,
            _ => &mut self.onboarding.text,
        };

        match key.code {
            KeyCode::Enter => match step {
                Step::Name => {
                    let name = self.onboarding.name.text().trim().to_string();
                    if name.is_empty() {
                        self.onboarding.error = Some("a name is required".to_string());
                    } else {
                        if let Err(error) = profile::save(&self.data_dir, &name) {
                            self.onboarding.error =
                                Some(format!("could not save profile: {error}"));
                        }
                        self.profile = name;
                        self.onboarding.error = None;
                        self.onboarding.step = Step::Choice;
                    }
                }
                Step::CreateGuild => {
                    let name = self.onboarding.text.text().trim().to_string();
                    if name.is_empty() {
                        self.onboarding.error = Some("a guild name is required".to_string());
                        return;
                    }
                    match self.client.create_guild(&name) {
                        Ok(guild) => {
                            let _ = self.client.set_display_name(guild.id, &self.profile);
                            self.reload_guilds(Some(guild.id));
                            self.reload_channels();
                            self.reload_messages();
                            self.reload_members();
                            self.status = format!("created {}", guild.name);
                            self.finish_onboarding();
                        }
                        Err(error) => {
                            self.onboarding.error =
                                Some(format!("could not create guild: {error}"));
                        }
                    }
                }
                Step::JoinGuild => {
                    let code = self.onboarding.text.text().trim().to_string();
                    if code.is_empty() {
                        self.onboarding.error = Some("paste an invite code".to_string());
                        return;
                    }
                    self.onboarding.step = Step::Joining;
                    self.onboarding.error = None;
                    self.action = Some(Action::Join(code, self.options.network_options()));
                }
                _ => {}
            },
            KeyCode::Backspace => input.backspace(),
            KeyCode::Delete => input.delete(),
            KeyCode::Left => input.left(),
            KeyCode::Right => input.right(),
            KeyCode::Home => input.home(),
            KeyCode::End => input.end(),
            KeyCode::Esc if step == Step::CreateGuild || step == Step::JoinGuild => {
                self.onboarding.step = Step::Choice;
                self.onboarding.text.clear();
            }
            KeyCode::Char(c)
                if !key.modifiers.contains(KeyModifiers::CONTROL)
                    && !key.modifiers.contains(KeyModifiers::ALT) =>
            {
                input.insert(c)
            }
            _ => {}
        }
    }

    fn on_chat_key(&mut self, key: KeyEvent) {
        if self.overlay.is_some() {
            if matches!(key.code, KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q')) {
                self.overlay = None;
            }
            return;
        }

        match key.code {
            KeyCode::Tab => {
                self.focus = match self.focus {
                    Focus::Composer => Focus::Sidebar,
                    Focus::Sidebar => Focus::Composer,
                };
                return;
            }
            KeyCode::F(2) => {
                self.show_members = !self.show_members;
                return;
            }
            KeyCode::F(5) => {
                self.toggle_network();
                return;
            }
            KeyCode::PageUp => {
                self.scroll_up(SCROLL_STEP);
                return;
            }
            KeyCode::PageDown => {
                self.scroll_down(SCROLL_STEP);
                return;
            }
            KeyCode::Char('m') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.jump_to_latest_mention();
                return;
            }
            _ => {}
        }

        match self.focus {
            Focus::Sidebar => match key.code {
                KeyCode::Up | KeyCode::Char('k') => {
                    self.select_channel(self.channel_index.saturating_sub(1))
                }
                KeyCode::Down | KeyCode::Char('j') => self.select_channel(self.channel_index + 1),
                KeyCode::Enter => self.focus = Focus::Composer,
                KeyCode::Esc => self.focus = Focus::Composer,
                _ => {}
            },
            Focus::Composer => {
                if key.modifiers.contains(KeyModifiers::CONTROL) {
                    match key.code {
                        KeyCode::Char('n') => self.cycle_channel(1),
                        KeyCode::Char('p') => self.cycle_channel(-1),
                        KeyCode::Char('g') => self.cycle_guild(1),
                        KeyCode::Char('u') => self.input.clear(),
                        _ => {}
                    }
                    return;
                }

                match key.code {
                    KeyCode::Enter => self.submit(),
                    KeyCode::Esc => self.input.clear(),
                    KeyCode::Backspace => self.input.backspace(),
                    KeyCode::Delete => self.input.delete(),
                    KeyCode::Left => self.input.left(),
                    KeyCode::Right => self.input.right(),
                    KeyCode::Home => self.input.home(),
                    KeyCode::End => self.input.end(),
                    KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::ALT) => {
                        self.input.insert(c)
                    }
                    _ => {}
                }
            }
        }
    }

    fn scroll_up(&mut self, amount: usize) {
        self.scroll_back = self.scroll_back.saturating_add(amount);
    }

    fn scroll_down(&mut self, amount: usize) {
        self.scroll_back = self.scroll_back.saturating_sub(amount);
    }

    /// Record a message that mentioned this user: ring the bell and offer a
    /// jump when the message is in the channel currently on screen.
    fn notice_mention(
        &mut self,
        author: AuthorId,
        event_id: Option<EventId>,
        in_current_channel: bool,
    ) {
        self.bell = true;
        let name = self
            .members
            .iter()
            .find(|member| member.author == author)
            .map(|member| member.display_name.clone())
            .unwrap_or_else(|| author.short());
        if in_current_channel && let Some(id) = event_id {
            self.mention = Some(id);
            self.status = format!("{name} mentioned you — Ctrl+M to jump");
        } else {
            self.status = format!("{name} mentioned you");
        }
    }

    fn jump_to_latest_mention(&mut self) {
        match self.mention.take() {
            Some(id) => {
                self.jump_to = Some(id);
                self.status = "jumping to the mention".to_string();
            }
            None => self.status = "no mention to jump to".to_string(),
        }
    }

    /// Resolve a message by full id or unique hex prefix in the loaded window.
    fn find_message(&self, needle: &str) -> std::result::Result<EventId, String> {
        let needle = needle.trim();
        if needle.is_empty() {
            return Err("a message id is required".to_string());
        }
        let matches: Vec<EventId> = self
            .messages
            .iter()
            .filter(|event| event.body.kind.is_message())
            .filter_map(|event| event.id().ok())
            .filter(|id| id.to_hex().starts_with(needle))
            .collect();
        match matches.len() {
            0 => Err(format!("no message with id '{needle}' in this channel")),
            1 => Ok(matches[0]),
            _ => Err(format!("message id '{needle}' is ambiguous")),
        }
    }

    // --- submitting ------------------------------------------------------

    fn submit(&mut self) {
        let text = self.input.take();
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if let Some(command) = text.strip_prefix('/') {
            self.command(command);
        } else {
            self.send_message(text);
        }
    }

    fn send_message(&mut self, body: &str) {
        let Some((guild, channel)) = self.current_ids() else {
            self.status = "create or join a guild before sending".to_string();
            return;
        };
        let mentions = parse_mentions(body, &self.members);
        match self
            .client
            .post_message_full(guild, channel, body, None, &mentions)
        {
            Ok(_) => {
                self.scroll_back = 0;
                self.reload_messages();
                self.reload_members();
            }
            Err(error) => self.status = format!("send failed: {error}"),
        }
    }

    /// Post a reply to the message `needle` names. `rest` is the text after
    /// `/reply <id>`.
    fn send_reply(&mut self, target: &str, rest: &str) {
        let body = rest.trim();
        if body.is_empty() {
            self.status = "usage: /reply <message-id> <text>".to_string();
            return;
        }
        let target = match self.find_message(target) {
            Ok(id) => id,
            Err(error) => {
                self.status = error;
                return;
            }
        };
        let Some((guild, channel)) = self.current_ids() else {
            self.status = "create or join a guild before sending".to_string();
            return;
        };
        let mentions = parse_mentions(body, &self.members);
        match self
            .client
            .post_message_full(guild, channel, body, Some(target), &mentions)
        {
            Ok(_) => {
                self.scroll_back = 0;
                self.reload_messages();
                self.reload_members();
            }
            Err(error) => self.status = format!("reply failed: {error}"),
        }
    }

    fn command(&mut self, command: &str) {
        let (name, rest) = match command.split_once(char::is_whitespace) {
            Some((name, rest)) => (name, rest.trim()),
            None => (command, ""),
        };

        match name {
            "help" => {
                self.overlay = Some(Overlay {
                    title: "commands".to_string(),
                    body: vec![
                        "/connect            go online in the current guild".to_string(),
                        "/disconnect         stop networking".to_string(),
                        "/invite             create an invite code to share".to_string(),
                        "/join <code>        verify and join a guild".to_string(),
                        "/new <name>         create a guild".to_string(),
                        "/channel <name>     switch channel".to_string(),
                        "/reply <id> <text>  reply to a message".to_string(),
                        "/jump <id>          jump to a message".to_string(),
                        "/members            toggle the member list".to_string(),
                        "/whoami             show your identity".to_string(),
                        "/status             show network state".to_string(),
                        "/quit               exit".to_string(),
                        String::new(),
                        "Keys: Ctrl+N/P channel · Ctrl+G guild · Ctrl+M latest mention".to_string(),
                        "      PgUp/PgDn scroll · Tab focus · F2 members · F5 network".to_string(),
                        "      Ctrl+C quit · mentions: type @name or @id-prefix".to_string(),
                    ],
                });
            }
            "quit" | "exit" => self.should_quit = true,
            "connect" => self.queue_connect(),
            "disconnect" => self.disconnect(),
            "invite" => self.show_invite(),
            "join" => {
                if rest.is_empty() {
                    self.status = "usage: /join <invite code>".to_string();
                } else {
                    self.action = Some(Action::Join(
                        rest.to_string(),
                        self.options.network_options(),
                    ));
                    self.status = "joining…".to_string();
                }
            }
            "new" => {
                if rest.is_empty() {
                    self.status = "usage: /new <guild name>".to_string();
                    return;
                }
                match self.client.create_guild(rest) {
                    Ok(guild) => {
                        let _ = self.client.set_display_name(guild.id, &self.profile);
                        self.reload_guilds(Some(guild.id));
                        self.reload_channels();
                        self.reload_messages();
                        self.reload_members();
                        self.status = format!("created {}", guild.name);
                    }
                    Err(error) => self.status = format!("could not create guild: {error}"),
                }
            }
            "channel" => {
                let Some(guild) = self.current_guild().map(|guild| guild.id) else {
                    self.status = "no guild selected".to_string();
                    return;
                };
                match self.client.find_channel(guild, rest) {
                    Ok(channel) => {
                        if let Some(index) = self.channels.iter().position(|c| c.id == channel.id) {
                            self.select_channel(index);
                            self.focus = Focus::Composer;
                        }
                    }
                    Err(error) => self.status = format!("{error}"),
                }
            }
            "reply" => match rest.split_once(char::is_whitespace) {
                Some((target, body)) => {
                    self.send_reply(target, body);
                    self.focus = Focus::Composer;
                }
                None => self.status = "usage: /reply <message-id> <text>".to_string(),
            },
            "jump" => match self.find_message(rest) {
                Ok(id) => {
                    self.jump_to = Some(id);
                    self.status = "jumping".to_string();
                    self.focus = Focus::Composer;
                }
                Err(error) => self.status = error,
            },
            "members" => self.show_members = !self.show_members,
            "whoami" => {
                let peer = self
                    .current_guild()
                    .map(|guild| guild.id)
                    .and_then(|guild| self.client.peer_id(guild));
                self.overlay = Some(Overlay {
                    title: "identity".to_string(),
                    body: vec![
                        format!("name:     {}", self.profile),
                        format!("author:   {}", self.client.author_id()),
                        format!("short:    {}", self.client.author_id().short()),
                        format!(
                            "peer id:  {}",
                            peer.map(|peer| peer.to_string())
                                .unwrap_or_else(|| "offline".to_string())
                        ),
                        format!("data:     {}", self.data_dir.display()),
                    ],
                });
            }
            "status" => {
                let mut body = vec![format!(
                    "network: {}",
                    match self.online_guild {
                        Some(guild) => format!("online in {guild}"),
                        None => "offline".to_string(),
                    }
                )];
                if let Some(guild) = self.current_guild() {
                    body.push(format!("guild:   {} ({})", guild.name, guild.id.short()));
                }
                if let Some(channel) = self.current_channel() {
                    body.push(format!("#{}", channel.name));
                }
                for address in &self.listen_addrs {
                    body.push(format!("listen:  {address}"));
                }
                if self.listen_addrs.is_empty() {
                    body.push("listen:  (none yet)".to_string());
                }
                body.push(format!("peers:   {}", self.online_peers.len()));
                self.overlay = Some(Overlay {
                    title: "status".to_string(),
                    body,
                });
            }
            "clear" => self.status.clear(),
            "" => {}
            other => self.status = format!("unknown command: /{other} (try /help)"),
        }
    }

    fn show_invite(&mut self) {
        let Some(guild) = self.current_guild().map(|guild| guild.id) else {
            self.status = "no guild selected".to_string();
            return;
        };
        let Some(peer) = self.client.peer_id(guild) else {
            self.status = "connect first: /connect".to_string();
            return;
        };
        let peers: Vec<String> = self
            .listen_addrs
            .iter()
            .filter(|address| is_dialable(&address.to_string()))
            .map(|address| format!("{address}/p2p/{peer}"))
            .collect();
        if peers.is_empty() {
            self.status = "no reachable address yet; start with --listen /ip4/<your-lan-ip>/tcp/0"
                .to_string();
            return;
        }
        match self
            .client
            .create_invite(guild, peers.clone(), Some(86_400))
        {
            Ok(invite) => match invite.encode() {
                Ok(code) => {
                    let path = self.data_dir.join("last-invite.txt");
                    // The invite is a bearer credential: write it owner-only,
                    // and do not follow a symlink planted in the data dir.
                    let saved = crate::profile::write_private(&path, &code).is_ok();
                    let mut body = vec![
                        "share this code with someone to invite them:".to_string(),
                        String::new(),
                        code,
                        String::new(),
                        "addresses carried:".to_string(),
                    ];
                    body.extend(peers.into_iter().map(|peer| format!("  {peer}")));
                    if saved {
                        body.push(String::new());
                        body.push(format!("also saved to {}", path.display()));
                    }
                    self.overlay = Some(Overlay {
                        title: "invite".to_string(),
                        body,
                    });
                }
                Err(error) => self.status = format!("could not encode invite: {error}"),
            },
            Err(error) => self.status = format!("could not create invite: {error}"),
        }
    }

    // --- external events -------------------------------------------------

    pub fn on_notice(&mut self, notice: Notice) {
        match notice {
            Notice::Joined(guild) => {
                let _ = self.client.set_display_name(guild.id, &self.profile);
                self.reload_guilds(Some(guild.id));
                self.reload_channels();
                self.reload_messages();
                self.reload_members();
                self.online_guild = Some(guild.id);
                self.status = format!("joined {} ({})", guild.name, guild.id.short());
                self.finish_onboarding();
            }
            Notice::Error(error) => {
                if self.onboarding.step == Step::Joining {
                    self.onboarding.step = Step::JoinGuild;
                    self.onboarding.error = Some(error.clone());
                }
                self.status = error;
            }
        }
    }

    pub fn on_client_event_result(
        &mut self,
        result: std::result::Result<ClientEvent, broadcast::error::RecvError>,
    ) {
        match result {
            Ok(event) => self.on_client_event(event),
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                self.status = format!("skipped {skipped} network events");
                self.guilds_dirty = true;
                self.channels_dirty = true;
                self.messages_dirty = true;
                self.members_dirty = true;
            }
            Err(broadcast::error::RecvError::Closed) => {
                self.status = "event stream closed".to_string();
            }
        }
    }

    fn on_client_event(&mut self, event: ClientEvent) {
        let current = self.current_guild().map(|guild| guild.id);
        match event {
            ClientEvent::Listening { guild_id, address } => {
                if !self.listen_addrs.contains(&address) {
                    self.listen_addrs.push(address.clone());
                }
                if Some(guild_id) == current {
                    self.online_guild = Some(guild_id);
                    self.status = format!("listening on {address}");
                }
            }
            ClientEvent::ExternalAddr { address, .. } => {
                if !self.listen_addrs.contains(&address) {
                    self.listen_addrs.push(address);
                }
            }
            ClientEvent::ExternalAddrRemoved { address, .. } => {
                self.listen_addrs.retain(|candidate| candidate != &address);
            }
            ClientEvent::PeerConnected { guild_id, peer } => {
                if Some(guild_id) == current {
                    self.online_peers.insert(peer);
                    self.status = format!("peer connected: {}", short_peer(peer));
                }
            }
            ClientEvent::PeerDisconnected { guild_id, peer } => {
                if Some(guild_id) == current {
                    self.online_peers.remove(&peer);
                    self.status = format!("peer disconnected: {}", short_peer(peer));
                }
            }
            ClientEvent::HolePunch { peer, success, .. } => {
                self.status = if success {
                    format!("direct connection upgraded with {}", short_peer(peer))
                } else {
                    format!("hole punch with {} failed", short_peer(peer))
                };
            }
            ClientEvent::Synced { guild_id, peer } => {
                if Some(guild_id) == current {
                    self.guilds_dirty = true;
                    self.channels_dirty = true;
                    self.messages_dirty = true;
                    self.members_dirty = true;
                    self.status = format!("synced with {}", short_peer(peer));
                }
            }
            ClientEvent::Event { guild_id, event } => {
                if Some(guild_id) != current {
                    return;
                }
                let event_id = event.id().ok();
                let mentioned = event.body.author != self.client.author_id()
                    && event.body.kind.mentions_author(self.client.author_id());
                let in_current_channel =
                    event.body.channel_id == self.current_channel().map(|channel| channel.id);
                match event.body.kind {
                    EventKind::Message { .. }
                    | EventKind::MessageV2 { .. }
                    | EventKind::MessageEdited { .. }
                    | EventKind::MessageDeleted { .. } => {
                        if in_current_channel {
                            self.messages_dirty = true;
                        }
                        if mentioned {
                            self.notice_mention(event.body.author, event_id, in_current_channel);
                        }
                    }
                    EventKind::MemberJoined { .. }
                    | EventKind::MemberRenamed { .. }
                    | EventKind::MemberLeft => {
                        self.members_dirty = true;
                    }
                    EventKind::ReactionAdded { .. } | EventKind::ReactionRemoved { .. } => {
                        if in_current_channel {
                            self.messages_dirty = true;
                        }
                    }
                    EventKind::ReadUpTo { .. } => {}
                    EventKind::ChannelCreated { .. } => {
                        self.channels_dirty = true;
                    }
                    EventKind::GuildCreated { .. } => {
                        self.guilds_dirty = true;
                        self.channels_dirty = true;
                        self.members_dirty = true;
                    }
                    // An event kind from a newer peer. It is stored in the log,
                    // but this binary has nothing to render or apply for it.
                    EventKind::Unknown { .. } => {}
                }
            }
            ClientEvent::LookingUp { author, .. } => {
                self.status = format!("looking up {} in the DHT", author.short());
            }
            ClientEvent::PeerFound {
                author, addresses, ..
            } => {
                self.status = format!("found {} ({} address(es))", author.short(), addresses.len());
            }
            ClientEvent::LookupFailed { author, reason, .. } => {
                self.status = format!("lookup for {} failed: {reason}", author.short());
            }
            ClientEvent::Error { message, .. } => self.status = message,
            ClientEvent::Control { .. } => {}
        }
    }

    /// Apply every reload requested by events received since the last draw.
    pub fn flush_dirty(&mut self) {
        if self.guilds_dirty {
            let preferred = self.current_guild().map(|guild| guild.id);
            self.reload_guilds(preferred);
            self.guilds_dirty = false;
        }
        if self.channels_dirty {
            self.reload_channels();
            self.channels_dirty = false;
        }
        if self.messages_dirty {
            self.reload_messages();
            self.messages_dirty = false;
        }
        if self.members_dirty {
            self.reload_members();
            self.members_dirty = false;
        }
    }

    fn finish_onboarding(&mut self) {
        self.screen = Screen::Chat;
        self.focus = Focus::Composer;
        self.onboarding.error = None;
        if self.options.network_requested() && self.current_guild().is_some() {
            self.queue_connect();
        }
    }
}

fn short_peer(peer: PeerId) -> String {
    let text = peer.to_string();
    text.chars().take(8).collect()
}

fn is_dialable(address: &str) -> bool {
    !address.starts_with("/ip4/0.0.0.0/") && !address.starts_with("/ip6/::/")
}

pub fn parse_invite(code: &str) -> Result<Invite> {
    let invite = Invite::decode(code).map_err(|error| anyhow::anyhow!("{error}"))?;
    invite
        .verify()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(invite)
}
